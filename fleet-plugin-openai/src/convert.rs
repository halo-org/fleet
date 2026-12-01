use crate::{ModelsError, ModelsErrorKind, bindings::fleet::providers::types};
use fleet_core::{
    AgentId, BlobId, Configured, ContentBlock, JsonObject, Model, ModelCompaction,
    ModelCompactionResponse, ModelContext, ModelContinuation, ModelInput, ModelOutput,
    ModelProvenance, ModelProviderToolCall, ModelReasoning, ModelResponse, ModelResponseChunk,
    ModelTool, ModelUsage, ToolCall, ToolKey, ToolOutput, ToolResult,
};

fn json(value: &JsonObject) -> String {
    serde_json::to_string(value).expect("JSON objects can be serialized")
}

fn tool_alias(tool: ToolKey) -> Result<String, ModelsError> {
    match tool {
        ToolKey::Tool(alias) => Ok(alias.into()),
        ToolKey::Toolkit(toolkit, _) => Err(ModelsError {
            kind: ModelsErrorKind::Rejected,
            message: format!("tools of toolkit {toolkit} cannot be passed to the host"),
        }),
    }
}

impl From<Model> for types::Model {
    fn from(value: Model) -> Self {
        Self {
            name: value.name.into(),
            context_window: value.context_window,
            compaction_threshold: value.compaction_threshold,
            extensions: json(&value.extensions),
        }
    }
}

impl TryFrom<types::ModelContext> for ModelContext {
    type Error = serde_json::Error;

    fn try_from(value: types::ModelContext) -> Result<Self, Self::Error> {
        Ok(Self {
            model: Configured {
                name: value.model.name.into(),
                config: serde_json::from_str(&value.model.config)?,
            },
            agent_id: value.agent_id.into(),
            system_prompt: value.system_prompt,
            tools: value
                .tools
                .into_iter()
                .map(|tool| {
                    Ok(ModelTool {
                        key: ToolKey::Tool(tool.name.into()),
                        description: tool.description,
                        is_async: tool.is_async,
                        input_schema: serde_json::from_str(&tool.input_schema)?,
                    })
                })
                .collect::<Result<_, Self::Error>>()?,
            role_extensions: serde_json::from_str(&value.role_extensions)?,
        })
    }
}

impl From<types::ModelProvenance> for ModelProvenance {
    fn from(value: types::ModelProvenance) -> Self {
        Self {
            provider_id: value.provider_id,
            model_id: value.model_id,
        }
    }
}

impl From<ModelProvenance> for types::ModelProvenance {
    fn from(value: ModelProvenance) -> Self {
        Self {
            provider_id: value.provider_id,
            model_id: value.model_id,
        }
    }
}

impl From<types::ModelContinuation> for ModelContinuation {
    fn from(value: types::ModelContinuation) -> Self {
        Self {
            token: value.token,
            provenance: value.provenance.into(),
        }
    }
}

impl From<types::ModelReasoning> for ModelReasoning {
    fn from(value: types::ModelReasoning) -> Self {
        Self {
            content: value.content,
            redacted_content: value.redacted_content,
            attestation: value.attestation,
        }
    }
}

impl From<ModelReasoning> for types::ModelReasoning {
    fn from(value: ModelReasoning) -> Self {
        Self {
            content: value.content,
            redacted_content: value.redacted_content,
            attestation: value.attestation,
        }
    }
}

impl From<ModelUsage> for types::ModelUsage {
    fn from(value: ModelUsage) -> Self {
        Self {
            input: value.input,
            output: value.output,
            cache_read: value.cache_read,
            cache_write: value.cache_write,
        }
    }
}

impl From<types::ContentBlock> for ContentBlock {
    fn from(value: types::ContentBlock) -> Self {
        match value {
            types::ContentBlock::Text(text) => Self::Text(text),
            types::ContentBlock::Image(id) => Self::Image(id.into()),
        }
    }
}

