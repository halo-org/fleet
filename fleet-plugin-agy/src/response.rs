use crate::{
    ModelsError,
    bindings::fleet::providers::types::{
        ModelOutput, ModelProvenance, ModelProviderToolCall, ModelReasoning, ModelResponse,
        ModelResponseChunk as Chunk, ModelTool, ModelUsage, ToolCall,
    },
};
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Frame {
    Delta {
        index: u32,
        block: Block,
    },
    Ready {
        token: String,
        session: String,
        #[serde(default)]
        recovered: bool,
    },
    Reset {
        token: String,
        reason: Option<String>,
    },
    Segment {
        token: String,
        blocks: Vec<Block>,
        call: Option<Call>,
        usage: Usage,
    },
    InvalidContinuation,
    InvalidCompaction,
    Retry {
        message: String,
    },
    Stall {
        message: String,
    },
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Block {
    Text {
        text: String,
    },
    Reasoning {
        text: String,
    },
    Search {
        id: String,
        input: fleet_core::JsonObject,
    },
}

impl From<Block> for ModelOutput {
    fn from(block: Block) -> Self {
        match block {
            Block::Text { text } => Self::Text(text),
            Block::Reasoning { text } => Self::Reasoning(ModelReasoning {
                content: Some(text),
                redacted_content: None,
                attestation: None,
            }),
            Block::Search { id, input } => Self::ProviderToolCall(ModelProviderToolCall {
                call_id: id,
                name: "search_web".into(),
                content: input
                    .get("query")
                    .and_then(serde_json::Value::as_str)
                    .map(|query| format!("Search: {query}")),
                payload: serde_json::Value::Object(input).to_string(),
            }),
        }
    }
}

#[derive(Deserialize)]
struct Call {
    index: usize,
    id: String,
    input: fleet_core::JsonObject,
}

#[derive(Deserialize)]
struct Usage {
    input: u32,
    output: u32,
    cache_read: u32,
    cache_write: u32,
    context: u32,
}

#[derive(Default)]
pub struct Response {
    preview: Option<u32>,
    terminal: Option<Chunk>,
}

impl Response {
    pub fn push(
        &mut self,
        line: &[u8],
        tools: &[ModelTool],
        provider: &str,
        model: &str,
    ) -> Result<Vec<Chunk>, ModelsError> {
        if self.terminal.is_some() {
            return Err(crate::stall("unexpected data after agy response"));
        }
        let frame = serde_json::from_slice(line)
            .map_err(|e| crate::stall(format!("invalid agy frame: {e}")))?;
        let response = |token, output, usage| ModelResponse {
            output,
            usage,
            provenance: ModelProvenance {
                provider_id: provider.into(),
                model_id: model.into(),
            },
            continuation_token: Some(token),
        };
        match frame {
            Frame::InvalidContinuation => return Err(crate::invalid_continuation()),
            Frame::InvalidCompaction => return Err(crate::history::invalid_compaction()),
            Frame::Retry { message } => return Err(crate::error(message)),
            Frame::Stall { message } => return Err(crate::stall(message)),
            Frame::Delta { index, block } => return Ok(self.delta(index, block)),
            Frame::Reset { token, reason } => {
                if !token.starts_with("agy:") {
                    return Err(crate::stall("invalid agy reset"));
                }
                let reason = reason.unwrap_or_else(|| "lost context".into());
                let notice = format!(
                    "I stopped because I can't safely continue ({reason}). Prior actions may have \
                    taken effect. I won't retry them. Please tell me what to do next."
                );
                let output = vec![
                    ModelOutput::Text(notice),
                    ModelOutput::Opaque(token.clone()),
                ];
                self.terminal = Some(Chunk::ResponseEnd(response(
                    token,
                    output,
                    crate::empty_usage(),
                )));
            }
            Frame::Ready {
                token,
                session,
                recovered,
            } => {
                if self.preview.is_some() || token.is_empty() || session.is_empty() {
                    return Err(crate::stall("invalid agy session checkpoint"));
                }
                let mut output = Vec::new();
                if recovered {
                    let notice = "I'm starting a new agy session. Some or all prior context is missing. \
                        Previous tool actions may still have taken effect.";
                    output.push(ModelOutput::Text(notice.into()));
                }
                output.push(ModelOutput::Opaque(session));
                self.terminal = Some(Chunk::Yield(response(token, output, crate::empty_usage())));
            }
            Frame::Segment {
                token,
                blocks,
                call,
                usage,
            } => {
                let mut output = blocks
                    .into_iter()
                    .map(ModelOutput::from)
                    .collect::<Vec<_>>();
                if token.starts_with("agy:") {
                    output.push(ModelOutput::Opaque(token.clone()));
                }
                let terminal = if let Some(call) = call {
                    let tool = tools
                        .get(call.index)
                        .filter(|tool| !tool.is_async && !call.id.is_empty())
                        .ok_or_else(|| crate::stall("invalid agy tool call"))?;
                    output.push(ModelOutput::ToolCall(ToolCall {
                        id: call.id,
                        tool: tool.key.clone(),
                        input: serde_json::Value::Object(call.input).to_string(),
                        is_async: tool.is_async,
                    }));
                    Chunk::Yield
                } else {
                    Chunk::ResponseEnd
                };
                if token.is_empty() {
                    return Err(crate::stall("missing agy token"));
                }
                let usage = ModelUsage {
                    input: usage.input,
                    output: usage.output,
                    cache_read: usage.cache_read,
                    cache_write: usage.cache_write,
                    context: usage.context,
                };
                self.terminal = Some(terminal(response(token, output, usage)));
            }
        }
        Ok(Vec::new())
    }

    fn delta(&mut self, index: u32, block: Block) -> Vec<Chunk> {
        let mut chunks = Vec::new();
        if self.preview.replace(index) != Some(index) {
            chunks.push(match &block {
                Block::Text { .. } => Chunk::TextStart(index),
                Block::Reasoning { .. } => Chunk::ReasoningStart(index),
                Block::Search { id, .. } => {
                    Chunk::ProviderToolCallStart((index, id.clone(), "search_web".into()))
                }
            });
        }
        chunks.push(match block {
            Block::Text { text } => Chunk::TextDelta((index, text)),
            Block::Reasoning { text } => Chunk::ReasoningDelta((index, text)),
            Block::Search { .. } => Chunk::OutputEnd((index, block.into())),
        });
        chunks
    }

    pub fn finish(self) -> Result<Chunk, ModelsError> {
        self.terminal
            .ok_or_else(|| crate::stall("incomplete agy response"))
    }
}
