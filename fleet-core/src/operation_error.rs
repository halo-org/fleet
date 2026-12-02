use crate::{
    ConfiguredTool, Error, EventCursor, ModelName, ModelsErrorKind, ParametersError, RoleName,
    StallReason, ToolAlias, ToolCallId, ToolKey, ToolName, ToolkitAlias, ToolkitName,
    ToolsErrorKind,
};
use core::fmt;

#[derive(Debug)]
pub enum OperationError<S, R, M, T> {
    ReadWakes(S),
    ReadEvents {
        cursor: EventCursor,
        source: S,
    },
    LoadAgent(S),
    LoadAgentState(S),
    ConsumeMessages(S),
    ParkAgent(S),
    StallAgent(S),
    SettleInterrupt(S),
    PrepareToolCall {
        call_id: ToolCallId,
        source: S,
    },
    AppendToolResult {
        call_id: ToolCallId,
        source: S,
    },
    AppendModelResponse {
        model: ModelName,
        source: S,
    },
    AppendCompaction {
        model: ModelName,
        source: S,
    },
    PublishModelResponseChunk {
        model: ModelName,
        source: S,
    },
    PublishCompactionStarted {
        model: ModelName,
        source: S,
    },
    LoadRole {
        role: RoleName,
        source: R,
    },
    LoadModel {
        model: ModelName,
        source: M,
    },
    LoadTools {
        role: RoleName,
        source: T,
    },
    ApplyModelParameters {
        role: RoleName,
        source: ParametersError,
    },
    ApplyToolParameters {
        role: RoleName,
        source: ParametersError,
    },
    ApplyToolkitParameters {
        role: RoleName,
        source: ParametersError,
    },
    ApplyExtensionParameters {
        role: RoleName,
        source: ParametersError,
    },
    GenerateModelResponse {
        model: ModelName,
        source: M,
    },
    CompactModelInput {
        model: ModelName,
        source: M,
    },
    ExecuteTool {
        tool: ConfiguredTool,
        call_id: ToolCallId,
        source: T,
    },
    ProduceInterruptedToolOutput {
        tool: ConfiguredTool,
        call_id: ToolCallId,
        source: T,
    },
    ProduceUnknownToolOutput {
        tool: ToolKey,
        call_id: ToolCallId,
        source: T,
    },
    RoleNotFound {
        role: RoleName,
    },
    ModelNotFound {
        role: RoleName,
        model: ModelName,
    },
    ToolNotFound {
        role: RoleName,
        alias: ToolAlias,
        tool: ToolName,
    },
    ToolkitNotFound {
        role: RoleName,
        alias: ToolkitAlias,
        toolkit: ToolkitName,
    },
    IncompleteModelResponse {
        model: ModelName,
        latest_event: EventCursor,
    },
}

