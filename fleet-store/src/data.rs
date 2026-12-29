use fleet_core::{JsonObject, JsonValue, ToolKey};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Agent {
    pub id: u128,
    pub role: Configured,
    pub extensions: JsonObject,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    pub id: u128,
    /// Absent for a client, as in earlier records.
    #[serde(default, skip_serializing_if = "is_client")]
    pub origin: MessageOrigin,
    pub mode: MessageMode,
    pub content: Vec<ContentBlock>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ContentBlock {
    Text(String),
    Image(u128),
    Attachment {
        blob_id: u128,
        media_type: String,
        name: Option<String>,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum MessageOrigin {
    #[default]
    Client,
    ToolCall(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum MessageMode {
    Steer,
    Queue,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Event {
    pub cursor: u128,
    pub payload: EventPayload,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum EventPayload {
    /// The origin is last and absent for a client, as in earlier records.
    Input(
        u128,
        Vec<ContentBlock>,
        #[serde(default, skip_serializing_if = "is_client")] MessageOrigin,
    ),
    ModelResponse(ModelResponse),
    ToolCallDetached(String, ToolDetach),
    ToolResult(ToolResult),
    Compaction(Compaction),
    TurnEnd(TurnEnd),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelResponse {
    pub output: Vec<ModelOutput>,
    pub usage: ModelUsage,
    pub provenance: ModelProvenance,
    pub continuation_token: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ModelOutput {
    Text(String),
    Reasoning(ModelReasoning),
    ToolCall(ToolCall),
    ProviderToolCall(ModelProviderToolCall),
    Opaque(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelReasoning {
    pub content: Option<String>,
    pub redacted_content: Option<String>,
    pub attestation: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelProviderToolCall {
    pub call_id: String,
    pub name: String,
    pub content: Option<String>,
    pub payload: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelUsage {
    pub input: u32,
    pub output: u32,
    pub cache_read: u32,
    pub cache_write: u32,
    /// Absent in records written before context size was tracked separately.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelProvenance {
    pub provider_id: String,
    pub model_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Compaction {
    pub last_event: u128,
    pub input: Vec<ModelInput>,
    pub pending_tool_calls: Vec<ToolCall>,
    pub usage: ModelUsage,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ModelInput {
    /// Input from a client, as in earlier records.
    User(Vec<ContentBlock>),
    /// Input from a tool call.
    UserFromToolCall(String, Vec<ContentBlock>),
    Assistant(ModelProvenance, Vec<ModelOutput>),
    ToolCallDetached(ToolResult),
    ToolResult(ToolResult),
    Compaction(ModelProvenance, ModelCompaction),
    TurnEnd(TurnEnd),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCompaction {
    pub content: Option<String>,
    pub redacted_content: Option<String>,
    pub attestation: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    /// Absent for a tool of the role, as in earlier records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub toolkit: Option<String>,
    pub tool: String,
    pub is_async: bool,
    pub input: JsonObject,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolResult {
    pub call_id: String,
    pub output: ToolOutput,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolOutput {
    pub content: Vec<ContentBlock>,
    /// Null when absent, as in earlier records, and omitted when present but null.
    #[serde(default = "present_null", skip_serializing_if = "is_present_null")]
    pub structured_content: Option<JsonValue>,
    pub is_error: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolDetach {
    pub output: ToolOutput,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TurnEnd {
    Completed,
    ToolRequested,
    Interrupted,
    Refused(ModelRefusal),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelRefusal {
    pub message: String,
    pub provenance: ModelProvenance,
    pub usage: Option<ModelUsage>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum StallReason {
    RoleNotFound {
        role: String,
    },
    ModelNotFound {
        role: String,
        model: String,
    },
    ToolNotFound {
        role: String,
        alias: String,
        tool: String,
    },
    ToolkitNotFound {
        role: String,
        alias: String,
        toolkit: String,
    },
    InvalidModelParameters {
        role: String,
    },
    InvalidToolParameters {
        role: String,
    },
    InvalidToolkitParameters {
        role: String,
    },
    InvalidExtensionParameters {
        role: String,
    },
    ModelError {
        model: String,
    },
    ToolsError {
        role: String,
    },
    ToolError {
        tool: String,
    },
    ToolkitError {
        toolkit: String,
    },
    UnknownToolError {
        /// Absent for a tool of the role, as in earlier records.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        toolkit: Option<String>,
        alias: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Role {
    pub name: String,
    pub parameters: BTreeMap<String, RoleParameter>,
    pub model: Configured,
    pub tools: BTreeMap<String, RoleTool>,
    /// Absent when empty, as in earlier records.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub toolkits: BTreeMap<String, RoleToolkit>,
    pub system_prompt: String,
    pub compaction: Option<RoleCompaction>,
    pub extensions: JsonObject,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleParameter {
    pub target: RoleParameterTarget,
    pub extensions: JsonObject,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RoleParameterTarget {
    Model(Vec<String>),
    Tool(String, Vec<String>),
    Toolkit(String, Vec<String>),
    Extensions(Vec<String>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleTool {
    pub name: String,
    pub config: JsonObject,
    /// Absent when false, as in earlier records.
    #[serde(default, skip_serializing_if = "core::ops::Not::not")]
    pub is_hidden: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleToolkit {
    pub name: String,
    pub config: JsonObject,
    /// Absent when false, as in earlier records.
    #[serde(default, skip_serializing_if = "core::ops::Not::not")]
    pub is_hidden: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleCompaction {
    pub threshold: Option<u32>,
    pub instructions: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Configured {
    pub name: String,
    pub config: JsonObject,
}

impl From<fleet_core::Agent> for Agent {
    fn from(value: fleet_core::Agent) -> Self {
        Self {
            id: value.id.into(),
            role: value.role.into(),
            extensions: value.extensions,
        }
    }
}

impl From<Agent> for fleet_core::Agent {
    fn from(value: Agent) -> Self {
        Self {
            id: value.id.into(),
            role: value.role.into(),
            extensions: value.extensions,
        }
    }
}

impl From<fleet_core::Message> for Message {
    fn from(value: fleet_core::Message) -> Self {
        Self {
            id: value.id.into(),
            origin: value.origin.into(),
            mode: value.mode.into(),
            content: value.content.into_iter().map(Into::into).collect(),
        }
    }
}

impl From<Message> for fleet_core::Message {
    fn from(value: Message) -> Self {
        Self {
            id: value.id.into(),
            origin: value.origin.into(),
            mode: value.mode.into(),
            content: value.content.into_iter().map(Into::into).collect(),
        }
    }
}

impl From<fleet_core::ContentBlock> for ContentBlock {
    fn from(value: fleet_core::ContentBlock) -> Self {
        match value {
            fleet_core::ContentBlock::Text(value_0) => Self::Text(value_0),
            fleet_core::ContentBlock::Attachment(a)
                if a.media_type == "image/*" && a.name.is_none() =>
            {
                Self::Image(a.blob_id.into())
            }
            fleet_core::ContentBlock::Attachment(a) => Self::Attachment {
                blob_id: a.blob_id.into(),
                media_type: a.media_type,
                name: a.name,
            },
        }
    }
}

impl From<ContentBlock> for fleet_core::ContentBlock {
    fn from(value: ContentBlock) -> Self {
        match value {
            ContentBlock::Text(value_0) => Self::Text(value_0),
            ContentBlock::Image(id) => Self::Attachment(fleet_core::Attachment {
                blob_id: id.into(),
                media_type: "image/*".into(),
                name: None,
            }),
            ContentBlock::Attachment {
                blob_id,
                media_type,
                name,
            } => Self::Attachment(fleet_core::Attachment {
                blob_id: blob_id.into(),
                media_type,
                name,
            }),
        }
    }
}

impl From<fleet_core::MessageOrigin> for MessageOrigin {
    fn from(value: fleet_core::MessageOrigin) -> Self {
        match value {
            fleet_core::MessageOrigin::Client => Self::Client,
            fleet_core::MessageOrigin::ToolCall(value_0) => Self::ToolCall(value_0.into()),
        }
    }
}

impl From<MessageOrigin> for fleet_core::MessageOrigin {
    fn from(value: MessageOrigin) -> Self {
        match value {
            MessageOrigin::Client => Self::Client,
            MessageOrigin::ToolCall(value_0) => Self::ToolCall(value_0.into()),
        }
    }
}

impl From<fleet_core::MessageMode> for MessageMode {
    fn from(value: fleet_core::MessageMode) -> Self {
        match value {
            fleet_core::MessageMode::Steer => Self::Steer,
            fleet_core::MessageMode::Queue => Self::Queue,
        }
    }
}

impl From<MessageMode> for fleet_core::MessageMode {
    fn from(value: MessageMode) -> Self {
        match value {
            MessageMode::Steer => Self::Steer,
            MessageMode::Queue => Self::Queue,
        }
    }
}

impl From<fleet_core::Event> for Event {
    fn from(value: fleet_core::Event) -> Self {
        Self {
            cursor: value.cursor.into(),
            payload: value.payload.into(),
        }
    }
}

impl From<Event> for fleet_core::Event {
    fn from(value: Event) -> Self {
        Self {
            cursor: value.cursor.into(),
            payload: value.payload.into(),
        }
    }
}

impl From<fleet_core::EventPayload> for EventPayload {
    fn from(value: fleet_core::EventPayload) -> Self {
        match value {
            fleet_core::EventPayload::Input(value_0, value_1, value_2) => Self::Input(
                value_0.into(),
                value_2.into_iter().map(Into::into).collect(),
                value_1.into(),
            ),
            fleet_core::EventPayload::ModelResponse(value_0) => Self::ModelResponse(value_0.into()),
            fleet_core::EventPayload::ToolCallDetached(value_0, value_1) => Self::ToolCallDetached(
                value_0.into(),
                ToolDetach {
                    output: value_1.into(),
                },
            ),
            fleet_core::EventPayload::ToolResult(value_0) => Self::ToolResult(value_0.into()),
            fleet_core::EventPayload::Compaction(value_0) => Self::Compaction(value_0.into()),
            fleet_core::EventPayload::TurnEnd(value_0) => Self::TurnEnd(value_0.into()),
        }
    }
}

impl From<EventPayload> for fleet_core::EventPayload {
    fn from(value: EventPayload) -> Self {
        match value {
            EventPayload::Input(value_0, value_1, value_2) => Self::Input(
                value_0.into(),
                value_2.into(),
                value_1.into_iter().map(Into::into).collect(),
            ),
            EventPayload::ModelResponse(value_0) => Self::ModelResponse(value_0.into()),
            EventPayload::ToolCallDetached(value_0, value_1) => {
                Self::ToolCallDetached(value_0.into(), value_1.output.into())
            }
            EventPayload::ToolResult(value_0) => Self::ToolResult(value_0.into()),
            EventPayload::Compaction(value_0) => Self::Compaction(value_0.into()),
            EventPayload::TurnEnd(value_0) => Self::TurnEnd(value_0.into()),
        }
    }
}

impl From<fleet_core::ModelResponse> for ModelResponse {
    fn from(value: fleet_core::ModelResponse) -> Self {
        Self {
            output: value.output.into_iter().map(Into::into).collect(),
            usage: value.usage.into(),
            provenance: value.provenance.into(),
            continuation_token: value.continuation_token,
        }
    }
}

impl From<ModelResponse> for fleet_core::ModelResponse {
    fn from(value: ModelResponse) -> Self {
        Self {
            output: value.output.into_iter().map(Into::into).collect(),
            usage: value.usage.into(),
            provenance: value.provenance.into(),
            continuation_token: value.continuation_token,
        }
    }
}

impl From<fleet_core::ModelOutput> for ModelOutput {
    fn from(value: fleet_core::ModelOutput) -> Self {
        match value {
            fleet_core::ModelOutput::Text(value_0) => Self::Text(value_0),
            fleet_core::ModelOutput::Reasoning(value_0) => Self::Reasoning(value_0.into()),
            fleet_core::ModelOutput::ToolCall(value_0) => Self::ToolCall(value_0.into()),
            fleet_core::ModelOutput::ProviderToolCall(value_0) => {
                Self::ProviderToolCall(value_0.into())
            }
            fleet_core::ModelOutput::Opaque(data) => Self::Opaque(data),
        }
    }
}

impl From<ModelOutput> for fleet_core::ModelOutput {
    fn from(value: ModelOutput) -> Self {
        match value {
            ModelOutput::Text(value_0) => Self::Text(value_0),
            ModelOutput::Reasoning(value_0) => Self::Reasoning(value_0.into()),
            ModelOutput::ToolCall(value_0) => Self::ToolCall(value_0.into()),
            ModelOutput::ProviderToolCall(value_0) => Self::ProviderToolCall(value_0.into()),
            ModelOutput::Opaque(data) => Self::Opaque(data),
        }
    }
}

impl From<fleet_core::ModelReasoning> for ModelReasoning {
    fn from(value: fleet_core::ModelReasoning) -> Self {
        Self {
            content: value.content,
            redacted_content: value.redacted_content,
            attestation: value.attestation,
        }
    }
}

impl From<ModelReasoning> for fleet_core::ModelReasoning {
    fn from(value: ModelReasoning) -> Self {
        Self {
            content: value.content,
            redacted_content: value.redacted_content,
            attestation: value.attestation,
        }
    }
}

impl From<fleet_core::ModelProviderToolCall> for ModelProviderToolCall {
    fn from(value: fleet_core::ModelProviderToolCall) -> Self {
        Self {
            call_id: value.call_id.into(),
            name: value.name.into(),
            content: value.content,
            payload: value.payload,
        }
    }
}

impl From<ModelProviderToolCall> for fleet_core::ModelProviderToolCall {
    fn from(value: ModelProviderToolCall) -> Self {
        Self {
            call_id: value.call_id.into(),
            name: value.name.into(),
            content: value.content,
            payload: value.payload,
        }
    }
}

impl From<fleet_core::ModelUsage> for ModelUsage {
    fn from(value: fleet_core::ModelUsage) -> Self {
        Self {
            input: value.input,
            output: value.output,
            cache_read: value.cache_read,
            cache_write: value.cache_write,
            context: Some(value.context),
        }
    }
}

impl From<ModelUsage> for fleet_core::ModelUsage {
    fn from(value: ModelUsage) -> Self {
        Self {
            input: value.input,
            output: value.output,
            cache_read: value.cache_read,
            cache_write: value.cache_write,
            context: value
                .context
                .unwrap_or_else(|| value.input.saturating_add(value.output)),
        }
    }
}

impl From<fleet_core::ModelProvenance> for ModelProvenance {
    fn from(value: fleet_core::ModelProvenance) -> Self {
        Self {
            provider_id: value.provider_id,
            model_id: value.model_id,
        }
    }
}

impl From<ModelProvenance> for fleet_core::ModelProvenance {
    fn from(value: ModelProvenance) -> Self {
        Self {
            provider_id: value.provider_id,
            model_id: value.model_id,
        }
    }
}

impl From<fleet_core::Compaction> for Compaction {
    fn from(value: fleet_core::Compaction) -> Self {
        Self {
            last_event: value.last_event.into(),
            input: value.input.into_iter().map(Into::into).collect(),
            pending_tool_calls: value
                .pending_tool_calls
                .into_iter()
                .map(Into::into)
                .collect(),
            usage: value.usage.into(),
        }
    }
}

impl From<Compaction> for fleet_core::Compaction {
    fn from(value: Compaction) -> Self {
        Self {
            last_event: value.last_event.into(),
            input: value.input.into_iter().map(Into::into).collect(),
            pending_tool_calls: value
                .pending_tool_calls
                .into_iter()
                .map(Into::into)
                .collect(),
            usage: value.usage.into(),
        }
    }
}

impl From<fleet_core::ModelInput> for ModelInput {
    fn from(value: fleet_core::ModelInput) -> Self {
        match value {
            fleet_core::ModelInput::User(fleet_core::MessageOrigin::Client, value_1) => {
                Self::User(value_1.into_iter().map(Into::into).collect())
            }
            fleet_core::ModelInput::User(fleet_core::MessageOrigin::ToolCall(value_0), value_1) => {
                Self::UserFromToolCall(
                    value_0.into(),
                    value_1.into_iter().map(Into::into).collect(),
                )
            }
            fleet_core::ModelInput::Assistant(value_0, value_1) => Self::Assistant(
                value_0.into(),
                value_1.into_iter().map(Into::into).collect(),
            ),
            fleet_core::ModelInput::ToolCallDetached(value_0) => {
                Self::ToolCallDetached(value_0.into())
            }
            fleet_core::ModelInput::ToolResult(value_0) => Self::ToolResult(value_0.into()),
            fleet_core::ModelInput::TurnEnd(value_0) => Self::TurnEnd(value_0.into()),
            fleet_core::ModelInput::Compaction(value_0, value_1) => {
                Self::Compaction(value_0.into(), value_1.into())
            }
        }
    }
}

impl From<ModelInput> for fleet_core::ModelInput {
    fn from(value: ModelInput) -> Self {
        match value {
            ModelInput::User(value_0) => Self::User(
                fleet_core::MessageOrigin::Client,
                value_0.into_iter().map(Into::into).collect(),
            ),
            ModelInput::UserFromToolCall(value_0, value_1) => Self::User(
                fleet_core::MessageOrigin::ToolCall(value_0.into()),
                value_1.into_iter().map(Into::into).collect(),
            ),
            ModelInput::Assistant(value_0, value_1) => Self::Assistant(
                value_0.into(),
                value_1.into_iter().map(Into::into).collect(),
            ),
            ModelInput::ToolCallDetached(value_0) => Self::ToolCallDetached(value_0.into()),
            ModelInput::ToolResult(value_0) => Self::ToolResult(value_0.into()),
            ModelInput::TurnEnd(value_0) => Self::TurnEnd(value_0.into()),
            ModelInput::Compaction(value_0, value_1) => {
                Self::Compaction(value_0.into(), value_1.into())
            }
        }
    }
}

impl From<fleet_core::ModelCompaction> for ModelCompaction {
    fn from(value: fleet_core::ModelCompaction) -> Self {
        Self {
            content: value.content,
            redacted_content: value.redacted_content,
            attestation: value.attestation,
        }
    }
}

impl From<ModelCompaction> for fleet_core::ModelCompaction {
    fn from(value: ModelCompaction) -> Self {
        Self {
            content: value.content,
            redacted_content: value.redacted_content,
            attestation: value.attestation,
        }
    }
}

impl From<fleet_core::ToolCall> for ToolCall {
    fn from(value: fleet_core::ToolCall) -> Self {
        let (toolkit, tool) = split_tool_key(value.tool);

        Self {
            id: value.id.into(),
            toolkit,
            tool,
            is_async: value.is_async,
            input: value.input,
        }
    }
}

impl From<ToolCall> for fleet_core::ToolCall {
    fn from(value: ToolCall) -> Self {
        Self {
            id: value.id.into(),
            tool: tool_key(value.toolkit, value.tool),
            is_async: value.is_async,
            input: value.input,
        }
    }
}

impl From<fleet_core::ToolResult> for ToolResult {
    fn from(value: fleet_core::ToolResult) -> Self {
        Self {
            call_id: value.call_id.into(),
            output: value.output.into(),
        }
    }
}

impl From<ToolResult> for fleet_core::ToolResult {
    fn from(value: ToolResult) -> Self {
        Self {
            call_id: value.call_id.into(),
            output: value.output.into(),
        }
    }
}

impl From<fleet_core::ToolOutput> for ToolOutput {
    fn from(value: fleet_core::ToolOutput) -> Self {
        Self {
            content: value.content.into_iter().map(Into::into).collect(),
            structured_content: value.structured_content,
            is_error: value.is_error,
        }
    }
}

impl From<ToolOutput> for fleet_core::ToolOutput {
    fn from(value: ToolOutput) -> Self {
        Self {
            content: value.content.into_iter().map(Into::into).collect(),
            structured_content: value.structured_content,
            is_error: value.is_error,
        }
    }
}

impl From<fleet_core::ModelRefusal> for ModelRefusal {
    fn from(value: fleet_core::ModelRefusal) -> Self {
        Self {
            message: value.message,
            provenance: value.provenance.into(),
            usage: value.usage.map(Into::into),
        }
    }
}

impl From<fleet_core::TurnEnd> for TurnEnd {
    fn from(value: fleet_core::TurnEnd) -> Self {
        match value {
            fleet_core::TurnEnd::Completed => Self::Completed,
            fleet_core::TurnEnd::ToolRequested => Self::ToolRequested,
            fleet_core::TurnEnd::Interrupted => Self::Interrupted,
            fleet_core::TurnEnd::Refused(refusal) => Self::Refused(refusal.into()),
        }
    }
}

impl From<TurnEnd> for fleet_core::TurnEnd {
    fn from(value: TurnEnd) -> Self {
        match value {
            TurnEnd::Completed => Self::Completed,
            TurnEnd::ToolRequested => Self::ToolRequested,
            TurnEnd::Interrupted => Self::Interrupted,
            TurnEnd::Refused(refusal) => Self::Refused(fleet_core::ModelRefusal {
                message: refusal.message,
                provenance: refusal.provenance.into(),
                usage: refusal.usage.map(Into::into),
            }),
        }
    }
}

impl From<fleet_core::StallReason> for StallReason {
    fn from(value: fleet_core::StallReason) -> Self {
        use fleet_core::StallReason as Reason;

        match value {
            Reason::RoleNotFound { role } => Self::RoleNotFound { role: role.into() },
            Reason::ModelNotFound { role, model } => Self::ModelNotFound {
                role: role.into(),
                model: model.into(),
            },
            Reason::ToolNotFound { role, alias, tool } => Self::ToolNotFound {
                role: role.into(),
                alias: alias.into(),
                tool: tool.into(),
            },
            Reason::ToolkitNotFound {
                role,
                alias,
                toolkit,
            } => Self::ToolkitNotFound {
                role: role.into(),
                alias: alias.into(),
                toolkit: toolkit.into(),
            },
            Reason::InvalidModelParameters { role } => {
                Self::InvalidModelParameters { role: role.into() }
            }
            Reason::InvalidToolParameters { role } => {
                Self::InvalidToolParameters { role: role.into() }
            }
            Reason::InvalidToolkitParameters { role } => {
                Self::InvalidToolkitParameters { role: role.into() }
            }
            Reason::InvalidExtensionParameters { role } => {
                Self::InvalidExtensionParameters { role: role.into() }
            }
            Reason::ModelError { model } => Self::ModelError {
                model: model.into(),
            },
            Reason::ToolsError { role } => Self::ToolsError { role: role.into() },
            Reason::ToolError { tool } => Self::ToolError { tool: tool.into() },
            Reason::ToolkitError { toolkit } => Self::ToolkitError {
                toolkit: toolkit.into(),
            },
            Reason::UnknownToolError { tool } => {
                let (toolkit, alias) = split_tool_key(tool);
                Self::UnknownToolError { toolkit, alias }
            }
        }
    }
}

impl From<StallReason> for fleet_core::StallReason {
    fn from(value: StallReason) -> Self {
        match value {
            StallReason::RoleNotFound { role } => Self::RoleNotFound { role: role.into() },
            StallReason::ModelNotFound { role, model } => Self::ModelNotFound {
                role: role.into(),
                model: model.into(),
            },
            StallReason::ToolNotFound { role, alias, tool } => Self::ToolNotFound {
                role: role.into(),
                alias: alias.into(),
                tool: tool.into(),
            },
            StallReason::ToolkitNotFound {
                role,
                alias,
                toolkit,
            } => Self::ToolkitNotFound {
                role: role.into(),
                alias: alias.into(),
                toolkit: toolkit.into(),
            },
            StallReason::InvalidModelParameters { role } => {
                Self::InvalidModelParameters { role: role.into() }
            }
            StallReason::InvalidToolParameters { role } => {
                Self::InvalidToolParameters { role: role.into() }
            }
            StallReason::InvalidToolkitParameters { role } => {
                Self::InvalidToolkitParameters { role: role.into() }
            }
            StallReason::InvalidExtensionParameters { role } => {
                Self::InvalidExtensionParameters { role: role.into() }
            }
            StallReason::ModelError { model } => Self::ModelError {
                model: model.into(),
            },
            StallReason::ToolsError { role } => Self::ToolsError { role: role.into() },
            StallReason::ToolError { tool } => Self::ToolError { tool: tool.into() },
            StallReason::ToolkitError { toolkit } => Self::ToolkitError {
                toolkit: toolkit.into(),
            },
            StallReason::UnknownToolError { toolkit, alias } => Self::UnknownToolError {
                tool: tool_key(toolkit, alias),
            },
        }
    }
}

impl From<fleet_core::Role> for Role {
    fn from(value: fleet_core::Role) -> Self {
        Self {
            name: value.name.into(),
            parameters: value
                .parameters
                .into_iter()
                .map(|(name, parameter)| (name.into(), parameter.into()))
                .collect(),
            model: value.model.into(),
            tools: value
                .tools
                .into_iter()
                .map(|(alias, tool)| (alias.into(), tool.into()))
                .collect(),
            toolkits: value
                .toolkits
                .into_iter()
                .map(|(alias, toolkit)| (alias.into(), toolkit.into()))
                .collect(),
            system_prompt: value.system_prompt,
            compaction: value.compaction.map(Into::into),
            extensions: value.extensions,
        }
    }
}

impl From<Role> for fleet_core::Role {
    fn from(value: Role) -> Self {
        Self {
            name: value.name.into(),
            parameters: value
                .parameters
                .into_iter()
                .map(|(name, parameter)| (name.into(), parameter.into()))
                .collect(),
            model: value.model.into(),
            tools: value
                .tools
                .into_iter()
                .map(|(alias, tool)| (alias.into(), tool.into()))
                .collect(),
            toolkits: value
                .toolkits
                .into_iter()
                .map(|(alias, toolkit)| (alias.into(), toolkit.into()))
                .collect(),
            system_prompt: value.system_prompt,
            compaction: value.compaction.map(Into::into),
            extensions: value.extensions,
        }
    }
}

impl From<fleet_core::RoleParameter> for RoleParameter {
    fn from(value: fleet_core::RoleParameter) -> Self {
        Self {
            target: value.target.into(),
            extensions: value.extensions,
        }
    }
}

impl From<RoleParameter> for fleet_core::RoleParameter {
    fn from(value: RoleParameter) -> Self {
        Self {
            target: value.target.into(),
            extensions: value.extensions,
        }
    }
}

impl From<fleet_core::RoleParameterTarget> for RoleParameterTarget {
    fn from(value: fleet_core::RoleParameterTarget) -> Self {
        match value {
            fleet_core::RoleParameterTarget::Model(path) => Self::Model(path),
            fleet_core::RoleParameterTarget::Tool(alias, path) => Self::Tool(alias.into(), path),
            fleet_core::RoleParameterTarget::Toolkit(alias, path) => {
                Self::Toolkit(alias.into(), path)
            }
            fleet_core::RoleParameterTarget::Extensions(path) => Self::Extensions(path),
        }
    }
}

impl From<RoleParameterTarget> for fleet_core::RoleParameterTarget {
    fn from(value: RoleParameterTarget) -> Self {
        match value {
            RoleParameterTarget::Model(path) => Self::Model(path),
            RoleParameterTarget::Tool(alias, path) => Self::Tool(alias.into(), path),
            RoleParameterTarget::Toolkit(alias, path) => Self::Toolkit(alias.into(), path),
            RoleParameterTarget::Extensions(path) => Self::Extensions(path),
        }
    }
}

impl From<fleet_core::RoleTool> for RoleTool {
    fn from(value: fleet_core::RoleTool) -> Self {
        Self {
            name: value.tool.name.into(),
            config: value.tool.config,
            is_hidden: value.is_hidden,
        }
    }
}

impl From<RoleTool> for fleet_core::RoleTool {
    fn from(value: RoleTool) -> Self {
        Self {
            tool: fleet_core::Configured {
                name: value.name.into(),
                config: value.config,
            },
            is_hidden: value.is_hidden,
        }
    }
}

impl From<fleet_core::RoleToolkit> for RoleToolkit {
    fn from(value: fleet_core::RoleToolkit) -> Self {
        Self {
            name: value.toolkit.name.into(),
            config: value.toolkit.config,
            is_hidden: value.is_hidden,
        }
    }
}

impl From<RoleToolkit> for fleet_core::RoleToolkit {
    fn from(value: RoleToolkit) -> Self {
        Self {
            toolkit: fleet_core::Configured {
                name: value.name.into(),
                config: value.config,
            },
            is_hidden: value.is_hidden,
        }
    }
}

impl From<fleet_core::RoleCompaction> for RoleCompaction {
    fn from(value: fleet_core::RoleCompaction) -> Self {
        Self {
            threshold: value.threshold,
            instructions: value.instructions,
        }
    }
}

impl From<RoleCompaction> for fleet_core::RoleCompaction {
    fn from(value: RoleCompaction) -> Self {
        Self {
            threshold: value.threshold,
            instructions: value.instructions,
        }
    }
}

impl<N: Into<String>> From<fleet_core::Configured<N>> for Configured {
    fn from(value: fleet_core::Configured<N>) -> Self {
        Self {
            name: value.name.into(),
            config: value.config,
        }
    }
}

impl<N: From<String>> From<Configured> for fleet_core::Configured<N> {
    fn from(value: Configured) -> Self {
        Self {
            name: value.name.into(),
            config: value.config,
        }
    }
}

pub fn tool_key(toolkit: Option<String>, tool: String) -> ToolKey {
    match toolkit {
        None => ToolKey::Tool(tool.into()),
        Some(toolkit) => ToolKey::Toolkit(toolkit.into(), tool.into()),
    }
}

fn split_tool_key(key: ToolKey) -> (Option<String>, String) {
    match key {
        ToolKey::Tool(tool) => (None, tool.into()),
        ToolKey::Toolkit(toolkit, tool) => (Some(toolkit.into()), tool.into()),
    }
}

#[expect(clippy::unnecessary_wraps, reason = "serde requires this signature")]
const fn present_null() -> Option<JsonValue> {
    Some(JsonValue::Null)
}

#[expect(clippy::ref_option, reason = "serde requires this signature")]
const fn is_present_null(value: &Option<JsonValue>) -> bool {
    matches!(value, Some(JsonValue::Null))
}

const fn is_client(origin: &MessageOrigin) -> bool {
    matches!(origin, MessageOrigin::Client)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn old_usage_records_infer_context_from_input_and_output() {
        let stored: ModelUsage = serde_json::from_value(json!({
            "input": 100,
            "output": 20,
            "cache_read": 80,
            "cache_write": 0,
        }))
        .unwrap();

        let usage = fleet_core::ModelUsage::from(stored);
        assert_eq!(usage.context, 120);
    }

    #[test]
    fn tool_output_stores_absent_as_null_and_null_as_omitted() {
        let values = [
            json!({
                "ok": true,
            }),
            json!(["a", "b"]),
            json!("done"),
            json!(1.5),
            json!(false),
        ];
        let cases = values
            .into_iter()
            .map(|value| {
                let stored = json!({
                    "content": [],
                    "structured_content": value,
                    "is_error": false,
                });
                (Some(value), stored)
            })
            .chain([
                (
                    None,
                    json!({
                        "content": [],
                        "structured_content": null,
                        "is_error": false,
                    }),
                ),
                (
                    Some(JsonValue::Null),
                    json!({
                        "content": [],
                        "is_error": false,
                    }),
                ),
            ]);

        for (structured_content, stored) in cases {
            let output = ToolOutput {
                content: vec![],
                structured_content,
                is_error: false,
            };

            assert_eq!(serde_json::to_value(&output).unwrap(), stored);
            assert_eq!(
                serde_json::from_value::<ToolOutput>(stored).unwrap(),
                output
            );
        }
    }

    #[test]
    fn tool_calls_store_a_toolkit_only_for_toolkit_tools() {
        let cases = [
            (
                ToolKey::Tool("read".into()),
                r#"{"id":"call","tool":"read","is_async":false,"input":{}}"#,
                r#"{"UnknownToolError":{"alias":"read"}}"#,
            ),
            (
                ToolKey::Toolkit("linear".into(), "create_issue".into()),
                r#"{"id":"call","toolkit":"linear","tool":"create_issue","is_async":false,"input":{}}"#,
                r#"{"UnknownToolError":{"toolkit":"linear","alias":"create_issue"}}"#,
            ),
        ];

        for (tool, stored_call, stored_reason) in cases {
            let call = fleet_core::ToolCall {
                id: "call".into(),
                tool: tool.clone(),
                is_async: false,
                input: JsonObject::new(),
            };
            let reason = fleet_core::StallReason::UnknownToolError { tool };

            assert_eq!(
                serde_json::to_string(&ToolCall::from(call.clone())).unwrap(),
                stored_call,
            );
            assert_eq!(
                fleet_core::ToolCall::from(serde_json::from_str::<ToolCall>(stored_call).unwrap()),
                call,
            );
            assert_eq!(
                serde_json::to_string(&StallReason::from(reason.clone())).unwrap(),
                stored_reason,
            );
            assert_eq!(
                fleet_core::StallReason::from(
                    serde_json::from_str::<StallReason>(stored_reason).unwrap()
                ),
                reason,
            );
        }
    }

    #[test]
    fn messages_store_an_origin_only_for_tool_calls() {
        let cases = [
            (
                fleet_core::MessageOrigin::Client,
                r#"{"id":1,"mode":"Queue","content":[]}"#,
                r#"{"Input":[1,[]]}"#,
                r#"{"User":[]}"#,
            ),
            (
                fleet_core::MessageOrigin::ToolCall("call".into()),
                r#"{"id":1,"origin":{"ToolCall":"call"},"mode":"Queue","content":[]}"#,
                r#"{"Input":[1,[],{"ToolCall":"call"}]}"#,
                r#"{"UserFromToolCall":["call",[]]}"#,
            ),
        ];

        for (origin, stored_message, stored_event, stored_input) in cases {
            let message = fleet_core::Message {
                id: 1.into(),
                origin: origin.clone(),
                mode: fleet_core::MessageMode::Queue,
                content: Vec::new(),
            };
            let event = fleet_core::EventPayload::Input(1.into(), origin.clone(), Vec::new());
            let input = fleet_core::ModelInput::User(origin, Vec::new());

            assert_eq!(
                serde_json::to_string(&Message::from(message.clone())).unwrap(),
                stored_message,
            );
            assert_eq!(
                fleet_core::Message::from(serde_json::from_str::<Message>(stored_message).unwrap()),
                message,
            );
            assert_eq!(
                serde_json::to_string(&EventPayload::from(event.clone())).unwrap(),
                stored_event,
            );
            assert_eq!(
                fleet_core::EventPayload::from(
                    serde_json::from_str::<EventPayload>(stored_event).unwrap()
                ),
                event,
            );
            assert_eq!(
                serde_json::to_string(&ModelInput::from(input.clone())).unwrap(),
                stored_input,
            );
            assert_eq!(
                fleet_core::ModelInput::from(
                    serde_json::from_str::<ModelInput>(stored_input).unwrap()
                ),
                input,
            );
        }
    }

    #[test]
    fn roles_store_toolkits_only_when_present() {
        let stored = json!({
            "name": "assistant",
            "parameters": {
                "team": {
                    "target": {
                        "Toolkit": ["linear", ["team"]],
                    },
                    "extensions": {},
                },
            },
            "model": {
                "name": "provider:model",
                "config": {},
            },
            "tools": {
                "read": {
                    "name": "files:read",
                    "config": {},
                },
            },
            "toolkits": {
                "linear": {
                    "name": "mcp:linear",
                    "config": {
                        "team": "fleet",
                    },
                    "is_hidden": true,
                },
            },
            "system_prompt": "",
            "compaction": null,
            "extensions": {},
        });
        let mut earlier = stored.clone();
        earlier["parameters"] = json!({});
        earlier.as_object_mut().unwrap().remove("toolkits");

        let role = fleet_core::Role::from(serde_json::from_value::<Role>(stored.clone()).unwrap());
        let earlier_role =
            fleet_core::Role::from(serde_json::from_value::<Role>(earlier.clone()).unwrap());

        assert_eq!(
            role.toolkits[&"linear".into()].toolkit.config,
            JsonObject::from_iter([("team".into(), "fleet".into())]),
        );
        assert!(role.toolkits[&"linear".into()].is_hidden);
        assert!(!role.tools[&"read".into()].is_hidden);
        assert_eq!(
            role.parameters[&"team".into()].target,
            fleet_core::RoleParameterTarget::Toolkit("linear".into(), vec!["team".into()]),
        );
        assert_eq!(earlier_role.toolkits, BTreeMap::new());
        assert_eq!(serde_json::to_value(Role::from(role)).unwrap(), stored);
        assert_eq!(
            serde_json::to_value(Role::from(earlier_role)).unwrap(),
            earlier
        );
    }
}
