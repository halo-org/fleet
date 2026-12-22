use crate::{
    ModelsError, ModelsErrorKind,
    bindings::fleet::providers::types::{
        ModelOutput, ModelProvenance, ModelReasoning, ModelResponse, ModelResponseChunk as Chunk,
        ModelTool, ModelUsage, ToolCall,
    },
};
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Frame {
    TextStart,
    ReasoningStart,
    ToolStart {
        id: String,
        tool: usize,
    },
    TextDelta {
        text: String,
    },
    ThinkingDelta {
        thinking: String,
    },
    InputJsonDelta {
        partial_json: String,
    },
    Text {
        text: String,
    },
    Thinking {
        thinking: String,
        signature: Option<String>,
    },
    RedactedThinking {
        data: String,
    },
    ToolUse {
        id: String,
        tool: usize,
        input: fleet_core::JsonObject,
    },
    End {
        model: String,
        token: Option<String>,
        usage: Usage,
    },
    Error {
        kind: String,
        message: String,
    },
}

#[derive(Deserialize)]
struct Usage {
    #[serde(rename = "input_tokens")]
    input: u32,
    #[serde(rename = "output_tokens")]
    output: u32,
    #[serde(default, rename = "cache_read_input_tokens")]
    cache_read: u32,
    #[serde(default, rename = "cache_creation_input_tokens")]
    cache_write: u32,
}

impl From<Usage> for ModelUsage {
    fn from(usage: Usage) -> Self {
        let cache_read = usage.cache_read;
        let cache_write = usage.cache_write;
        let input = usage
            .input
            .saturating_add(cache_read)
            .saturating_add(cache_write);
        let output = usage.output;
        Self {
            input,
            output,
            cache_read,
            cache_write,
            context: input.saturating_add(output),
        }
    }
}

#[derive(Default)]
pub struct Response {
    output: Vec<ModelOutput>,
    end: Option<Result<ModelResponse, ModelsError>>,
}

impl Response {
    pub fn push(
        &mut self,
        line: &[u8],
        tools: &[ModelTool],
        provider: &str,
    ) -> Result<Option<Chunk>, ModelsError> {
        if self.end.is_some() {
            return Err(crate::error("unexpected data after Claude response"));
        }
        let offered = |index: usize| {
            tools
                .get(index)
                .ok_or_else(|| crate::error("unknown Claude tool"))
        };
        let i = u32::try_from(self.output.len()).map_err(|e| crate::error(e.to_string()))?;
        let frame = serde_json::from_slice(line)
            .map_err(|e| crate::error(format!("invalid Claude frame: {e}")))?;
        let output = match frame {
            Frame::TextStart => return Ok(Some(Chunk::TextStart(i))),
            Frame::ReasoningStart => return Ok(Some(Chunk::ReasoningStart(i))),
            Frame::ToolStart { id, tool } => {
                return Ok(Some(Chunk::ToolCallStart((
                    i,
                    id,
                    offered(tool)?.key.clone(),
                ))));
            }
            Frame::TextDelta { text } => return Ok(Some(Chunk::TextDelta((i, text)))),
            Frame::ThinkingDelta { thinking } => {
                return Ok(Some(Chunk::ReasoningDelta((i, thinking))));
            }
            Frame::InputJsonDelta { partial_json } => {
                return Ok(Some(Chunk::ToolInputDelta((i, partial_json))));
            }
            Frame::Text { text } => ModelOutput::Text(text),
            Frame::Thinking {
                thinking,
                signature,
            } => ModelOutput::Reasoning(ModelReasoning {
                content: (!thinking.is_empty()).then_some(thinking),
                redacted_content: None,
                attestation: signature,
            }),
            Frame::RedactedThinking { data } => ModelOutput::Reasoning(ModelReasoning {
                content: None,
                redacted_content: Some(data),
                attestation: None,
            }),
            Frame::ToolUse { id, tool, input } => {
                let tool = offered(tool)?;
                ModelOutput::ToolCall(ToolCall {
                    id,
                    tool: tool.key.clone(),
                    is_async: tool.is_async,
                    input: serde_json::Value::Object(input).to_string(),
                })
            }
            Frame::End {
                model,
                token,
                usage,
            } => {
                self.end = Some(Ok(ModelResponse {
                    output: core::mem::take(&mut self.output),
                    usage: usage.into(),
                    provenance: ModelProvenance {
                        provider_id: provider.into(),
                        model_id: model,
                    },
                    continuation_token: token,
                }));
                return Ok(None);
            }
            Frame::Error { kind, message } => {
                self.end = Some(Err(ModelsError {
                    kind: match kind.as_str() {
                        "invalid_continuation" => ModelsErrorKind::InvalidContinuation,
                        "context_too_long" => ModelsErrorKind::ContextTooLong,
                        _ => ModelsErrorKind::Other,
                    },
                    ..crate::error(message)
                }));
                return Ok(None);
            }
        };
        self.output.push(output.clone());
        Ok(Some(Chunk::OutputEnd((i, output))))
    }

    pub fn finish(self) -> Result<ModelResponse, ModelsError> {
        self.end
            .unwrap_or_else(|| Err(crate::error("incomplete Claude response")))
    }
}
