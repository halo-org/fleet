use crate::{WasmError, bindings::types};
use fleet_core::{
    AgentId, ConfiguredTool, ContentBlock, JsonObject, MessageOrigin, Model, ModelCompaction,
    ModelCompactionResponse, ModelContext, ModelContinuation, ModelInput, ModelOutput,
    ModelProvenance, ModelProviderToolCall, ModelReasoning, ModelRefusal, ModelResponse,
    ModelResponseChunk, ModelTool, ModelUsage, Prompt, PromptContext, PromptOutput, PromptResponse,
    Tool, ToolCall, ToolContext, ToolKey, ToolOutput, ToolResult, TurnEnd,
};
use fleet_kit::{
    OutputChannel, ProcessEvent, Workspace, WorkspaceCommand, WorkspaceContext, WorkspaceExit,
    WorkspaceId, WorkspaceWrite,
};

pub fn json(object: &JsonObject) -> String {
    serde_json::to_string(object).expect("JSON objects can be serialized")
}

impl From<AgentId> for types::AgentId {
    fn from(id: AgentId) -> Self {
        let id = u128::from(id);
        Self {
            high: u64::try_from(id >> 64).expect("high bits fit in u64"),
            low: u64::try_from(id & u128::from(u64::MAX)).expect("low bits fit in u64"),
        }
    }
}

impl From<types::AgentId> for AgentId {
    fn from(id: types::AgentId) -> Self {
        ((u128::from(id.high) << 64) | u128::from(id.low)).into()
    }
}

impl From<fleet_core::BlobId> for types::BlobId {
    fn from(id: fleet_core::BlobId) -> Self {
        let id = u128::from(id);
        Self {
            high: u64::try_from(id >> 64).expect("high bits fit in u64"),
            low: u64::try_from(id & u128::from(u64::MAX)).expect("low bits fit in u64"),
        }
    }
}

impl From<types::BlobId> for fleet_core::BlobId {
    fn from(id: types::BlobId) -> Self {
        ((u128::from(id.high) << 64) | u128::from(id.low)).into()
    }
}

impl TryFrom<types::Model> for Model {
    type Error = WasmError;

    fn try_from(value: types::Model) -> Result<Self, Self::Error> {
        Ok(Self {
            name: value.name.into(),
            context_window: value.context_window,
            compaction_threshold: value.compaction_threshold,
            extensions: serde_json::from_str(&value.extensions)?,
        })
    }
}

impl types::ModelContext {
    pub(crate) fn new(name: &str, value: &ModelContext) -> Self {
        Self {
            model: types::Configured {
                name: name.into(),
                config: json(&value.model.config),
            },
            agent_id: value.agent_id.into(),
            system_prompt: value.system_prompt.clone(),
            tools: value.tools.iter().map(Into::into).collect(),
            role_extensions: json(&value.role_extensions),
        }
    }
}

impl From<&ModelTool> for types::ModelTool {
    fn from(value: &ModelTool) -> Self {
        Self {
            key: (&value.key).into(),
            description: value.description.clone(),
            is_async: value.is_async,
            input_schema: json(&value.input_schema),
        }
    }
}