impl From<ContentBlock> for types::ContentBlock {
    fn from(value: ContentBlock) -> Self {
        match value {
            ContentBlock::Text(text) => Self::Text(text),
            ContentBlock::Image(id) => Self::Image(id.into()),
        }
    }
}

impl TryFrom<types::ToolCall> for ToolCall {
    type Error = serde_json::Error;

    fn try_from(value: types::ToolCall) -> Result<Self, Self::Error> {
        Ok(Self {
            id: value.id.into(),
            tool: ToolKey::Tool(value.tool.into()),
            is_async: value.is_async,
            input: serde_json::from_str(&value.input)?,
        })
    }
}

impl TryFrom<ToolCall> for types::ToolCall {
    type Error = ModelsError;

    fn try_from(value: ToolCall) -> Result<Self, Self::Error> {
        Ok(Self {
            id: value.id.into(),
            tool: tool_alias(value.tool)?,
            is_async: value.is_async,
            input: json(&value.input),
        })
    }
}

impl TryFrom<types::ToolResult> for ToolResult {
    type Error = serde_json::Error;

    fn try_from(value: types::ToolResult) -> Result<Self, Self::Error> {
        Ok(Self {
            call_id: value.call_id.into(),
            output: ToolOutput {
                content: value.output.content.into_iter().map(Into::into).collect(),
                structured_content: value
                    .output
                    .structured_content
                    .map(|value| serde_json::from_str(&value))
                    .transpose()?,
                is_error: value.output.is_error,
            },
        })
    }
}

impl From<ToolResult> for types::ToolResult {
    fn from(value: ToolResult) -> Self {
        Self {
            call_id: value.call_id.into(),
            output: types::ToolOutput {
                content: value.output.content.into_iter().map(Into::into).collect(),
                structured_content: value
                    .output
                    .structured_content
                    .as_ref()
                    .map(ToString::to_string),
                is_error: value.output.is_error,
            },
        }
    }
}

impl TryFrom<types::ModelInput> for ModelInput {
    type Error = serde_json::Error;

    fn try_from(value: types::ModelInput) -> Result<Self, Self::Error> {
        Ok(match value {
            types::ModelInput::User(content) => {
                Self::User(content.into_iter().map(Into::into).collect())
            }
            types::ModelInput::Assistant((source, output)) => Self::Assistant(
                source.into(),
                output
                    .into_iter()
                    .map(TryInto::try_into)
                    .collect::<Result<_, _>>()?,
            ),
            types::ModelInput::ToolResult(result) => Self::ToolResult(result.try_into()?),
            types::ModelInput::Compaction((source, value)) => {
                Self::Compaction(source.into(), value.into())
            }
        })
    }
}

impl TryFrom<ModelInput> for types::ModelInput {
    type Error = ModelsError;

    fn try_from(value: ModelInput) -> Result<Self, Self::Error> {
        Ok(match value {
            ModelInput::User(content) => Self::User(content.into_iter().map(Into::into).collect()),
            ModelInput::Assistant(source, output) => Self::Assistant((
                source.into(),
                output
                    .into_iter()
                    .map(TryInto::try_into)
                    .collect::<Result<_, _>>()?,
            )),
            ModelInput::ToolResult(result) => Self::ToolResult(result.into()),
            ModelInput::Compaction(source, value) => {
                Self::Compaction((source.into(), value.into()))
            }
        })
    }
}

impl TryFrom<types::ModelOutput> for ModelOutput {
    type Error = serde_json::Error;

    fn try_from(value: types::ModelOutput) -> Result<Self, Self::Error> {
        Ok(match value {
            types::ModelOutput::Text(text) => Self::Text(text),
            types::ModelOutput::Reasoning(reasoning) => Self::Reasoning(reasoning.into()),
            types::ModelOutput::ToolCall(call) => Self::ToolCall(call.try_into()?),
            types::ModelOutput::ProviderToolCall(call) => {
                Self::ProviderToolCall(ModelProviderToolCall {
                    call_id: call.call_id.into(),
                    name: call.name.into(),
                    content: call.content,
                    payload: call.payload,
                })
            }
        })
    }
}