impl<S, R, M, T> OperationError<S, R, M, T>
where
    M: Error<ModelsErrorKind>,
    T: Error<ToolsErrorKind>,
{
    pub fn stall_reason(&self) -> Option<StallReason> {
        match self {
            Self::RoleNotFound { role } => Some(StallReason::RoleNotFound { role: role.clone() }),
            Self::ModelNotFound { role, model } => Some(StallReason::ModelNotFound {
                role: role.clone(),
                model: model.clone(),
            }),
            Self::ToolNotFound { role, alias, tool } => Some(StallReason::ToolNotFound {
                role: role.clone(),
                alias: alias.clone(),
                tool: tool.clone(),
            }),
            Self::ToolkitNotFound {
                role,
                alias,
                toolkit,
            } => Some(StallReason::ToolkitNotFound {
                role: role.clone(),
                alias: alias.clone(),
                toolkit: toolkit.clone(),
            }),
            Self::ApplyModelParameters { role, source: _ } => {
                Some(StallReason::InvalidModelParameters { role: role.clone() })
            }
            Self::ApplyToolParameters { role, source: _ } => {
                Some(StallReason::InvalidToolParameters { role: role.clone() })
            }
            Self::ApplyToolkitParameters { role, source: _ } => {
                Some(StallReason::InvalidToolkitParameters { role: role.clone() })
            }
            Self::ApplyExtensionParameters { role, source: _ } => {
                Some(StallReason::InvalidExtensionParameters { role: role.clone() })
            }
            Self::LoadModel { model, source }
            | Self::GenerateModelResponse { model, source }
            | Self::CompactModelInput { model, source }
                if source.kind() == ModelsErrorKind::Rejected =>
            {
                Some(StallReason::ModelError {
                    model: model.clone(),
                })
            }
            Self::LoadTools { role, source } if source.kind() == ToolsErrorKind::Rejected => {
                Some(StallReason::ToolsError { role: role.clone() })
            }
            Self::ExecuteTool {
                tool: ConfiguredTool::Tool(tool),
                source,
                ..
            }
            | Self::ProduceInterruptedToolOutput {
                tool: ConfiguredTool::Tool(tool),
                source,
                ..
            } if source.kind() == ToolsErrorKind::Rejected => Some(StallReason::ToolError {
                tool: tool.name.clone(),
            }),
            Self::ExecuteTool {
                tool: ConfiguredTool::Toolkit(toolkit, _),
                source,
                ..
            }
            | Self::ProduceInterruptedToolOutput {
                tool: ConfiguredTool::Toolkit(toolkit, _),
                source,
                ..
            } if source.kind() == ToolsErrorKind::Rejected => Some(StallReason::ToolkitError {
                toolkit: toolkit.name.clone(),
            }),
            Self::ProduceUnknownToolOutput { tool, source, .. }
                if source.kind() == ToolsErrorKind::Rejected =>
            {
                Some(StallReason::UnknownToolError { tool: tool.clone() })
            }
            Self::ReadWakes(_)
            | Self::ReadEvents { .. }
            | Self::LoadAgent(_)
            | Self::LoadAgentState(_)
            | Self::ConsumeMessages(_)
            | Self::ParkAgent(_)
            | Self::StallAgent(_)
            | Self::SettleInterrupt(_)
            | Self::PrepareToolCall { .. }
            | Self::AppendToolResult { .. }
            | Self::AppendModelResponse { .. }
            | Self::AppendCompaction { .. }
            | Self::PublishModelResponseChunk { .. }
            | Self::PublishCompactionStarted { .. }
            | Self::LoadRole { .. }
            | Self::LoadModel { .. }
            | Self::LoadTools { .. }
            | Self::GenerateModelResponse { .. }
            | Self::CompactModelInput { .. }
            | Self::ExecuteTool { .. }
            | Self::ProduceInterruptedToolOutput { .. }
            | Self::ProduceUnknownToolOutput { .. }
            | Self::IncompleteModelResponse { .. } => None,
        }
    }
}