impl From<&ModelRefusal> for types::ModelRefusal {
    fn from(value: &ModelRefusal) -> Self {
        Self {
            message: value.message.clone(),
            provenance: (&value.provenance).into(),
            usage: value.usage.as_ref().map(Into::into),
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

impl From<&TurnEnd> for types::TurnEnd {
    fn from(value: &TurnEnd) -> Self {
        match value {
            TurnEnd::Completed => Self::Completed,
            TurnEnd::ToolRequested => Self::ToolRequested,
            TurnEnd::Interrupted => Self::Interrupted,
            TurnEnd::Refused(refusal) => Self::Refused(refusal.into()),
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

impl From<&ModelInput> for types::ModelInput {
    fn from(value: &ModelInput) -> Self {
        match value {
            ModelInput::User(origin, content) => {
                Self::User((origin.into(), content.iter().map(Into::into).collect()))
            }
            ModelInput::Assistant(provenance, output) => {
                Self::Assistant((provenance.into(), output.iter().map(Into::into).collect()))
            }
            ModelInput::ToolCallDetached(result) => Self::ToolCallDetached(result.into()),
            ModelInput::ToolResult(result) => Self::ToolResult(result.into()),
            ModelInput::TurnEnd(end) => Self::TurnEnd(end.into()),
            ModelInput::Compaction(provenance, compaction) => {
                Self::Compaction((provenance.into(), compaction.into()))
            }
        }
    }
}

impl TryFrom<types::ModelInput> for ModelInput {
    type Error = WasmError;

    fn try_from(value: types::ModelInput) -> Result<Self, Self::Error> {
        Ok(match value {
            types::ModelInput::User((origin, content)) => {
                Self::User(origin.into(), content.into_iter().map(Into::into).collect())
            }
            types::ModelInput::Assistant((provenance, output)) => Self::Assistant(
                provenance.into(),
                output
                    .into_iter()
                    .map(TryInto::try_into)
                    .collect::<Result<_, _>>()?,
            ),
            types::ModelInput::ToolCallDetached(result) => {
                Self::ToolCallDetached(result.try_into()?)
            }
            types::ModelInput::ToolResult(result) => Self::ToolResult(result.try_into()?),
            types::ModelInput::TurnEnd(end) => Self::TurnEnd(end.into()),
            types::ModelInput::Compaction((provenance, compaction)) => {
                Self::Compaction(provenance.into(), compaction.into())
            }
        })
    }
}

impl From<&ModelResponse> for types::ModelResponse {
    fn from(value: &ModelResponse) -> Self {
        Self {
            output: value.output.iter().map(Into::into).collect(),
            usage: (&value.usage).into(),
            provenance: (&value.provenance).into(),
            continuation_token: value.continuation_token.clone(),
        }
    }
}

impl TryFrom<types::ModelResponse> for ModelResponse {
    type Error = WasmError;

    fn try_from(value: types::ModelResponse) -> Result<Self, Self::Error> {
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

impl TryFrom<types::ModelResponseChunk> for ModelResponseChunk {
    type Error = WasmError;

    fn try_from(value: types::ModelResponseChunk) -> Result<Self, Self::Error> {
        Ok(match value {
            types::ModelResponseChunk::TextStart(index) => Self::TextStart(index),
            types::ModelResponseChunk::ReasoningStart(index) => Self::ReasoningStart(index),
            types::ModelResponseChunk::ToolCallStart((index, id, tool)) => {
                Self::ToolCallStart(index, id.into(), tool.into())
            }
            types::ModelResponseChunk::ProviderToolCallStart((index, call_id, name)) => {
                Self::ProviderToolCallStart(index, call_id.into(), name.into())
            }
            types::ModelResponseChunk::TextDelta((index, content)) => {
                Self::TextDelta(index, content)
            }
            types::ModelResponseChunk::ReasoningDelta((index, content)) => {
                Self::ReasoningDelta(index, content)
            }
            types::ModelResponseChunk::ToolInputDelta((index, content)) => {
                Self::ToolInputDelta(index, content)
            }
            types::ModelResponseChunk::OutputEnd((index, output)) => {
                Self::OutputEnd(index, output.try_into()?)
            }
            types::ModelResponseChunk::Yield(response) => Self::Yield(response.try_into()?),
            types::ModelResponseChunk::Refused(refusal) => Self::Refused(refusal.into()),
            types::ModelResponseChunk::ResponseEnd(response) => {
                Self::ResponseEnd(response.try_into()?)
            }
        })
    }
}

impl From<&ModelOutput> for types::ModelOutput {
    fn from(value: &ModelOutput) -> Self {
        match value {
            ModelOutput::Text(content) => Self::Text(content.clone()),
            ModelOutput::Reasoning(reasoning) => Self::Reasoning(reasoning.into()),
            ModelOutput::ToolCall(call) => Self::ToolCall(call.into()),
            ModelOutput::ProviderToolCall(call) => Self::ProviderToolCall(call.into()),
            ModelOutput::Opaque(data) => Self::Opaque(data.clone()),
        }
    }
}

impl TryFrom<types::ModelOutput> for ModelOutput {
    type Error = WasmError;

    fn try_from(value: types::ModelOutput) -> Result<Self, Self::Error> {
        Ok(match value {
            types::ModelOutput::Text(content) => Self::Text(content),
            types::ModelOutput::Reasoning(reasoning) => Self::Reasoning(reasoning.into()),
            types::ModelOutput::ToolCall(call) => Self::ToolCall(call.try_into()?),
            types::ModelOutput::ProviderToolCall(call) => Self::ProviderToolCall(call.into()),
            types::ModelOutput::Opaque(data) => Self::Opaque(data),
        })
    }
}

impl From<&ModelReasoning> for types::ModelReasoning {
    fn from(value: &ModelReasoning) -> Self {
        Self {
            content: value.content.clone(),
            redacted_content: value.redacted_content.clone(),
            attestation: value.attestation.clone(),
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

impl From<&ModelProviderToolCall> for types::ModelProviderToolCall {
    fn from(value: &ModelProviderToolCall) -> Self {
        Self {
            call_id: value.call_id.as_ref().into(),
            name: value.name.as_ref().into(),
            content: value.content.clone(),
            payload: value.payload.clone(),
        }
    }
}

impl From<types::ModelProviderToolCall> for ModelProviderToolCall {
    fn from(value: types::ModelProviderToolCall) -> Self {
        Self {
            call_id: value.call_id.into(),
            name: value.name.into(),
            content: value.content,
            payload: value.payload,
        }
    }
}

impl TryFrom<types::ModelCompactionResponse> for ModelCompactionResponse {
    type Error = WasmError;

    fn try_from(value: types::ModelCompactionResponse) -> Result<Self, Self::Error> {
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

impl From<&ModelCompaction> for types::ModelCompaction {
    fn from(value: &ModelCompaction) -> Self {
        Self {
            content: value.content.clone(),
            redacted_content: value.redacted_content.clone(),
            attestation: value.attestation.clone(),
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

impl From<&ModelUsage> for types::ModelUsage {
    fn from(value: &ModelUsage) -> Self {
        Self {
            input: value.input,
            output: value.output,
            cache_read: value.cache_read,
            cache_write: value.cache_write,
            context: value.context,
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

impl From<&ModelContinuation> for types::ModelContinuation {
    fn from(value: &ModelContinuation) -> Self {
        Self {
            token: value.token.clone(),
            provenance: (&value.provenance).into(),
        }
    }
}

impl From<&ModelProvenance> for types::ModelProvenance {
    fn from(value: &ModelProvenance) -> Self {
        Self {
            provider_id: value.provider_id.clone(),
            model_id: value.model_id.clone(),
        }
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

impl TryFrom<types::Tool> for Tool {
    type Error = WasmError;

    fn try_from(value: types::Tool) -> Result<Self, Self::Error> {
        Ok(Self {
            name: value.name.into(),
            description: value.description,
            is_async: value.is_async,
            input_schema: serde_json::from_str(&value.input_schema)?,
            output_schema: value
                .output_schema
                .as_deref()
                .map(serde_json::from_str)
                .transpose()?,
            extensions: serde_json::from_str(&value.extensions)?,
        })
    }
}

impl From<&Tool> for types::Tool {
    fn from(value: &Tool) -> Self {
        Self {
            name: value.name.as_ref().into(),
            description: value.description.clone(),
            is_async: value.is_async,
            input_schema: json(&value.input_schema),
            output_schema: value.output_schema.as_ref().map(json),
            extensions: json(&value.extensions),
        }
    }
}

impl types::ToolContext {
    pub(crate) fn new(name: &str, definition: Option<&Tool>, value: &ToolContext) -> Self {
        let config = match &value.tool {
            ConfiguredTool::Tool(tool) => &tool.config,
            ConfiguredTool::Toolkit(toolkit, _) => &toolkit.config,
        };
        Self {
            tool: types::Configured {
                name: name.into(),
                config: json(config),
            },
            definition: definition.map(Into::into),
            agent_id: value.agent_id.into(),
            call_id: value.call_id.as_ref().into(),
            role_extensions: json(&value.role_extensions),
        }
    }
}

impl From<&ToolKey> for types::ToolKey {
    fn from(value: &ToolKey) -> Self {
        match value {
            ToolKey::Tool(alias) => Self::Tool(alias.as_ref().into()),
            ToolKey::Toolkit(toolkit, alias) => {
                Self::Toolkit((toolkit.as_ref().into(), alias.as_ref().into()))
            }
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

impl From<&ToolCall> for types::ToolCall {
    fn from(value: &ToolCall) -> Self {
        Self {
            id: value.id.as_ref().into(),
            tool: (&value.tool).into(),
            is_async: value.is_async,
            input: json(&value.input),
        }
    }
}

impl TryFrom<types::ToolCall> for ToolCall {
    type Error = WasmError;

    fn try_from(value: types::ToolCall) -> Result<Self, Self::Error> {
        Ok(Self {
            id: value.id.into(),
            tool: value.tool.into(),
            is_async: value.is_async,
            input: serde_json::from_str(&value.input)?,
        })
    }
}

impl From<&ToolResult> for types::ToolResult {
    fn from(value: &ToolResult) -> Self {
        Self {
            call_id: value.call_id.as_ref().into(),
            output: (&value.output).into(),
        }
    }
}

impl TryFrom<types::ToolResult> for ToolResult {
    type Error = WasmError;

    fn try_from(value: types::ToolResult) -> Result<Self, Self::Error> {
        Ok(Self {
            call_id: value.call_id.into(),
            output: value.output.try_into()?,
        })
    }
}

impl From<&ToolOutput> for types::ToolOutput {
    fn from(value: &ToolOutput) -> Self {
        Self {
            content: value.content.iter().map(Into::into).collect(),
            structured_content: value.structured_content.as_ref().map(ToString::to_string),
            is_error: value.is_error,
        }
    }
}

impl TryFrom<types::ToolOutput> for ToolOutput {
    type Error = WasmError;

    fn try_from(value: types::ToolOutput) -> Result<Self, Self::Error> {
        Ok(Self {
            content: value.content.into_iter().map(Into::into).collect(),
            structured_content: value
                .structured_content
                .as_deref()
                .map(serde_json::from_str)
                .transpose()?,
            is_error: value.is_error,
        })
    }
}

impl TryFrom<types::Prompt> for Prompt {
    type Error = WasmError;

    fn try_from(value: types::Prompt) -> Result<Self, Self::Error> {
        Ok(Self {
            name: value.name.into(),
            input_schema: serde_json::from_str(&value.input_schema)?,
            extensions: serde_json::from_str(&value.extensions)?,
        })
    }
}

impl types::PromptContext {
    pub(crate) fn new(name: &str, value: &PromptContext) -> Self {
        Self {
            prompt: types::Configured {
                name: name.into(),
                config: json(&value.prompt.config),
            },
            agent_id: value.agent_id.into(),
        }
    }
}

impl From<types::PromptResponse> for PromptResponse {
    fn from(value: types::PromptResponse) -> Self {
        Self {
            output: value.output.into_iter().map(Into::into).collect(),
        }
    }
}

impl From<types::PromptOutput> for PromptOutput {
    fn from(value: types::PromptOutput) -> Self {
        match value {
            types::PromptOutput::User(content) => {
                Self::User(content.into_iter().map(Into::into).collect())
            }
            types::PromptOutput::Assistant(content) => {
                Self::Assistant(content.into_iter().map(Into::into).collect())
            }
        }
    }
}

impl From<&ContentBlock> for types::ContentBlock {
    fn from(value: &ContentBlock) -> Self {
        match value {
            ContentBlock::Text(text) => Self::Text(text.clone()),
            ContentBlock::Attachment(a) => Self::Attachment(types::Attachment {
                blob_id: a.blob_id.into(),
                media_type: a.media_type.clone(),
                name: a.name.clone(),
            }),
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

impl From<&MessageOrigin> for types::MessageOrigin {
    fn from(value: &MessageOrigin) -> Self {
        match value {
            MessageOrigin::Client => Self::Client,
            MessageOrigin::ToolCall(call_id) => Self::ToolCall(call_id.as_ref().into()),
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

impl TryFrom<types::Workspace> for Workspace {
    type Error = WasmError;

    fn try_from(value: types::Workspace) -> Result<Self, Self::Error> {
        Ok(Self {
            name: value.name.into(),
            extensions: serde_json::from_str(&value.extensions)?,
        })
    }
}

impl From<WorkspaceId> for types::WorkspaceId {
    fn from(id: WorkspaceId) -> Self {
        let id = u128::from(id);
        Self {
            high: u64::try_from(id >> 64).expect("high bits fit in u64"),
            low: u64::try_from(id & u128::from(u64::MAX)).expect("low bits fit in u64"),
        }
    }
}

impl types::WorkspaceContext {
    pub(crate) fn new(name: &str, value: &WorkspaceContext) -> Self {
        Self {
            workspace: types::Configured {
                name: name.into(),
                config: json(&value.workspace.config),
            },
            agent_id: value.agent_id.into(),
            id: value.id.into(),
        }
    }
}

impl From<&WorkspaceWrite> for types::WorkspaceWrite {
    fn from(value: &WorkspaceWrite) -> Self {
        Self {
            path: value.path.clone(),
            content: value.content.clone(),
            expected: value.expected.clone(),
            create_parents: value.create_parents,
        }
    }
}

impl From<&WorkspaceCommand> for types::WorkspaceCommand {
    fn from(value: &WorkspaceCommand) -> Self {
        Self {
            id: value.id.clone(),
            program: value.program.clone(),
            args: value.args.clone(),
            env: value
                .env
                .iter()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
            cwd: value.cwd.clone(),
            pipe_stdin: value.pipe_stdin,
            timeout_ms: value.timeout_ms,
            output_limit: value.output_limit,
        }
    }
}

impl From<types::ProcessEvent> for ProcessEvent {
    fn from(value: types::ProcessEvent) -> Self {
        match value {
            types::ProcessEvent::Stdout(data) => Self::Stdout(data),
            types::ProcessEvent::Stderr(data) => Self::Stderr(data),
            types::ProcessEvent::Omitted((channel, count)) => Self::Omitted(
                match channel {
                    types::OutputChannel::Stdout => OutputChannel::Stdout,
                    types::OutputChannel::Stderr => OutputChannel::Stderr,
                },
                count,
            ),
            types::ProcessEvent::Exit(exit) => Self::Exit(match exit {
                types::WorkspaceExit::Code(code) => WorkspaceExit::Code(code),
                types::WorkspaceExit::Terminated => WorkspaceExit::Terminated,
                types::WorkspaceExit::TimedOut => WorkspaceExit::TimedOut,
            }),
        }
    }
}

impl From<ProcessEvent> for types::ProcessEvent {
    fn from(value: ProcessEvent) -> Self {
        match value {
            ProcessEvent::Stdout(data) => Self::Stdout(data),
            ProcessEvent::Stderr(data) => Self::Stderr(data),
            ProcessEvent::Omitted(channel, count) => Self::Omitted((
                match channel {
                    OutputChannel::Stdout => types::OutputChannel::Stdout,
                    OutputChannel::Stderr => types::OutputChannel::Stderr,
                },
                count,
            )),
            ProcessEvent::Exit(exit) => Self::Exit(match exit {
                WorkspaceExit::Code(code) => types::WorkspaceExit::Code(code),
                WorkspaceExit::Terminated => types::WorkspaceExit::Terminated,
                WorkspaceExit::TimedOut => types::WorkspaceExit::TimedOut,
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::{assert_matches, error::Error as _};
    use fleet_core::Configured;
    use serde_json::json;

    #[test]
    fn workspace_preserves_extensions() {
        let extensions = json!({
            "title": "Local directory",
            "config_schema": {
                "type": "object",
                "properties": {
                    "cwd": {
                        "type": "string",
                        "x-picker": "directory",
                    },
                },
            },
        });
        let workspace = types::Workspace {
            name: "local".into(),
            extensions: extensions.to_string(),
        };

        let workspace = Workspace::try_from(workspace).unwrap();

        assert_eq!(workspace.name.as_ref(), "local");
        assert_eq!(workspace.extensions, *extensions.as_object().unwrap());
    }

    #[test]
    fn workspace_context_preserves_identity_and_config() {
        let context = WorkspaceContext {
            workspace: Configured {
                name: "example:local".into(),
                config: JsonObject::from_iter([("cwd".into(), json!("/project"))]),
            },
            agent_id: 1.into(),
            id: u128::MAX.into(),
        };

        let context = types::WorkspaceContext::new("local", &context);
        let config: JsonObject = serde_json::from_str(&context.workspace.config).unwrap();

        assert_eq!(context.workspace.name, "local");
        assert_eq!(context.agent_id.high, 0);
        assert_eq!(context.agent_id.low, 1);
        assert_eq!(context.id.high, u64::MAX);
        assert_eq!(context.id.low, u64::MAX);
        assert_eq!(config["cwd"], "/project");
    }

    #[test]
    fn tool_output_preserves_structured_values() {
        for (structured_content, encoded) in [
            (None, None),
            (
                Some(json!({
                    "ok": true,
                })),
                Some(r#"{"ok":true}"#),
            ),
            (Some(json!(["a", "b"])), Some(r#"["a","b"]"#)),
            (Some(json!("done")), Some(r#""done""#)),
            (Some(json!(1.5)), Some("1.5")),
            (Some(json!(false)), Some("false")),
            (Some(json!(null)), Some("null")),
        ] {
            let output = ToolOutput {
                content: vec![],
                structured_content,
                is_error: false,
            };

            let converted = types::ToolOutput::from(&output);

            assert_eq!(converted.structured_content.as_deref(), encoded);
            assert_eq!(ToolOutput::try_from(converted).unwrap(), output);
        }
    }

    #[test]
    fn tool_output_rejects_invalid_structured_content() {
        let output = types::ToolOutput {
            content: vec![],
            structured_content: Some("done".into()),
            is_error: false,
        };

        let error = ToolOutput::try_from(output).unwrap_err();

        assert!(error.source().unwrap().is::<serde_json::Error>());
    }

    #[test]
    fn tool_keys_carry_toolkits() {
        let call = |tool| ToolCall {
            id: "call".into(),
            tool,
            is_async: false,
            input: JsonObject::new(),
        };
        let plain = ToolKey::Tool("read".into());
        let toolkit = ToolKey::Toolkit("linear".into(), "create_issue".into());
        let model_tool = ModelTool {
            key: toolkit.clone(),
            description: None,
            is_async: false,
            input_schema: JsonObject::new(),
        };

        let plain_call = types::ToolCall::from(&call(plain.clone()));
        let toolkit_call = types::ToolCall::from(&call(toolkit.clone()));
        let model_tool = types::ModelTool::from(&model_tool);
        let chunk =
            types::ModelResponseChunk::ToolCallStart((0, "call".into(), toolkit_call.tool.clone()));

        assert_matches!(&plain_call.tool, types::ToolKey::Tool(alias) if alias == "read");
        assert_matches!(
            &toolkit_call.tool,
            types::ToolKey::Toolkit((toolkit, alias)) if toolkit == "linear" && alias == "create_issue"
        );
        assert_matches!(
            &model_tool.key,
            types::ToolKey::Toolkit((toolkit, alias)) if toolkit == "linear" && alias == "create_issue"
        );
        assert_eq!(ToolCall::try_from(plain_call).unwrap(), call(plain));
        assert_eq!(
            ToolCall::try_from(toolkit_call).unwrap(),
            call(toolkit.clone())
        );
        assert_eq!(
            ModelResponseChunk::try_from(chunk).unwrap(),
            ModelResponseChunk::ToolCallStart(0, "call".into(), toolkit),
        );
    }
}
