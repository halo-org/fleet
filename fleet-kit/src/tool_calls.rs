use crate::Revision;
use alloc::{collections::BTreeMap, string::String, vec::Vec};
use core::fmt;
use fleet_core::{ToolCallId, ToolKey};

/// Access to the calling agent's own tool calls within a driving tool call.
///
/// Access closes once the driving call is absent, resolved or being interrupted. The driving call
/// is not listed and cannot be interrupted through this access.
///
/// Task handles let a model name its tool calls. A driving call binds its own handles before it
/// reads the state or detaches. No two unresolved calls of an agent hold the same handle, and a
/// handle can be bound again once its call has a result.
///
/// Handles are resolved within the driving call's context: the tool calls the model could see when
/// it made the driving call. A call never sees later calls that reuse its handle, while calls in
/// the same response see each other. A call is settled once it has bound a handle, detached or read
/// the state, or is being interrupted. Each of these changes the revision, except a detach of a
/// call declared async, which does not count. A handle that no call in the context holds is left
/// out of the state until every unresolved call in the context is settled, and is unknown after
/// that. A completed handle is left out until every unresolved call in the driving call's response
/// is settled. A pending handle is never left out. A handle that a call binds after its first can
/// be reported as unknown, or as completed with an earlier call, before it is bound. Tools decide
/// how to report unknown handles.
///
/// While access is open, message counts never decrease. A pending handle completes with the same
/// call, and a completed handle stays completed unless a call in the context binds it later. Waits
/// on these conditions do not depend on timing.
pub trait ToolCalls {
    /// Provider error.
    type Error: fleet_core::Error<ToolCallsErrorKind> + Send + 'static;

    /// Binds a task handle to the driving call.
    ///
    /// Binding a handle the driving call already holds succeeds, and a call can hold more than one
    /// handle. Fails with [`ToolCallsErrorKind::HandleInUse`] while another unresolved call of the
    /// agent holds the handle.
    fn bind(&self, task_handle: &str) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// Returns the state of the caller's tool calls once it is newer than `after`.
    ///
    /// Without `after`, returns the current state. The state reports the status of the requested
    /// task handles in the driving call's context.
    fn state(
        &self,
        after: Option<Revision>,
        task_handles: &[String],
    ) -> impl Future<Output = Result<ToolCallsState, Self::Error>> + Send;

    /// Interrupts unresolved tool calls of the caller.
    ///
    /// Resolved calls are ignored. Keys identify operations within the caller and driving call. A
    /// retry never repeats an operation and succeeds even after access closes. Reusing a key with
    /// different calls conflicts.
    fn interrupt(
        &self,
        key: &str,
        calls: &[ToolCallId],
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;
}

/// The state of an agent's tool calls, seen from a driving call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCallsState {
    /// The revision at which this state was read.
    pub revision: Revision,
    /// The agent's other unresolved tool calls, ordered by ID.
    pub pending_tool_calls: Vec<PendingToolCall>,
    /// The status of each requested task handle that is not left out.
    pub task_handles: BTreeMap<String, TaskStatus>,
    /// Messages the agent had not seen when the driving call was made, including those sent since.
    ///
    /// Consuming a message does not change these counts.
    pub messages: MessageCounts,
}

/// An unresolved tool call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingToolCall {
    /// The tool call ID.
    pub id: ToolCallId,
    /// The tool called.
    pub tool: ToolKey,
    /// Whether the agent can continue before the call completes.
    pub is_async: bool,
}

/// The status of a task handle in the driving call's context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskStatus {
    /// No tool call has the handle.
    Unknown,
    /// The tool call with the handle has no result yet.
    Pending(ToolCallId),
    /// Every tool call with the handle has a committed result. This call's came last.
    Completed(ToolCallId),
}

/// Message counts by mode.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct MessageCounts {
    /// Steering messages.
    pub steering: u64,
    /// Queued messages.
    pub queued: u64,
}

/// The kind of error returned by tool call access.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolCallsErrorKind {
    /// The driving call is absent, resolved or being interrupted.
    ScopeClosed,
    /// State or operation arguments conflict.
    Conflict,
    /// Another unresolved call holds the task handle.
    HandleInUse,
    /// An error not covered by another kind.
    Other,
}

impl fmt::Display for ToolCallsErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::ScopeClosed => "tool call scope closed",
            Self::Conflict => "tool call operation conflict",
            Self::HandleInUse => "task handle in use",
            Self::Other => "other error",
        })
    }
}
