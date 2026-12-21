use alloc::vec::Vec;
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

    /// Queues a message to the caller or one of its children.
    ///
    /// A child's execution lasts until the driving call ends, not until a response or parent turn
    /// ends. A message to the caller comes from the driving call and does not clear a stall.
    /// If still pending when the call resolves, it is consumed immediately before the result.
    /// Attachments must name existing images.
    /// Another call's agent returns [`AccessDenied`](AgentsErrorKind::AccessDenied).
    /// Scratch exception: an async owner can opt in to messages from other calls of the
    /// same parent. Sending never changes ownership.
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
