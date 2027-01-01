use alloc::{string::String, vec::Vec};
use core::fmt;
use fleet_core::{
    Agent, AgentId, Configured, ContentBlock, Event, JsonObject, MessageId, RoleName,
};

use crate::{EventQuery, TurnEndEvent};

/// Agent access granted to a caller, optionally within a tool call.
///
/// Metadata reads may include ancestors. History reads require permission to inspect the agent's
/// conversation. Mutations require a tool call. An agent runs only within the call that created it;
/// its conversation remains readable after that call ends. A durable result or accepted
/// interruption closes the scope, stopping owned execution, input pending for its agents and
/// nested calls.
/// Dropping an execution attempt does not close it. Retries recover the same operations after restarts.
///
/// Keys identify operations within the calling agent and tool call, independently of the provider.
/// A successful retry never repeats an operation. Reusing a key with different arguments conflicts.
pub trait Agents {
    /// Provider error.
    type Error: fleet_core::Error<AgentsErrorKind> + Send + 'static;

    /// Reads an agent's metadata.
    fn get(&self, agent: AgentId) -> impl Future<Output = Result<Agent, Self::Error>> + Send;

    /// Reads committed events without consuming them.
    fn events(
        &self,
        agent: AgentId,
        query: EventQuery,
    ) -> impl Future<Output = Result<Vec<Event>, Self::Error>> + Send;

    /// Waits for the first turn end after the message was consumed.
    ///
    /// Repeated waits return the same event. Async work does not delay completion. A message
    /// withdrawn before consumption returns [`MessageNotFound`](AgentsErrorKind::MessageNotFound).
    fn wait_for_turn_end(
        &self,
        agent: AgentId,
        message: MessageId,
    ) -> impl Future<Output = Result<TurnEndEvent, Self::Error>> + Send;

    /// Creates an idle agent owned by the calling tool call.
    ///
    /// The host records its parent. A role supplies its workspace; creation does not copy one.
    fn create(
        &self,
        key: &str,
        role: &Configured<RoleName>,
        extensions: &JsonObject,
    ) -> impl Future<Output = Result<AgentId, Self::Error>> + Send;

    /// Queues a message to the caller or an agent created by this call.
    ///
    /// A child's execution lasts until the driving call ends, not until a response or parent turn
    /// ends. A message to the caller comes from the driving call and does not clear a stall.
    /// If still pending when the call resolves, it is consumed immediately before the result.
    /// Attachments must name existing images.
    /// Another call's agent returns [`AccessDenied`](AgentsErrorKind::AccessDenied).
    fn send(
        &self,
        key: &str,
        agent: AgentId,
        content: &[ContentBlock],
    ) -> impl Future<Output = Result<MessageId, Self::Error>> + Send;

    /// Replaces the content of a pending message this call sent to the caller.
    ///
    /// Images are checked as when sending. A message that is no longer pending returns
    /// [`NotPending`](AgentsErrorKind::NotPending), which is final for a message that was sent.
    /// Another sender's pending message returns [`AccessDenied`](AgentsErrorKind::AccessDenied).
    fn edit(
        &self,
        key: &str,
        message: MessageId,
        content: &[ContentBlock],
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// Withdraws a pending message this call sent to the caller so that it is never consumed.
    ///
    /// Errors are as for [`edit`](Self::edit).
    fn withdraw(
        &self,
        key: &str,
        message: MessageId,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// Waits for a message this driving call sent to the caller to leave the queue.
    ///
    /// Returns true when committed as input, without waiting for a response, or false if
    /// withdrawn. Unknown IDs and other senders' messages return
    /// [`AccessDenied`](AgentsErrorKind::AccessDenied). Closing the scope ends the wait with
    /// [`ScopeClosed`](AgentsErrorKind::ScopeClosed). A pending wait that blocks consumption
    /// can fail with [`Conflict`](AgentsErrorKind::Conflict).
    fn consumed(
        &self,
        message: MessageId,
    ) -> impl Future<Output = Result<bool, Self::Error>> + Send;
}

/// Additional access to named children of the calling agent.
///
/// Operations are keyed within the driving call and nested invocation path. A retry with the
/// same arguments recovers the original receipt, even after closure or reuse of the name.
pub trait AgentTasks {
    /// Provider error.
    type Error: fleet_core::Error<AgentsErrorKind> + Send + 'static;

    /// Publishes a new child and queues its optional initial prompt in one operation.
    ///
    /// A direct call binds the task handle. A nested call publishes only within the outermost
    /// driving call and binds no handle. Both end with the driving call. Local children
    /// may be stopped earlier.
    fn spawn(
        &self,
        key: &str,
        task: &str,
        role: &Configured<RoleName>,
        extensions: &JsonObject,
        prompt: Option<&str>,
    ) -> impl Future<Output = Result<(AgentScope, AgentId), Self::Error>> + Send;

    /// Stops a child published locally by this driving call and waits for its subtree to end.
    /// Repeating a stop by ID never affects later children sharing the name.
    fn stop(&self, agent: AgentId) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// Queues a message to a published child in the driving call's context.
    ///
    /// Nested calls pin their local lookup before enqueue, even if they have to wait for
    /// a direct task declaration. Waits for declared names to bind or resolve.
    /// `roles` restricts delivery to matching child roles. Returns the child and message to
    /// use with [`Agents::wait_for_turn_end`]. Does not change ownership.
    fn message(
        &self,
        key: &str,
        task: &str,
        roles: Option<&[String]>,
        content: &[ContentBlock],
    ) -> impl Future<Output = Result<(AgentId, MessageId), Self::Error>> + Send;
}

/// Where a child was published.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentScope {
    /// A task of the parent agent.
    Task,
    /// A name local to the driving call.
    Local,
}

/// Whether a role matches an optional list of names or prefixes ending in `*`.
#[must_use]
pub fn role_allowed(roles: Option<&[String]>, name: &str) -> bool {
    roles.is_none_or(|patterns| {
        patterns.iter().any(|pattern| {
            pattern
                .strip_suffix('*')
                .map_or_else(|| pattern == name, |prefix| name.starts_with(prefix))
        })
    })
}

/// The kind of error returned by agent access.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentsErrorKind {
    /// The agent does not exist.
    AgentNotFound,
    /// The message does not exist or was withdrawn.
    MessageNotFound,
    /// The message was consumed or withdrawn or does not exist.
    NotPending,
    /// The caller cannot access the agent or message.
    AccessDenied,
    /// The driving call is absent or closing.
    ScopeClosed,
    /// State or operation arguments conflict.
    Conflict,
    /// An error not covered by another kind.
    Other,
}

impl fmt::Display for AgentsErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::AgentNotFound => "agent not found",
            Self::MessageNotFound => "message not found",
            Self::NotPending => "message not pending",
            Self::AccessDenied => "agent access denied",
            Self::ScopeClosed => "agent scope closed",
            Self::Conflict => "agent operation conflict",
            Self::Other => "other error",
        })
    }
}