impl<S, R, M, T> fmt::Display for OperationError<S, R, M, T> {
    #[expect(
        clippy::too_many_lines,
        reason = "describes every operation in one place"
    )]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ReadWakes(_) => f.write_str("could not read wakes from store"),
            Self::ReadEvents { cursor, source: _ } => {
                write!(
                    f,
                    "could not read events from store at event cursor {cursor}",
                )
            }
            Self::LoadAgent(_) => f.write_str("could not load agent"),
            Self::LoadAgentState(_) => f.write_str("could not load agent state"),
            Self::ConsumeMessages(_) => f.write_str("could not consume messages"),
            Self::ParkAgent(_) => f.write_str("could not park agent"),
            Self::StallAgent(_) => f.write_str("could not stall agent"),
            Self::SettleInterrupt(_) => f.write_str("could not settle interrupt"),
            Self::PrepareToolCall { call_id, source: _ } => {
                write!(f, r#"could not prepare tool call "{call_id}""#)
            }
            Self::AppendToolResult { call_id, source: _ } => {
                write!(f, r#"could not append result for tool call "{call_id}""#)
            }
            Self::AppendModelResponse { model, source: _ } => {
                write!(f, r#"could not append response from model "{model}""#)
            }
            Self::AppendCompaction { model, source: _ } => {
                write!(f, r#"could not append compaction from model "{model}""#)
            }
            Self::PublishModelResponseChunk { model, source: _ } => {
                write!(
                    f,
                    r#"could not publish response chunk from model "{model}""#,
                )
            }
            Self::PublishCompactionStarted { model, source: _ } => {
                write!(
                    f,
                    r#"could not publish compaction start for model "{model}""#,
                )
            }
            Self::LoadRole { role, source: _ } => write!(f, r#"could not load role "{role}""#),
            Self::LoadModel { model, source: _ } => write!(f, r#"could not load model "{model}""#),
            Self::LoadTools { role, source: _ } => {
                write!(f, r#"could not load the tools of role "{role}""#)
            }
            Self::ApplyModelParameters { role, source: _ } => {
                write!(f, r#"could not apply model parameters for role "{role}""#)
            }
            Self::ApplyToolParameters { role, source: _ } => {
                write!(f, r#"could not apply tool parameters for role "{role}""#)
            }
            Self::ApplyToolkitParameters { role, source: _ } => {
                write!(f, r#"could not apply toolkit parameters for role "{role}""#)
            }
            Self::ApplyExtensionParameters { role, source: _ } => {
                write!(
                    f,
                    r#"could not apply extension parameters for role "{role}""#,
                )
            }
            Self::GenerateModelResponse { model, source: _ } => {
                write!(f, r#"could not generate response using model "{model}""#)
            }
            Self::CompactModelInput { model, source: _ } => {
                write!(f, r#"could not compact input using model "{model}""#)
            }
            Self::ExecuteTool {
                tool: ConfiguredTool::Tool(tool),
                call_id,
                source: _,
            } => {
                write!(
                    f,
                    r#"could not execute tool "{}" for tool call "{call_id}""#,
                    tool.name,
                )
            }
            Self::ExecuteTool {
                tool: ConfiguredTool::Toolkit(toolkit, tool),
                call_id,
                source: _,
            } => write!(
                f,
                r#"could not execute tool "{tool}" of toolkit "{}" for tool call "{call_id}""#,
                toolkit.name,
            ),
            Self::ProduceInterruptedToolOutput {
                tool: ConfiguredTool::Tool(tool),
                call_id,
                source: _,
            } => write!(
                f,
                r#"could not produce interrupted output from tool "{}" for tool call "{call_id}""#,
                tool.name,
            ),
            Self::ProduceInterruptedToolOutput {
                tool: ConfiguredTool::Toolkit(toolkit, tool),
                call_id,
                source: _,
            } => write!(
                f,
                r#"could not produce interrupted output from tool "{tool}" of toolkit "{}" for tool call "{call_id}""#,
                toolkit.name,
            ),
            Self::ProduceUnknownToolOutput {
                tool: ToolKey::Tool(tool),
                call_id,
                source: _,
            } => write!(
                f,
                r#"could not produce output for unknown tool "{tool}" for tool call "{call_id}""#,
            ),
            Self::ProduceUnknownToolOutput {
                tool: ToolKey::Toolkit(toolkit, tool),
                call_id,
                source: _,
            } => write!(
                f,
                r#"could not produce output for unknown tool "{tool}" of toolkit "{toolkit}" for tool call "{call_id}""#,
            ),
            Self::RoleNotFound { role } => write!(f, r#"could not find role "{role}""#),
            Self::ModelNotFound { role, model } => {
                write!(f, r#"could not find model "{model}" used by role "{role}""#)
            }
            Self::ToolNotFound { role, alias, tool } => write!(
                f,
                r#"could not find tool "{tool}" used as "{alias}" by role "{role}""#,
            ),
            Self::ToolkitNotFound {
                role,
                alias,
                toolkit,
            } => write!(
                f,
                r#"could not find toolkit "{toolkit}" used as "{alias}" by role "{role}""#,
            ),
            Self::IncompleteModelResponse {
                model,
                latest_event,
            } => write!(
                f,
                r#"model "{model}" finished streaming without a final response after event {latest_event}"#,
            ),
        }
    }
}

impl<S, R, M, T> core::error::Error for OperationError<S, R, M, T>
where
    S: core::error::Error + 'static,
    R: core::error::Error + 'static,
    M: core::error::Error + 'static,
    T: core::error::Error + 'static,
{
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::ReadWakes(source)
            | Self::ReadEvents { source, .. }
            | Self::LoadAgent(source)
            | Self::LoadAgentState(source)
            | Self::ConsumeMessages(source)
            | Self::ParkAgent(source)
            | Self::StallAgent(source)
            | Self::SettleInterrupt(source)
            | Self::PrepareToolCall { source, .. }
            | Self::AppendToolResult { source, .. }
            | Self::AppendModelResponse { source, .. }
            | Self::AppendCompaction { source, .. }
            | Self::PublishModelResponseChunk { source, .. }
            | Self::PublishCompactionStarted { source, .. } => Some(source),
            Self::LoadRole { source, .. } => Some(source),
            Self::LoadModel { source, .. }
            | Self::GenerateModelResponse { source, .. }
            | Self::CompactModelInput { source, .. } => Some(source),
            Self::LoadTools { source, .. }
            | Self::ExecuteTool { source, .. }
            | Self::ProduceInterruptedToolOutput { source, .. }
            | Self::ProduceUnknownToolOutput { source, .. } => Some(source),
            Self::ApplyModelParameters { source, .. }
            | Self::ApplyToolParameters { source, .. }
            | Self::ApplyToolkitParameters { source, .. }
            | Self::ApplyExtensionParameters { source, .. } => Some(source),
            Self::RoleNotFound { .. }
            | Self::ModelNotFound { .. }
            | Self::ToolNotFound { .. }
            | Self::ToolkitNotFound { .. }
            | Self::IncompleteModelResponse { .. } => None,
        }
    }
}
