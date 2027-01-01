use crate::{
    Store, StoreError, agents, data,
    records::{self, Records},
    role_records,
};
use core::num::NonZeroUsize;
use fleet_core::{AgentId, Event, EventCursor};
use fleet_kit::{
    AgentInspection, AgentKind, AgentSnapshot, AgentsFilter, AgentsPage, AgentsQuery,
    CollectionRevision, EventDirection, EventQuery, InboxFilter, InboxState, InspectionScope,
    PendingToolCall, TurnEndEvent,
};
use redb::{ReadOnlyTable, ReadableDatabase as _};

type Index = Records<ReadOnlyTable<&'static [u8], &'static [u8]>>;

/// Read-only inspection for one agent.
#[derive(Clone)]
pub struct Inspection {
    store: Store,
    access: Access,
}

#[derive(Clone, Copy)]
struct Access {
    caller: AgentId,
    scope: InspectionScope,
}

impl Store {
    /// Grants inspection without access to agent execution or mutation.
    #[must_use]
    pub fn inspection(&self, caller: AgentId, scope: InspectionScope) -> Inspection {
        Inspection {
            store: self.clone(),
            access: Access { caller, scope },
        }
    }
}

impl Access {
    fn authorize(&self, records: &Index, agent: AgentId) -> Result<(), StoreError> {
        if self.scope == InspectionScope::All
            || agent == self.caller
            || (self.scope == InspectionScope::Subtree
                && crate::agent_access::ancestor(records, self.caller.into(), agent.into())?)
        {
            Ok(())
        } else {
            Err(StoreError::AgentDenied)
        }
    }

    fn roots(
        &self,
        records: &Index,
        query: &AgentsQuery,
        filter: InboxFilter,
    ) -> Result<AgentsPage, StoreError> {
        let revision = CollectionRevision(agents::validate_revision(records, query.since)?);
        let summary = agents::summary(records, self.caller.into())?;
        let (lower, upper) = match query.direction {
            EventDirection::Forward => (query.from, query.until),
            EventDirection::Backward => (query.until, query.from),
        };
        let visible = match summary.kind {
            AgentKind::Root { inbox, .. } => match filter {
                InboxFilter::All => true,
                InboxFilter::Unsettled => inbox != InboxState::Settled,
                InboxFilter::State(state) => state == inbox,
            },
            AgentKind::Child { .. } => false,
        } && lower.is_none_or(|pos| summary.position > pos)
            && upper.is_none_or(|pos| summary.position < pos)
            && query.since.is_none_or(|since| summary.version > since);
        Ok(AgentsPage {
            revision,
            agents: visible.then_some(summary).into_iter().collect(),
            next: None,
        })
    }
}

impl AgentInspection for Inspection {
    type Error = StoreError;

    async fn agents(&self, query: AgentsQuery) -> Result<AgentsPage, StoreError> {
        let access = self.access;
        self.store
            .worker()
            .call(move |worker| {
                let transaction = worker.database.begin_read()?;
                let records = Records(transaction.open_table(records::RECORDS)?);
                match query.filter {
                    AgentsFilter::Roots(filter) if access.scope != InspectionScope::All => {
                        return access.roots(&records, &query, filter);
                    }
                    AgentsFilter::Roots(_) => {}
                    AgentsFilter::Children(parent, ..)
                    | AgentsFilter::StalledChildren(parent, _) => {
                        if access.scope == InspectionScope::Caller {
                            return Err(StoreError::AgentDenied);
                        }
                        access.authorize(&records, parent)?;
                        records.agent(parent.into())?;
                    }
                }
                agents::scan(&records, query)
            })
            .await
    }

    async fn inspect(&self, agent: AgentId) -> Result<AgentSnapshot, StoreError> {
        let access = self.access;
        self.store
            .worker()
            .call(move |worker| {
                let transaction = worker.database.begin_read()?;
                let records = Records(transaction.open_table(records::RECORDS)?);
                access.authorize(&records, agent)?;
                let id = agent.into();
                let record = records.agent(id)?;
                let model = role_records::get(
                    &transaction.open_table(role_records::ROLES)?,
                    &record.agent.role.name,
                )?
                .map(|role| role.role.model.name.into());
                let mut calls = Vec::new();
                for call in records
                    .prefix::<String>(&records::key(records::PENDING_TOOL, id, &[]))?
                    .take(100)
                {
                    let pending = records
                        .get::<records::ToolCallRecord>(&records::key(
                            records::TOOL_CALL,
                            id,
                            call?.as_bytes(),
                        ))?
                        .ok_or(StoreError::UnsupportedFormat)?;
                    calls.push((
                        PendingToolCall {
                            is_async: pending.is_async(),
                            id: pending.call.id.into(),
                            tool: data::tool_key(pending.call.toolkit, pending.call.tool),
                        },
                        pending.task_handles.into_iter().collect(),
                    ));
                }
                let last_turn = records
                    .prefix::<(u128, data::TurnEnd)>(&records::key(records::TURN_END, id, &[]))?
                    .next_back()
                    .transpose()?
                    .map(|(cursor, payload)| TurnEndEvent {
                        cursor: cursor.into(),
                        payload: payload.into(),
                    });
                Ok(AgentSnapshot {
                    summary: agents::summary(&records, id)?,
                    model,
                    turn_active: record.turn_active,
                    pending_messages: record.pending_messages,
                    pending_calls: record.pending_tool_calls,
                    calls,
                    latest: record.latest_event.map(Into::into),
                    last_turn,
                })
            })
            .await
    }

    async fn event(
        &self,
        agent: AgentId,
        from: Option<EventCursor>,
        direction: EventDirection,
    ) -> Result<Option<Event>, StoreError> {
        let access = self.access;
        self.store
            .worker()
            .call(move |worker| {
                let transaction = worker.database.begin_read()?;
                let records = Records(transaction.open_table(records::RECORDS)?);
                access.authorize(&records, agent)?;
                records.agent(agent.into())?;
                let query = EventQuery {
                    from,
                    direction,
                    limit: NonZeroUsize::MIN,
                    until: None,
                    since: None,
                };
                Ok(crate::queries::read_events(&records, agent.into(), &query)?
                    .pop()
                    .map(Into::into))
            })
            .await
    }
}
