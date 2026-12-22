use crate::{
    ModelsError,
    bindings::fleet::providers::types::{
        ModelOutput, ModelProvenance, ModelReasoning, ModelResponse, ModelResponseChunk as Chunk,
        ModelTool, ModelUsage, ToolCall,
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
    },
    Segment {
        token: String,
        blocks: Vec<Block>,
        call: Option<Call>,
        usage: Usage,
    },
    Retry {
        message: String,
    },
    Stall {
        message: String,
    },
}

#[derive(Deserialize)]
#[serde(tag = "type", content = "text", rename_all = "snake_case")]
enum Block {
    Text(String),
    Reasoning(String),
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
        let mut chunks = Vec::new();
        match frame {
            Frame::Retry { message } => return Err(crate::error(message)),
            Frame::Stall { message } => return Err(crate::stall(message)),
            Frame::Delta { index, block } => {
                if self.preview.replace(index) != Some(index) {
                    chunks.push(match block {
                        Block::Text(_) => Chunk::TextStart(index),
                        Block::Reasoning(_) => Chunk::ReasoningStart(index),
                    });
                }
                chunks.push(match block {
                    Block::Text(text) => Chunk::TextDelta((index, text)),
                    Block::Reasoning(text) => Chunk::ReasoningDelta((index, text)),
                });
            }
            Frame::Ready { token, session } => {
                if self.preview.is_some() || token.is_empty() || session.is_empty() {
                    return Err(crate::stall("invalid agy session checkpoint"));
                }
                self.terminal = Some(Chunk::Yield(ModelResponse {
                    output: vec![ModelOutput::Opaque(session)],
                    usage: crate::empty_usage(),
                    provenance: ModelProvenance {
                        provider_id: provider.into(),
                        model_id: model.into(),
                    },
                    continuation_token: Some(token),
                }));
            }
            Frame::Segment {
                token,
                blocks,
                call,
                usage,
            } => {
                let mut output = blocks
                    .into_iter()
                    .map(|block| match block {
                        Block::Text(text) => ModelOutput::Text(text),
                        Block::Reasoning(text) => ModelOutput::Reasoning(ModelReasoning {
                            content: Some(text),
                            redacted_content: None,
                            attestation: None,
                        }),
                    })
                    .collect::<Vec<_>>();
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
                self.terminal = Some(terminal(ModelResponse {
                    output,
                    usage: ModelUsage {
                        input: usage.input,
                        output: usage.output,
                        cache_read: usage.cache_read,
                        cache_write: usage.cache_write,
                        context: usage.context,
                    },
                    provenance: ModelProvenance {
                        provider_id: provider.into(),
                        model_id: model.into(),
                    },
                    continuation_token: Some(token),
                }));
            }
        }
        Ok(chunks)
    }

    pub fn finish(self) -> Result<Chunk, ModelsError> {
        self.terminal
            .ok_or_else(|| crate::stall("incomplete agy response"))
    }
}
