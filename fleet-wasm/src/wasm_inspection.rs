mod event;

use crate::{
    WasmCapability, WasmState,
    bindings::{
        inspection::{self, Detail, Entry, Failure, Scan},
        types,
    },
};
use core::{fmt, num::NonZeroUsize};
use fleet_core::{AgentId, EventCursor, StallReason};
use fleet_kit::{
    AgentInspection, AgentKind, AgentPosition, AgentSection, AgentSnapshot, AgentSummary,
    AgentsErrorKind, AgentsFilter, AgentsPage, AgentsQuery, AgentsScope, AgentsUpdates,
    ChildFilter, ChildState, CollectionRevision, EventDirection, InboxFilter, InboxState,
};
use futures_util::future::BoxFuture;
use serde_json::{Value, json};
use std::sync::Arc;
use wasmtime::component::{Accessor, HasSelf};

const LIMIT: usize = 120 * 1024;

/// Read-only inspection available to WebAssembly tool calls.
#[derive(Clone)]
pub struct WasmInspection(Arc<dyn Fn(AgentId) -> Reader + Send + Sync>);

impl WasmInspection {
    /// Binds the approved reader to the calling agent, not the subject of the query.
    pub fn new<I: AgentInspection + Send + Sync + 'static>(
        factory: impl Fn(AgentId) -> I + Send + Sync + 'static,
    ) -> Self {
        Self(Arc::new(move |id| Arc::new(factory(id))))
    }

    pub(crate) fn reader(&self, caller: AgentId) -> Reader {
        (self.0)(caller)
    }
}

impl fmt::Debug for WasmInspection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WasmInspection").finish_non_exhaustive()
    }
}

pub type Reader = Arc<dyn Read>;

pub trait Read: Send + Sync {
    fn scan(&self, query: AgentsQuery) -> BoxFuture<'_, Result<AgentsPage, Failure>>;
    fn updates(
        &self,
        scope: AgentsScope,
        after: CollectionRevision,
    ) -> BoxFuture<'_, Result<AgentsUpdates, Failure>>;
    fn wait(
        &self,
        id: AgentId,
        after: Option<EventCursor>,
    ) -> BoxFuture<'_, Result<Option<fleet_core::Event>, Failure>>;
    fn snapshot(&self, id: AgentId) -> BoxFuture<'_, Result<AgentSnapshot, Failure>>;
    fn read(
        &self,
        id: AgentId,
        from: Option<EventCursor>,
        direction: EventDirection,
    ) -> BoxFuture<'_, Result<Option<fleet_core::Event>, Failure>>;
}

impl<I: AgentInspection + Send + Sync> Read for I {
    fn scan(&self, query: AgentsQuery) -> BoxFuture<'_, Result<AgentsPage, Failure>> {
        Box::pin(async move { self.agents(query).await.map_err(|source| error(&source)) })
    }
    fn updates(
        &self,
        scope: AgentsScope,
        after: CollectionRevision,
    ) -> BoxFuture<'_, Result<AgentsUpdates, Failure>> {
        Box::pin(async move {
            self.changes(scope, after)
                .await
                .map_err(|source| error(&source))
        })
    }
    fn wait(
        &self,
        id: AgentId,
        after: Option<EventCursor>,
    ) -> BoxFuture<'_, Result<Option<fleet_core::Event>, Failure>> {
        Box::pin(async move {
            self.wait_event(id, after)
                .await
                .map_err(|source| error(&source))
        })
    }
    fn snapshot(&self, id: AgentId) -> BoxFuture<'_, Result<AgentSnapshot, Failure>> {
        Box::pin(async move { self.inspect(id).await.map_err(|source| error(&source)) })
    }
    fn read(
        &self,
        id: AgentId,
        from: Option<EventCursor>,
        direction: EventDirection,
    ) -> BoxFuture<'_, Result<Option<fleet_core::Event>, Failure>> {
        Box::pin(async move {
            self.event(id, from, direction)
                .await
                .map_err(|source| error(&source))
        })
    }
}

fn error(source: &impl fleet_core::Error<AgentsErrorKind>) -> Failure {
    match source.kind() {
        AgentsErrorKind::AccessDenied | AgentsErrorKind::AgentNotFound => Failure::Unavailable,
        AgentsErrorKind::Conflict => Failure::Invalid(source.to_string()),
        _ => {
            let mut message = source.to_string();
            let mut next = source.source();
            while let Some(source) = next {
                message.push_str(": ");
                message.push_str(&source.to_string());
                next = source.source();
            }
            Failure::Other(message)
        }
    }
}

fn reader(store: &Accessor<WasmState, HasSelf<WasmState>>) -> Result<Reader, Failure> {
    store.with(|mut access| {
        let state = access.get();
        state.inspection().ok_or_else(|| {
            Failure::Invalid(
                state.unavailable(WasmCapability::Inspection, "inspection is not available"),
            )
        })
    })
}

impl inspection::Host for WasmState {}

