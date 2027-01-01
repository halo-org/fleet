use crate::{
    AgentSummary, AgentsErrorKind, AgentsPage, AgentsQuery, EventDirection, PendingToolCall,
    TurnEndEvent,
};
use alloc::{string::String, vec::Vec};
use fleet_core::{AgentId, Event, EventCursor, ModelName};
use serde::{Deserialize, Serialize};

/// The agents a reader may inspect. No scope grants mutations.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InspectionScope {
    /// The caller alone.
    #[serde(rename = "self")]
    Caller,
    /// The caller and its descendants, including ended children.
    Subtree,
    /// Every agent.
    All,
}

/// A snapshot of an agent without its conversation or configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentSnapshot {
    /// Current collection entry.
    pub summary: AgentSummary,
    /// Model named by the current role, if available.
    pub model: Option<ModelName>,
    /// Whether a turn is active.
    pub turn_active: bool,
    /// Number of messages awaiting consumption.
    pub pending_messages: u64,
    /// Total unresolved calls, including any omitted from `calls`.
    pub pending_calls: u64,
    /// Up to 100 unresolved calls and their bound task handles.
    pub calls: Vec<(PendingToolCall, Vec<String>)>,
    /// Last committed event, if any.
    pub latest: Option<EventCursor>,
    /// Most recent completed, interrupted, tool-requested or refused turn.
    pub last_turn: Option<TurnEndEvent>,
}

/// Read-only inspection bound to a caller and an approved scope.
pub trait AgentInspection {
    /// Provider error.
    type Error: fleet_core::Error<AgentsErrorKind> + Send + 'static;

    /// Scans visible summaries. Only unrestricted readers can scan other roots.
    fn agents(
        &self,
        query: AgentsQuery,
    ) -> impl Future<Output = Result<AgentsPage, Self::Error>> + Send;

    /// Reads the current state of one agent.
    fn inspect(
        &self,
        agent: AgentId,
    ) -> impl Future<Output = Result<AgentSnapshot, Self::Error>> + Send;

    /// Reads one committed event in the given direction, excluding `from`.
    fn event(
        &self,
        agent: AgentId,
        from: Option<EventCursor>,
        direction: EventDirection,
    ) -> impl Future<Output = Result<Option<Event>, Self::Error>> + Send;
}
