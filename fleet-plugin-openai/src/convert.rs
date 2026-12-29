use crate::bindings::fleet::providers::types;
use fleet_core::{
    AgentId, BlobId, Configured, ContentBlock, JsonObject, MessageOrigin, Model, ModelCompaction,
    ModelCompactionResponse, ModelContext, ModelContinuation, ModelInput, ModelOutput,
    ModelProvenance, ModelProviderToolCall, ModelReasoning, ModelRefusal, ModelResponse,
    ModelResponseChunk, ModelTool, ModelUsage, ToolCall, ToolKey, ToolOutput, ToolResult, TurnEnd,
};

fn json(value: &JsonObject) -> String {
    serde_json::to_string(value).expect("JSON objects can be serialized")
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
                        key: tool.key.into(),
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

impl From<types::ModelUsage> for ModelUsage {
    fn from(value: types::ModelUsage) -> Self {
        Self {
            input: value.input,
            output: value.output,
            cache_read: value.cache_read,
            cache_write: value.cache_write,
            context: value.context,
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
            context: value.context,
        }
    }
}

impl From<types::ContentBlock> for ContentBlock {
    fn from(value: types::ContentBlock) -> Self {
        match value {
            types::ContentBlock::Text(text) => Self::Text(text),
            types::ContentBlock::Attachment(a) => Self::Attachment(fleet_core::Attachment {
                blob_id: a.blob_id.into(),
                media_type: a.media_type,
                name: a.name,
            }),
        }
    }
}

impl From<ContentBlock> for types::ContentBlock {
    fn from(value: ContentBlock) -> Self {
        match value {
            ContentBlock::Text(text) => Self::Text(text),
            ContentBlock::Attachment(a) => Self::Attachment(types::Attachment {
                blob_id: a.blob_id.into(),
                media_type: a.media_type,
                name: a.name,
            }),
        }
    }
}

impl From<types::MessageOrigin> for MessageOrigin {
    fn from(value: types::MessageOrigin) -> Self {
        match value {
            types::MessageOrigin::Client => Self::Client,
            types::MessageOrigin::ToolCall(call_id) => Self::ToolCall(call_id.into()),
        }
    }
}

impl From<MessageOrigin> for types::MessageOrigin {
    fn from(value: MessageOrigin) -> Self {
        match value {
            MessageOrigin::Client => Self::Client,
            MessageOrigin::ToolCall(call_id) => Self::ToolCall(call_id.into()),
        }
    }
}

impl From<types::ToolKey> for ToolKey {
    fn from(value: types::ToolKey) -> Self {
        match value {
            types::ToolKey::Tool(alias) => Self::Tool(alias.into()),
            types::ToolKey::Toolkit((toolkit, alias)) => {
                Self::Toolkit(toolkit.into(), alias.into())
            }
        }
    }
}

impl From<ToolKey> for types::ToolKey {
    fn from(value: ToolKey) -> Self {
        match value {
            ToolKey::Tool(alias) => Self::Tool(alias.into()),
            ToolKey::Toolkit(toolkit, alias) => Self::Toolkit((toolkit.into(), alias.into())),
        }
    }
}

impl TryFrom<types::ToolCall> for ToolCall {
    type Error = serde_json::Error;

    fn try_from(value: types::ToolCall) -> Result<Self, Self::Error> {
        Ok(Self {
            id: value.id.into(),
            tool: value.tool.into(),
            is_async: value.is_async,
            input: serde_json::from_str(&value.input)?,
        })
    }
}

impl From<ToolCall> for types::ToolCall {
    fn from(value: ToolCall) -> Self {
        Self {
            id: value.id.into(),
            tool: value.tool.into(),
            is_async: value.is_async,
            input: json(&value.input),
        }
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

impl From<types::ModelRefusal> for ModelRefusal {
    fn from(value: types::ModelRefusal) -> Self {
        Self {
            message: value.message,
            provenance: value.provenance.into(),
            usage: value.usage.map(Into::into),
        }
    }
}

impl From<ModelRefusal> for types::ModelRefusal {
    fn from(value: ModelRefusal) -> Self {
        Self {
            message: value.message,
            provenance: value.provenance.into(),
            usage: value.usage.map(Into::into),
        }
    }
}

impl From<types::TurnEnd> for TurnEnd {
    fn from(value: types::TurnEnd) -> Self {
        match value {
            types::TurnEnd::Completed => Self::Completed,
            types::TurnEnd::ToolRequested => Self::ToolRequested,
            types::TurnEnd::Interrupted => Self::Interrupted,
            types::TurnEnd::Refused(refusal) => Self::Refused(refusal.into()),
        }
    }
}

impl From<TurnEnd> for types::TurnEnd {
    fn from(value: TurnEnd) -> Self {
        match value {
            TurnEnd::Completed => Self::Completed,
            TurnEnd::ToolRequested => Self::ToolRequested,
            TurnEnd::Interrupted => Self::Interrupted,
            TurnEnd::Refused(refusal) => Self::Refused(refusal.into()),
        }
    }
}

impl TryFrom<types::ModelInput> for ModelInput {
    type Error = serde_json::Error;

    fn try_from(value: types::ModelInput) -> Result<Self, Self::Error> {
        Ok(match value {
            types::ModelInput::User((origin, content)) => {
                Self::User(origin.into(), content.into_iter().map(Into::into).collect())
            }
            types::ModelInput::Assistant((source, output)) => Self::Assistant(
                source.into(),
                output
                    .into_iter()
                    .map(TryInto::try_into)
                    .collect::<Result<_, _>>()?,
            ),
            types::ModelInput::ToolCallDetached(result) => {
                Self::ToolCallDetached(result.try_into()?)
            }
            types::ModelInput::ToolResult(result) => Self::ToolResult(result.try_into()?),
            types::ModelInput::Compaction((source, value)) => {
                Self::Compaction(source.into(), value.into())
            }
            types::ModelInput::TurnEnd(end) => Self::TurnEnd(end.into()),
        })
    }
}

impl From<ModelInput> for types::ModelInput {
    fn from(value: ModelInput) -> Self {
        match value {
            ModelInput::User(origin, content) => {
                Self::User((origin.into(), content.into_iter().map(Into::into).collect()))
            }
            ModelInput::Assistant(source, output) => {
                Self::Assistant((source.into(), output.into_iter().map(Into::into).collect()))
            }
            ModelInput::ToolCallDetached(result) => Self::ToolCallDetached(result.into()),
            ModelInput::ToolResult(result) => Self::ToolResult(result.into()),
            ModelInput::Compaction(source, value) => {
                Self::Compaction((source.into(), value.into()))
            }
            ModelInput::TurnEnd(end) => Self::TurnEnd(end.into()),
        }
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
            types::ModelOutput::Opaque(data) => Self::Opaque(data),
        })
    }
}

impl From<ModelOutput> for types::ModelOutput {
    fn from(value: ModelOutput) -> Self {
        match value {
            ModelOutput::Text(text) => Self::Text(text),
            ModelOutput::Reasoning(reasoning) => Self::Reasoning(reasoning.into()),
            ModelOutput::ToolCall(call) => Self::ToolCall(call.into()),
            ModelOutput::ProviderToolCall(call) => {
                Self::ProviderToolCall(types::ModelProviderToolCall {
                    call_id: call.call_id.into(),
                    name: call.name.into(),
                    content: call.content,
                    payload: call.payload,
                })
            }
            ModelOutput::Opaque(data) => Self::Opaque(data),
        }
    }
}

impl From<ModelResponse> for types::ModelResponse {
    fn from(value: ModelResponse) -> Self {
        Self {
            output: value.output.into_iter().map(Into::into).collect(),
            usage: value.usage.into(),
            provenance: value.provenance.into(),
            continuation_token: value.continuation_token,
        }
    }
}

impl From<ModelResponseChunk> for types::ModelResponseChunk {
    fn from(value: ModelResponseChunk) -> Self {
        match value {
            ModelResponseChunk::TextStart(index) => Self::TextStart(index),
            ModelResponseChunk::ReasoningStart(index) => Self::ReasoningStart(index),
            ModelResponseChunk::ToolCallStart(index, id, tool) => {
                Self::ToolCallStart((index, id.into(), tool.into()))
            }
            ModelResponseChunk::ProviderToolCallStart(index, id, name) => {
                Self::ProviderToolCallStart((index, id.into(), name.into()))
            }
            ModelResponseChunk::TextDelta(index, text) => Self::TextDelta((index, text)),
            ModelResponseChunk::ReasoningDelta(index, text) => Self::ReasoningDelta((index, text)),
            ModelResponseChunk::ToolInputDelta(index, text) => Self::ToolInputDelta((index, text)),
            ModelResponseChunk::OutputEnd(index, output) => Self::OutputEnd((index, output.into())),
            ModelResponseChunk::Yield(response) => Self::Yield(response.into()),
            ModelResponseChunk::Refused(refusal) => Self::Refused(refusal.into()),
            ModelResponseChunk::ResponseEnd(response) => Self::ResponseEnd(response.into()),
        }
    }
}

impl From<ModelCompactionResponse> for types::ModelCompactionResponse {
    fn from(value: ModelCompactionResponse) -> Self {
        Self {
            input: value.input.into_iter().map(Into::into).collect(),
            usage: value.usage.into(),
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use core::assert_matches;

    #[test]
    fn tool_calls_carry_toolkits() {
        let call = ToolCall {
            id: "call".into(),
            tool: ToolKey::Toolkit("linear".into(), "create_issue".into()),
            is_async: false,
            input: JsonObject::new(),
        };

        let converted = types::ToolCall::from(call.clone());

        assert_matches!(
            &converted.tool,
            types::ToolKey::Toolkit((toolkit, alias)) if toolkit == "linear" && alias == "create_issue"
        );
        assert_eq!(ToolCall::try_from(converted).unwrap(), call);
    }
}