impl inspection::HostWithStore<WasmState> for HasSelf<WasmState> {
    async fn agents(store: &Accessor<WasmState, Self>, query: Scan) -> Result<String, Failure> {
        let reader = reader(store)?;
        let filter = match (
            query.parent,
            query.state.as_deref().map(section).transpose()?,
        ) {
            (None, None) => AgentsFilter::Roots(InboxFilter::All),
            (None, Some(AgentSection::Inbox(state))) => {
                AgentsFilter::Roots(InboxFilter::State(state))
            }
            (Some(parent), None) => AgentsFilter::Children(parent.into(), None, ChildFilter::All),
            (Some(parent), Some(AgentSection::Child(state))) => {
                AgentsFilter::Children(parent.into(), None, ChildFilter::State(state))
            }
            _ => {
                return Err(Failure::Invalid(
                    "State does not belong to this collection.".into(),
                ));
            }
        };
        let from = query
            .position
            .as_deref()
            .map(|value| position(value, query.parent.is_some()))
            .transpose()?;
        if !(1..=100).contains(&query.limit) {
            return Err(Failure::Invalid("Limit must be 1 to 100.".into()));
        }
        let page = reader
            .scan(AgentsQuery {
                filter,
                from,
                limit: NonZeroUsize::new(100).expect("positive"),
                ..AgentsQuery::default()
            })
            .await?;
        let mut agents = Vec::new();
        let mut size = 256_usize;
        let mut next = page.next;
        let mut last = None;
        for agent in page.agents {
            if query
                .role
                .as_ref()
                .is_none_or(|role| role == agent.role.as_ref())
            {
                let value = summary(&agent);
                size = size.saturating_add(value.to_string().len().saturating_add(1));
                if size > LIMIT || agents.len() == query.limit as usize {
                    next = Some(last.ok_or_else(too_large)?);
                    break;
                }
                agents.push(value);
            }
            last = Some(agent.position);
        }
        bounded(
            &json!({"agents":agents,"revision":page.revision.to_string(),"next":next.map(encode)}),
        )
    }

    async fn changes(
        store: &Accessor<WasmState, Self>,
        parent: Option<types::AgentId>,
        revision: String,
    ) -> Result<String, Failure> {
        let scope = parent.map_or(AgentsScope::Roots, |id| {
            AgentsScope::Children(id.into(), None)
        });
        let after = revision
            .parse()
            .map(CollectionRevision)
            .map_err(|_| Failure::Invalid("Invalid collection revision.".into()))?;
        let changes = reader(store)?.updates(scope, after).await?;
        bounded(&json!({
            "revision": changes.revision.to_string(),
            "agents": changes.agents.iter().map(summary).collect::<Vec<_>>(),
            "removed": changes.removed.iter().map(ToString::to_string).collect::<Vec<_>>(),
        }))
    }

    async fn inspect(
        store: &Accessor<WasmState, Self>,
        agent: types::AgentId,
    ) -> Result<String, Failure> {
        let snapshot = reader(store)?.snapshot(agent.into()).await?;
        let mut value = summary(&snapshot.summary);
        let calls = snapshot
            .calls
            .iter()
            .map(|(call, tasks)| {
                json!({
                    "id": call.id.as_ref(),
                    "tool": event::tool_name(&call.tool),
                    "async": call.is_async,
                    "tasks": tasks,
                })
            })
            .collect();
        let last_turn = snapshot.last_turn.map_or(Value::Null, |end| {
            let mut value = event::turn(&end.payload, Detail::Summary);
            insert(&mut value, "cursor", json!(end.cursor.to_string()));
            value
        });
        let fields = value.as_object_mut().expect("summary object");
        fields.insert("model".into(), json!(snapshot.model.map(String::from)));
        fields.insert("turn_active".into(), json!(snapshot.turn_active));
        fields.insert("pending_messages".into(), json!(snapshot.pending_messages));
        fields.insert("pending_calls".into(), json!(snapshot.pending_calls));
        fields.insert(
            "calls_truncated".into(),
            json!(snapshot.pending_calls > snapshot.calls.len() as u64),
        );
        fields.insert("calls".into(), Value::Array(calls));
        fields.insert(
            "latest".into(),
            json!(snapshot.latest.map(|cursor| cursor.to_string())),
        );
        fields.insert("last_turn".into(), last_turn);
        bounded(&value)
    }

    async fn latest(
        store: &Accessor<WasmState, Self>,
        agent: types::AgentId,
    ) -> Result<Option<String>, Failure> {
        Ok(reader(store)?
            .snapshot(agent.into())
            .await?
            .latest
            .map(|cursor| cursor.to_string()))
    }

    async fn wait_event(
        store: &Accessor<WasmState, Self>,
        agent: types::AgentId,
        after: Option<String>,
        level: Detail,
    ) -> Result<Option<Entry>, Failure> {
        let event = reader(store)?.wait(agent.into(), cursor(after)?).await?;
        event
            .as_ref()
            .map(|item| event::entry(item, level, 0))
            .transpose()
    }

