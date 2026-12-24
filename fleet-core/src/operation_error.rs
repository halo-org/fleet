use crate::{
    ConfiguredTool, Error, EventCursor, ModelName, ModelsErrorKind, ParametersError, Recovery,
    RoleName, StallReason, Timestamp, ToolAlias, ToolCallId, ToolKey, ToolName, ToolkitAlias,
    ToolkitName, ToolsErrorKind,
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
    DetachToolCall {
        call_id: ToolCallId,
        source: S,
    },
    SuspendToolCall {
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
    AppendModelRefusal {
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
    InterruptTool {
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
    MissingSuspensionDeadline {
        tool: ConfiguredTool,
        call_id: ToolCallId,
    },
    IncompleteToolOutput {
        tool: ConfiguredTool,
        call_id: ToolCallId,
    },
}

/// A stall decided from an error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stall {
    pub reason: StallReason,
    pub until: Option<Timestamp>,
}

impl<S, R, M, T> OperationError<S, R, M, T>
where
    M: Error<ModelsErrorKind>,
    T: Error<ToolsErrorKind>,
{
    /// Returns the stall for an error that retrying cannot fix now.
    pub fn stall(&self) -> Option<Stall> {
        let (reason, recovery) = match self {
            Self::RoleNotFound { role } => (
                StallReason::RoleNotFound { role: role.clone() },
                Recovery::Never,
            ),
            Self::ModelNotFound { role, model } => (
                StallReason::ModelNotFound {
                    role: role.clone(),
                    model: model.clone(),
                },
                Recovery::Never,
            ),
            Self::ToolNotFound { role, alias, tool } => (
                StallReason::ToolNotFound {
                    role: role.clone(),
                    alias: alias.clone(),
                    tool: tool.clone(),
                },
                Recovery::Never,
            ),
            Self::ToolkitNotFound {
                role,
                alias,
                toolkit,
            } => (
                StallReason::ToolkitNotFound {
                    role: role.clone(),
                    alias: alias.clone(),
                    toolkit: toolkit.clone(),
                },
                Recovery::Never,
            ),
            Self::ApplyModelParameters { role, source: _ } => (
                StallReason::InvalidModelParameters { role: role.clone() },
                Recovery::Never,
            ),
            Self::ApplyToolParameters { role, source: _ } => (
                StallReason::InvalidToolParameters { role: role.clone() },
                Recovery::Never,
            ),
            Self::ApplyToolkitParameters { role, source: _ } => (
                StallReason::InvalidToolkitParameters { role: role.clone() },
                Recovery::Never,
            ),
            Self::ApplyExtensionParameters { role, source: _ } => (
                StallReason::InvalidExtensionParameters { role: role.clone() },
                Recovery::Never,
            ),
            Self::LoadModel { model, source }
            | Self::GenerateModelResponse { model, source }
            | Self::CompactModelInput { model, source } => (
                StallReason::ModelError {
                    model: model.clone(),
                },
                source.recovery(),
            ),
            Self::LoadTools { role, source } => (
                StallReason::ToolsError { role: role.clone() },
                source.recovery(),
            ),
            Self::ExecuteTool { tool, source, .. } | Self::InterruptTool { tool, source, .. } => {
                (tool_stall_reason(tool), source.recovery())
            }
            Self::ProduceUnknownToolOutput { tool, source, .. } => (
                StallReason::UnknownToolError { tool: tool.clone() },
                source.recovery(),
            ),
            Self::MissingSuspensionDeadline { tool, .. } => {
                (tool_stall_reason(tool), Recovery::Never)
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
            | Self::DetachToolCall { .. }
            | Self::SuspendToolCall { .. }
            | Self::AppendToolResult { .. }
            | Self::AppendModelResponse { .. }
            | Self::AppendModelRefusal { .. }
            | Self::AppendCompaction { .. }
            | Self::PublishModelResponseChunk { .. }
            | Self::PublishCompactionStarted { .. }
            | Self::LoadRole { .. }
            | Self::IncompleteModelResponse { .. }
            | Self::IncompleteToolOutput { .. } => return None,
        };

        let until = match recovery {
            Recovery::Never => None,
            Recovery::At(until) => Some(until),
            Recovery::Unknown => return None,
        };

        Some(Stall { reason, until })
    }
}

fn tool_stall_reason(tool: &ConfiguredTool) -> StallReason {
    match tool {
        ConfiguredTool::Tool(tool) => StallReason::ToolError {
            tool: tool.name.clone(),
        },
        ConfiguredTool::Toolkit(toolkit, _) => StallReason::ToolkitError {
            toolkit: toolkit.name.clone(),
        },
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
            Self::DetachToolCall { call_id, source: _ } => {
                write!(f, r#"could not detach tool call "{call_id}""#)
            }
            Self::SuspendToolCall { call_id, source: _ } => {
                write!(f, r#"could not suspend tool call "{call_id}""#)
            }
            Self::AppendToolResult { call_id, source: _ } => {
                write!(f, r#"could not append result for tool call "{call_id}""#)
            }
            Self::AppendModelResponse { model, source: _ } => {
                write!(f, r#"could not append response from model "{model}""#)
            }
            Self::AppendModelRefusal { model, source: _ } => {
                write!(f, r#"could not append refusal from model "{model}""#)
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
            Self::InterruptTool {
                tool: ConfiguredTool::Tool(tool),
                call_id,
                source: _,
            } => write!(
                f,
                r#"could not interrupt tool "{}" for tool call "{call_id}""#,
                tool.name,
            ),
            Self::InterruptTool {
                tool: ConfiguredTool::Toolkit(toolkit, tool),
                call_id,
                source: _,
            } => write!(
                f,
                r#"could not interrupt tool "{tool}" of toolkit "{}" for tool call "{call_id}""#,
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
            Self::MissingSuspensionDeadline {
                tool: ConfiguredTool::Tool(tool),
                call_id,
            } => write!(
                f,
                r#"tool "{}" attempted to suspend blocking tool call "{call_id}" without a deadline"#,
                tool.name,
            ),
            Self::MissingSuspensionDeadline {
                tool: ConfiguredTool::Toolkit(toolkit, tool),
                call_id,
            } => write!(
                f,
                r#"tool "{tool}" of toolkit "{}" attempted to suspend blocking tool call "{call_id}" without a deadline"#,
                toolkit.name,
            ),
            Self::IncompleteToolOutput {
                tool: ConfiguredTool::Tool(tool),
                call_id,
            } => write!(
                f,
                r#"tool "{}" finished streaming without an output for tool call "{call_id}""#,
                tool.name,
            ),
            Self::IncompleteToolOutput {
                tool: ConfiguredTool::Toolkit(toolkit, tool),
                call_id,
            } => write!(
                f,
                r#"tool "{tool}" of toolkit "{}" finished streaming without an output for tool call "{call_id}""#,
                toolkit.name,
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
            | Self::DetachToolCall { source, .. }
            | Self::SuspendToolCall { source, .. }
            | Self::AppendToolResult { source, .. }
            | Self::AppendModelResponse { source, .. }
            | Self::AppendModelRefusal { source, .. }
            | Self::AppendCompaction { source, .. }
            | Self::PublishModelResponseChunk { source, .. }
            | Self::PublishCompactionStarted { source, .. } => Some(source),
            Self::LoadRole { source, .. } => Some(source),
            Self::LoadModel { source, .. }
            | Self::GenerateModelResponse { source, .. }
            | Self::CompactModelInput { source, .. } => Some(source),
            Self::LoadTools { source, .. }
            | Self::ExecuteTool { source, .. }
            | Self::InterruptTool { source, .. }
            | Self::ProduceUnknownToolOutput { source, .. } => Some(source),
            Self::ApplyModelParameters { source, .. }
            | Self::ApplyToolParameters { source, .. }
            | Self::ApplyToolkitParameters { source, .. }
            | Self::ApplyExtensionParameters { source, .. } => Some(source),
            Self::RoleNotFound { .. }
            | Self::ModelNotFound { .. }
            | Self::ToolNotFound { .. }
            | Self::ToolkitNotFound { .. }
            | Self::IncompleteModelResponse { .. }
            | Self::MissingSuspensionDeadline { .. }
            | Self::IncompleteToolOutput { .. } => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Configured, JsonObject};
    use core::convert::Infallible;

    #[derive(Debug)]
    struct ModelError(Recovery);

    impl fmt::Display for ModelError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("model error")
        }
    }

    impl core::error::Error for ModelError {}

    impl Error<ModelsErrorKind> for ModelError {
        fn kind(&self) -> ModelsErrorKind {
            ModelsErrorKind::Other
        }

        fn recovery(&self) -> Recovery {
            self.0
        }
    }

    type TestError = OperationError<Infallible, Infallible, ModelError, Infallible>;

    #[test]
    fn a_missing_suspension_deadline_stalls_on_the_configured_toolkit() {
        let error = TestError::MissingSuspensionDeadline {
            tool: ConfiguredTool::Toolkit(
                Configured {
                    name: "kit".into(),
                    config: JsonObject::new(),
                },
                "tool".into(),
            ),
            call_id: "call".into(),
        };

        let stall = error.stall().unwrap();
        assert_eq!(
            stall.reason,
            StallReason::ToolkitError {
                toolkit: "kit".into()
            }
        );
        assert_eq!(stall.until, None);
    }

    #[test]
    fn errors_stall_unless_their_recovery_is_unknown() {
        let generate = |recovery| TestError::GenerateModelResponse {
            model: "model".into(),
            source: ModelError(recovery),
        };
        let stall = |until| Stall {
            reason: StallReason::ModelError {
                model: "model".into(),
            },
            until,
        };

        assert_eq!(generate(Recovery::Never).stall(), Some(stall(None)));
        assert_eq!(
            generate(Recovery::At(5.into())).stall(),
            Some(stall(Some(5.into())))
        );
        assert_eq!(generate(Recovery::Unknown).stall(), None);
        assert_eq!(
            TestError::RoleNotFound {
                role: "role".into()
            }
            .stall(),
            Some(Stall {
                reason: StallReason::RoleNotFound {
                    role: "role".into()
                },
                until: None,
            })
        );
    }
}
