use crate::{Extension, Revision};
use alloc::{collections::BTreeMap, string::String, vec::Vec};
use core::fmt;
use fleet_core::{ToolCallId, ToolKey};
use serde::{Deserialize, Serialize};

/// Access to the calling agent's own tool calls within a driving tool call.
///
/// Access closes once the driving call is absent, resolved or being interrupted. The driving call
/// is not listed among pending calls and cannot be interrupted through this access. Its handles
/// still resolve to it.
///
/// Task handles let a model name its tool calls. A driving call binds its own handles before it
/// reads the state or detaches. No two unresolved calls of an agent hold the same handle, and a
/// handle can be bound again once its call has a result.
///
/// A tool that takes a name chosen by the model declares the input property that holds it with
/// [`TaskHandleProperty`]. A call with a string there binds that name before any other handle,
/// whether or not it is async or detaches. A name a tool invents while it runs needs no
/// declaration, since the model only learns it after the bind.
///
/// Handles are resolved within the driving call's context: the tool calls the model could see when
/// it made the driving call. A call never sees later calls that reuse its handle, while calls in
/// the same response see each other. A pending handle is never left out of the state. Any other
/// requested handle is left out while another unresolved call in the context declares it and has
/// bound no handle. Binding and resolving change the revision. Declarations are read with the
/// state, so a change to the agent's tools can change what such a call declares without changing
/// the revision. A handle that a call binds without declaring it can be reported as unknown, or as
/// completed with an earlier call, before it is bound. Tools decide how to report unknown handles.
///
/// While access is open, message counts never decrease, except when a pending message is
/// withdrawn. A pending handle completes with the same call, and a completed handle stays
/// completed unless a call in the context binds it later. A change to the agent's tools can still
/// leave a completed handle out while an unbound call declares it. Waits on these conditions do
/// not depend on timing.
pub trait ToolCalls {
    /// Provider error.
    type Error: fleet_core::Error<ToolCallsErrorKind> + Send + 'static;

    /// Binds a task handle to the driving call.
    ///
    /// Binding a handle the driving call already holds succeeds, and a call can hold more than one
    /// handle. Fails with [`ToolCallsErrorKind::HandleInUse`] while another unresolved call of the
    /// agent holds the handle.
    fn bind(&self, task_handle: &str) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// Signals that the call will detach independently of its waits if it does not finish first.
    ///
    /// Signal before starting any waits, on each attempt. Nested calls cannot detach.
    fn detaching(&self) {}

    /// Requests no further inference if the driving call succeeds in the foreground.
    /// Repeating the request has the same effect.
    fn finish_turn(&self) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// Sets a driver-wide name once per invocation-local operation key.
    fn set_turn_end(
        &self,
        key: &str,
        name: &str,
        active: bool,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// Issues one token per invocation-local key. A replay never reactivates it.
    fn request_turn_end(
        &self,
        key: &str,
    ) -> impl Future<Output = Result<String, Self::Error>> + Send;

    /// Retires a token issued anywhere under this driver. Repeats succeed.
    fn withdraw_turn_end(
        &self,
        token: &str,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// Returns the state of the caller's tool calls once it is newer than `after`.
    ///
    /// Without `after`, returns the current state. The state reports the status of the requested
    /// task handles in the driving call's context.
    fn state(
        &self,
        after: Option<Revision>,
        task_handles: &[String],
    ) -> impl Future<Output = Result<ToolCallsState, Self::Error>> + Send;

    /// Waits for a revision newer than `after` while depending on the given pending calls.
    ///
    /// Pass the revision and call IDs from the same state. Recheck the condition on wake.
    /// Hosts tracking dependencies may refuse a cycle with [`ToolCallsErrorKind::Conflict`].
    fn wait(
        &self,
        after: Revision,
        _tasks: TaskWait,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send {
        let state = self.state(Some(after), &[]);
        async move { state.await.map(drop) }
    }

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
    /// Consuming a message does not change these counts. Withdrawing a pending message removes it
    /// from them.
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

/// Pending calls a task wait depends on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskWait {
    /// Every call must finish.
    All(Vec<ToolCallId>),
    /// Any one call can finish the wait.
    Any(Vec<ToolCallId>),
}

/// Message counts by mode.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct MessageCounts {
    /// Steering messages.
    pub steering: u64,
    /// Queued messages.
    pub queued: u64,
}

/// The input property that holds the task handle a tool call binds.
///
/// Tools declare this in their extensions. A call with a string in the property declares that it
/// binds that name. Calls without one declare nothing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TaskHandleProperty(pub String);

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

impl Extension for TaskHandleProperty {
    const KEY: &'static str = "fleet.task_handle";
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