    async fn event(
        store: &Accessor<WasmState, Self>,
        agent: types::AgentId,
        from: Option<String>,
        backward: bool,
        level: Detail,
        offset: u64,
    ) -> Result<Option<Entry>, Failure> {
        let direction = if backward {
            EventDirection::Backward
        } else {
            EventDirection::Forward
        };
        let from = cursor(from)?;
        let event = reader(store)?.read(agent.into(), from, direction).await?;
        event
            .as_ref()
            .map(|item| event::entry(item, level, offset))
            .transpose()
    }
}

fn cursor(from: Option<String>) -> Result<Option<EventCursor>, Failure> {
    from.map(|s| {
        s.parse::<u128>()
            .map(Into::into)
            .map_err(|_| Failure::Invalid("Invalid event cursor.".into()))
    })
    .transpose()
}

fn too_large() -> Failure {
    Failure::Invalid("Agent metadata exceeds the inspection limit.".into())
}

fn bounded(value: &Value) -> Result<String, Failure> {
    let json = value.to_string();
    if json.len() > LIMIT {
        return Err(too_large());
    }
    Ok(json)
}

fn position(value: &str, children: bool) -> Result<AgentPosition, Failure> {
    let invalid = || Failure::Invalid("Invalid scan position.".into());
    let (state, rest) = value.split_once(':').ok_or_else(invalid)?;
    let (order, id) = rest.split_once(':').ok_or_else(invalid)?;
    let section = section(state)?;
    if children != matches!(section, AgentSection::Child(_)) {
        return Err(invalid());
    }
    Ok(AgentPosition {
        section,
        order: order.parse().map_err(|_| invalid())?,
        id: id.parse::<u128>().map_err(|_| invalid())?.into(),
    })
}

fn encode(pos: AgentPosition) -> String {
    format!("{}:{}:{}", state(pos.section), pos.order, pos.id)
}

fn section(state: &str) -> Result<AgentSection, Failure> {
    Ok(match state {
        "pending" => AgentSection::Inbox(InboxState::Pending),
        "busy" => AgentSection::Inbox(InboxState::Busy),
        "snoozed" => AgentSection::Inbox(InboxState::Snoozed),
        "settled" => AgentSection::Inbox(InboxState::Settled),
        "idle" => AgentSection::Child(ChildState::Idle),
        "working" => AgentSection::Child(ChildState::Working),
        "ended" => AgentSection::Child(ChildState::Ended),
        _ => return Err(Failure::Invalid("Invalid agent state.".into())),
    })
}

const fn state(section: AgentSection) -> &'static str {
    match section {
        AgentSection::Inbox(InboxState::Pending) => "pending",
        AgentSection::Inbox(InboxState::Busy) => "busy",
        AgentSection::Inbox(InboxState::Snoozed) => "snoozed",
        AgentSection::Inbox(InboxState::Settled) => "settled",
        AgentSection::Child(ChildState::Idle) => "idle",
        AgentSection::Child(ChildState::Working) => "working",
        AgentSection::Child(ChildState::Ended) => "ended",
    }
}

fn insert(value: &mut Value, name: &str, field: Value) {
    value
        .as_object_mut()
        .expect("JSON object")
        .insert(name.into(), field);
}

fn summary(agent: &AgentSummary) -> Value {
    let mut value = json!({
        "id": agent.id.to_string(),
        "role": agent.role.as_ref(),
        "title": agent.title,
        "state": state(agent.position.section),
        "since": agent.since,
        "version": agent.version.to_string(),
        "interrupt_pending": agent.interrupt_pending,
        "stalled": agent.stalled.as_ref().map(stall),
        "stalled_until": agent.stalled_until.map(u64::from),
        "stalled_descendants": agent.stalled_descendants
    });
    match &agent.kind {
        AgentKind::Root { until, pinned, .. } => {
            insert(&mut value, "until", json!(until));
            insert(&mut value, "pinned", json!(pinned));
        }
        AgentKind::Child { parent, .. } => insert(&mut value, "parent", json!(parent)),
    }
    value
}

const fn stall(reason: &StallReason) -> &'static str {
    match reason {
        StallReason::RoleNotFound { .. } => "role_not_found",
        StallReason::ModelNotFound { .. } => "model_not_found",
        StallReason::ToolNotFound { .. } => "tool_not_found",
        StallReason::ToolkitNotFound { .. } => "toolkit_not_found",
        StallReason::InvalidModelParameters { .. } => "invalid_model_parameters",
        StallReason::InvalidToolParameters { .. } => "invalid_tool_parameters",
        StallReason::InvalidToolkitParameters { .. } => "invalid_toolkit_parameters",
        StallReason::InvalidExtensionParameters { .. } => "invalid_extension_parameters",
        StallReason::ModelError { .. } => "model_error",
        StallReason::ToolsError { .. } => "tools_error",
        StallReason::ToolError { .. } => "tool_error",
        StallReason::ToolkitError { .. } => "toolkit_error",
        StallReason::UnknownToolError { .. } => "unknown_tool_error",
    }
}
