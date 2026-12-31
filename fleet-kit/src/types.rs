use alloc::{collections::BTreeMap, string::String, vec::Vec};
use core::{fmt, num::NonZeroUsize};
use fleet_core::{
    Agent, ContentBlock, Event, EventCursor, Message, MessageId, ModelProviderToolName,
    StallReason, Timestamp, ToolCallId, ToolKey, TurnEnd,
};

// === Queries ===

/// A revision of an agent's stored state.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Revision(u128);

/// A value read at a consistent revision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryResponse<T> {
    /// The revision at which the value was read.
    pub revision: Revision,
    /// The requested value.
    pub value: T,
}

/// Whether a resource changed since a requested revision.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub enum QueryUpdate<T> {
    /// The resource has not changed.
    #[default]
    Unchanged,
    /// The current value of the resource.
    Changed(T),
}

/// Current resource versions with the same last-change revision.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct AgentUpdates {
    /// The last-change revision of every resource in this group.
    pub revision: Revision,
    /// The agent's metadata.
    pub agent: QueryUpdate<AgentMetadata>,
    /// The changed messages.
    pub messages: Vec<MessageRecord>,
    /// The changed stashed messages.
    pub stash: Vec<StashRecord>,
    /// The agent's activity.
    pub activity: QueryUpdate<AgentActivity>,
    /// The changed tool calls.
    pub tool_calls: Vec<ToolCallRecord>,
    /// The changed events, ordered by cursor.
    pub events: Vec<EventRecord>,
}

// === Agents ===

/// An agent's metadata and its last-change revision.
///
/// The version uses the agent's revision sequence, but does not advance for
/// messages or runtime activity. It is distinct from a query's read revision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentMetadata {
    /// The agent's metadata, including application extensions.
    pub agent: Agent,
    /// The revision at which this metadata last changed.
    pub version: Revision,
}

/// An agent's activity.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct AgentActivity {
    /// Whether a turn is in progress.
    pub turn: TurnStatus,
    /// Whether an agent-wide interrupt is pending.
    pub interrupt_pending: bool,
    /// Whether the pending interrupt includes async tool calls.
    ///
    /// Synchronous tool calls are always included. This is false when no interrupt is pending.
    pub interrupt_includes_async_tool_calls: bool,
    /// Why the agent is stalled, if it is.
    pub stalled: Option<StallReason>,
    /// When the agent's stall is cleared, if it has a deadline.
    pub stalled_until: Option<Timestamp>,
    /// How many of the agent's descendants are stalled.
    pub stalled_descendants: u64,
}

/// A turn's current status.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TurnStatus {
    /// The agent is responding.
    Active,
    /// The agent has no active turn.
    #[default]
    Idle,
}

// === Messages ===

/// A message's current state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MessageRecord {
    /// A message waiting to be consumed.
    Pending {
        /// The position in the queue, which changes when the queue is reordered.
        position: u128,
        /// The message.
        message: Message,
    },
    /// A message that was consumed.
    Consumed(MessageId),
    /// A message that was deleted.
    Deleted(MessageId),
}

/// A client message saved outside the queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StashRecord {
    /// A message available to send.
    Stashed {
        /// The message ID.
        id: MessageId,
        /// The original position. Larger positions are newer.
        position: u128,
        /// The saved content.
        content: Vec<ContentBlock>,
    },
    /// A message removed from the stash.
    Deleted(MessageId),
}

// === Tool calls ===

/// A tool call's current state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolCallRecord {
    /// A tool call without a committed result.
    Pending {
        /// The tool call ID.
        id: ToolCallId,
        /// The tool called.
        tool: ToolKey,
        /// Whether the agent can continue before the call completes.
        is_async: bool,
        /// Whether an interrupt is pending for this tool call alone.
        ///
        /// Interrupts of the agent are reported by its [`AgentActivity`].
        interrupt_pending: bool,
        /// How many agents the call has created.
        subagents: u64,
    },
    /// A tool call with a committed result.
    Resolved {
        /// The tool call ID.
        id: ToolCallId,
        /// How many agents the call has created.
        subagents: u64,
    },
}

// === Previews ===

/// Transient model activity or accumulated response output.
///
/// A later committed event makes this preview obsolete.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Preview {
    /// An accumulated response preview.
    Response {
        /// The event the response is answering.
        input_cursor: EventCursor,
        /// The output blocks, keyed by index.
        output: BTreeMap<u32, PreviewContent>,
    },
    /// A compaction attempt has started and may be waiting to retry.
    Compaction {
        /// The last event included in the compaction attempt.
        input_cursor: EventCursor,
    },
}

/// The partial content of a preview block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreviewContent {
    /// Response text.
    Text(String),
    /// Reasoning text.
    Reasoning(String),
    /// A tool call with partial JSON input.
    ToolCall {
        /// The tool call ID.
        id: ToolCallId,
        /// The tool called.
        tool: ToolKey,
        /// The input received so far.
        input: String,
    },
    /// A tool call handled by the model provider.
    ProviderToolCall {
        /// The call ID assigned by the provider.
        call_id: ToolCallId,
        /// The provider's name for the tool.
        name: ModelProviderToolName,
        /// The content received so far.
        content: String,
    },
}

// === Turns ===

/// An event marking the end of a turn.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TurnEndEvent {
    /// The cursor of the event that ended the turn.
    pub cursor: EventCursor,
    /// The payload of this event.
    pub payload: TurnEnd,
}

// === Events ===

/// An event's current state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventRecord {
    /// An event in the log.
    Settled(Event),
    /// An event that was deleted.
    Deleted(EventCursor),
}

/// A page of events.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct EventsPage {
    /// The events in the requested direction.
    pub events: Vec<EventRecord>,
    /// How many agents each tool call requested by a model response in the page has created.
    ///
    /// Calls that have created none are left out.
    pub subagents: BTreeMap<ToolCallId, u64>,
}

/// A query for an event history page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EventQuery {
    /// The exclusive starting cursor.
    pub from: Option<EventCursor>,
    /// The exclusive stopping cursor.
    pub until: Option<EventCursor>,
    /// The direction to read events.
    pub direction: EventDirection,
    /// The maximum number of records to return.
    pub limit: NonZeroUsize,
    /// Only return resources changed after this revision.
    pub since: Option<Revision>,
}

/// The direction to read events.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EventDirection {
    /// Reads from oldest to newest.
    #[default]
    Forward,
    /// Reads from newest to oldest.
    Backward,
}

// === Impls ===

impl From<u128> for Revision {
    fn from(value: u128) -> Self {
        Self(value)
    }
}

impl From<Revision> for u128 {
    fn from(value: Revision) -> Self {
        value.0
    }
}

impl fmt::Display for Revision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl Default for EventQuery {
    fn default() -> Self {
        Self {
            from: None,
            until: None,
            direction: EventDirection::Forward,
            limit: NonZeroUsize::new(100).expect("limit is positive"),
            since: None,
        }
    }
}