impl TryFrom<ModelOutput> for types::ModelOutput {
    type Error = ModelsError;

    fn try_from(value: ModelOutput) -> Result<Self, Self::Error> {
        Ok(match value {
            ModelOutput::Text(text) => Self::Text(text),
            ModelOutput::Reasoning(reasoning) => Self::Reasoning(reasoning.into()),
            ModelOutput::ToolCall(call) => Self::ToolCall(call.try_into()?),
            ModelOutput::ProviderToolCall(call) => {
                Self::ProviderToolCall(types::ModelProviderToolCall {
                    call_id: call.call_id.into(),
                    name: call.name.into(),
                    content: call.content,
                    payload: call.payload,
                })
            }
        })
    }
}

impl TryFrom<ModelResponse> for types::ModelResponse {
    type Error = ModelsError;

    fn try_from(value: ModelResponse) -> Result<Self, Self::Error> {
        Ok(Self {
            output: value
                .output
                .into_iter()
                .map(TryInto::try_into)
                .collect::<Result<_, _>>()?,
            usage: value.usage.into(),
            provenance: value.provenance.into(),
            continuation_token: value.continuation_token,
        })
    }
}

impl TryFrom<ModelResponseChunk> for types::ModelResponseChunk {
    type Error = ModelsError;

    fn try_from(value: ModelResponseChunk) -> Result<Self, Self::Error> {
        Ok(match value {
            ModelResponseChunk::TextStart(index) => Self::TextStart(index),
            ModelResponseChunk::ReasoningStart(index) => Self::ReasoningStart(index),
            ModelResponseChunk::ToolCallStart(index, id, tool) => {
                Self::ToolCallStart((index, id.into(), tool_alias(tool)?))
            }
            ModelResponseChunk::ProviderToolCallStart(index, id, name) => {
                Self::ProviderToolCallStart((index, id.into(), name.into()))
            }
            ModelResponseChunk::TextDelta(index, text) => Self::TextDelta((index, text)),
            ModelResponseChunk::ReasoningDelta(index, text) => Self::ReasoningDelta((index, text)),
            ModelResponseChunk::ToolInputDelta(index, text) => Self::ToolInputDelta((index, text)),
            ModelResponseChunk::OutputEnd(index, output) => {
                Self::OutputEnd((index, output.try_into()?))
            }
            ModelResponseChunk::ResponseEnd(response) => Self::ResponseEnd(response.try_into()?),
        })
    }
}

impl TryFrom<ModelCompactionResponse> for types::ModelCompactionResponse {
    type Error = ModelsError;

    fn try_from(value: ModelCompactionResponse) -> Result<Self, Self::Error> {
        Ok(Self {
            input: value
                .input
                .into_iter()
                .map(TryInto::try_into)
                .collect::<Result<_, _>>()?,
            usage: value.usage.into(),
        })
    }
}

impl From<types::AgentId> for AgentId {
    fn from(id: types::AgentId) -> Self {
        ((u128::from(id.high) << 64) | u128::from(id.low)).into()
    }
}

impl From<types::BlobId> for BlobId {
    fn from(id: types::BlobId) -> Self {
        ((u128::from(id.high) << 64) | u128::from(id.low)).into()
    }
}

impl From<BlobId> for types::BlobId {
    fn from(id: BlobId) -> Self {
        let id = u128::from(id);
        Self {
            high: u64::try_from(id >> 64).expect("high bits fit in u64"),
            low: u64::try_from(id & u128::from(u64::MAX)).expect("low bits fit in u64"),
        }
    }
}

impl From<types::ModelCompaction> for ModelCompaction {
    fn from(value: types::ModelCompaction) -> Self {
        Self {
            content: value.content,
            redacted_content: value.redacted_content,
            attestation: value.attestation,
        }
    }
}

impl From<ModelCompaction> for types::ModelCompaction {
    fn from(value: ModelCompaction) -> Self {
        Self {
            content: value.content,
            redacted_content: value.redacted_content,
            attestation: value.attestation,
        }
    }
}
