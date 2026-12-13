use crate::{
    Listeners, StoreError, Topic, WorkerHandle, data,
    records::{self, AgentRecord, EventRecord, MessageRecord, Records, Request, ToolCallRecord},
};
use fleet_core::{
    Agent, AgentId, AgentState, ClientStore, Compaction, Event, EventCursor, Message,
    ModelResponse, ModelResponseChunk, RuntimeStore, StallReason, StallToken, Timestamp,
    ToolCallId, ToolOutput, ToolResult, Wake,
};
use futures_util::{Stream, stream};
use redb::ReadableDatabase as _;
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    path::Path,
    sync::Arc,
};

/// A transactional store for agents.
///
/// Clones share a database and worker thread. The database is owned by this process.
/// Dropping an operation's future does not cancel work already sent to the worker.
#[derive(Clone)]
pub struct Store {
    worker: Arc<WorkerHandle>,
    listeners: Listeners,
}

struct WakeStream {
    store: Store,
    sequence: Option<u128>,
    pending: VecDeque<Wake>,
    idle: bool,
}

impl Store {
    /// Opens a store, creating it if needed.
    ///
    /// Formats 5 through 14 are upgraded transactionally to format 15, which assigns new
    /// random blob IDs and a single owner to each held blob. Format 14 stored private
    /// checkpoints separately from tool call records. Earlier upgrades recorded detached
    /// and suspended tool calls, gave child agents a state instead of an inbox section, indexed
    /// and counted them by the call that created them, indexed those that are stalled or have
    /// stalled descendants, recorded where messages came from and kept receipts of changes to
    /// pending messages. Earlier messages came from clients. Format 5 databases also gain indexes
    /// of each agent's request receipts. Older binaries cannot reopen an upgraded database.
    ///
    /// # Errors
    ///
    /// Returns [`UnsupportedFormat`](StoreError::UnsupportedFormat) for databases in another
    /// format. Returns other errors if the database cannot be opened or the worker cannot be
    /// started.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        Self::new(redb::Database::create(path)?)
    }

    /// Creates an in-memory store.
    ///
    /// # Errors
    ///
    /// Returns an error if the database cannot be created or the worker cannot be started.
    pub fn memory() -> Result<Self, StoreError> {
        Self::new(
            redb::Database::builder().create_with_backend(redb::backends::InMemoryBackend::new())?,
        )
    }

    fn new(database: redb::Database) -> Result<Self, StoreError> {
        let transaction = database.begin_write()?;
        {
            let mut records = Records(transaction.open_table(records::RECORDS)?);
            match records.get::<u32>(&[])? {
                Some(15) => {}
                None => records.put(&[], &15_u32)?,
                Some(format @ 5..=14) => {
                    if format == 5 {
                        records.index_requests()?;
                    }
                    if format <= 7 {
                        let scopes = transaction.open_table(crate::scope_records::SCOPES)?;
                        crate::agents::restate_children(&mut records, &scopes)?;
                    }
                    if format <= 8 {
                        crate::agents::index_calls(&mut records)?;
                    } else if format == 9 {
                        crate::agents::index_stalled(&mut records)?;
                    }
                    if format < 14 {
                        crate::tool_access_records::migrate_checkpoints(&mut records)?;
                    }
                    crate::blob_records::migrate(&transaction, &mut records)?;
                    records.put(&[], &15_u32)?;
                }
                Some(_) => return Err(StoreError::UnsupportedFormat),
            }
            crate::blob_records::expire(&transaction, &mut records)?;
            crate::agents::expire(&mut records, crate::agents::now_millis())?;
            crate::stalls::expire(&mut records, crate::agents::now_millis())?;
            crate::suspensions::wake(&mut records, crate::agents::now_millis())?;
            crate::agents::index_releases(&mut records)?;
        }
        transaction.open_table(crate::blob_records::BYTES)?;
        transaction.open_table(crate::blob_records::UPLOADS)?;
        transaction.open_table(crate::blob_records::CHUNKS)?;
        transaction.open_table(crate::role_records::ROLES)?;
        transaction.open_table(crate::skill_records::SKILLS)?;
        transaction.open_table(crate::skill_records::FILES)?;
        transaction.open_table(crate::scope_records::SCOPES)?;
        transaction.open_table(crate::scope_records::REQUESTS)?;
        transaction.open_table(crate::usage_records::USAGE)?;
        transaction.commit()?;
        let listeners = Listeners::default();
        let worker = Arc::new(WorkerHandle::new(database, listeners.clone())?);
        Ok(Self { worker, listeners })
    }

    pub(crate) const fn worker(&self) -> &Arc<WorkerHandle> {
        &self.worker
    }

    pub(crate) const fn listeners(&self) -> &Listeners {
        &self.listeners
    }

    pub(crate) async fn request(
        &self,
        idempotency_key: String,
        request: Request,
    ) -> Result<(), StoreError> {
        self.worker()
            .call(move |worker| {
                let transaction = worker.database.begin_write()?;
                let (agent_id, interrupt, wake, summary_changed) = {
                    let mut records = Records(transaction.open_table(records::RECORDS)?);
                    if records.applied(&idempotency_key, &request)? {
                        return Ok(());
                    }
                    if crate::role_records::apply(&transaction, &mut records, &request)? {
                        records.put_request(&idempotency_key, &request)?;
                        drop(records);
                        transaction.commit()?;
                        return Ok(());
                    }
                    if let Some(resumed) = apply_resume_request(&mut records, &request)? {
                        records.put_request(&idempotency_key, &request)?;
                        drop(records);
                        transaction.commit()?;
                        worker.notify_changed(&resumed.changed);
                        for (id, interrupt) in resumed.agents {
                            worker.notify_wake(id, interrupt);
                        }
                        return Ok(());
                    }
                    let edit = apply_collection_request(&mut records, &request)?;
                    if let Some((id, changed, summary_changed)) = edit {
                        records.put_request(&idempotency_key, &request)?;
                        drop(records);
                        transaction.commit()?;
                        if changed {
                            worker.listeners.notify(Topic::Agent(id));
                        }
                        if summary_changed {
                            worker.listeners.notify(Topic::Agents);
                            worker.listeners.notify(Topic::Snoozes);
                            worker.listeners.notify(Topic::WorkspaceReleases);
                        }
                        return Ok(());
                    }
                    if let Request::SendMessage(id, _) | Request::InterruptAgent(id, Some(_), _) =
                        &request
                        && crate::metadata::agent_parent(&records.agent(*id)?.agent.extensions)
                            .is_some()
                    {
                        return Err(StoreError::AgentDenied);
                    }
                    let (agent, wake, ancestors, caller) =
                        apply_agent_request(&mut records, &request)?;
                    let id = agent.agent.id;
                    let summary_changed = crate::agents::sync_agent(
                        &mut records,
                        &agent,
                        crate::agents::now_millis(),
                    )?;
                    records.put_request(&idempotency_key, &request)?;
                    (
                        id,
                        agent.interrupt_intent,
                        wake,
                        (summary_changed, ancestors, caller),
                    )
                };
                transaction.commit()?;
                let (summary_changed, ancestors, caller) = summary_changed;
                if summary_changed {
                    worker.listeners.notify(Topic::Agents);
                    worker.listeners.notify(Topic::Snoozes);
                }
                worker.notify_changed(&ancestors);
                if let Some(caller) = caller {
                    worker.listeners.notify(Topic::Agent(caller));
                }
                worker.listeners.notify(Topic::Agent(agent_id));
                worker.listeners.notify(Topic::AgentScopes);
                if interrupt {
                    if let Some(preview) = worker.previews.get_mut(&agent_id) {
                        preview.invalidate();
                    }
                    worker.listeners.notify(Topic::Preview(agent_id));
                }
                if wake {
                    worker.notify_wake(agent_id, interrupt);
                }
                Ok(())
            })
            .await
    }
}

fn apply_collection_request(
    records: &mut Records<redb::Table<'_, &'static [u8], &'static [u8]>>,
    request: &Request,
) -> Result<Option<(u128, bool, bool)>, StoreError> {
    let (id, (changed, summary_changed)) = match request {
        Request::SetTitle {
            id,
            expected,
            title,
        } => (
            *id,
            crate::metadata::set_title(records, *id, *expected, title.as_deref())?,
        ),
        Request::SetPinned {
            id,
            expected,
            pinned,
        } => (
            *id,
            crate::metadata::set_pinned(
                records,
                *id,
                *expected,
                *pinned,
                crate::agents::now_millis(),
            )?,
        ),
        Request::SetInbox {
            id,
            expected,
            inbox,
            until,
        } => (
            *id,
            crate::agents::set_inbox(
                records,
                *id,
                *expected,
                *inbox,
                *until,
                crate::agents::now_millis(),
            )?,
        ),
        Request::ChangeMessage {
            id,
            message,
            change,
        } => (
            *id,
            (
                true,
                crate::messages::change(records, *id, *message, change)?,
            ),
        ),
        Request::CreateAgent(..)
        | Request::SendMessage(..)
        | Request::InterruptAgent(..)
        | Request::InterruptToolCalls(..)
        | Request::ResumeAgent(..)
        | Request::ResumeSubtree(..)
        | Request::PutRole { .. }
        | Request::DeleteRole { .. }
        | Request::PutSkillFile { .. }
        | Request::DeleteSkillFile { .. }
        | Request::DeleteSkill { .. } => {
            return Ok(None);
        }
    };
    Ok(Some((id, changed, summary_changed)))
}

fn apply_resume_request(
    records: &mut Records<redb::Table<'_, &'static [u8], &'static [u8]>>,
    request: &Request,
) -> Result<Option<crate::stalls::Resumed>, StoreError> {
    let (id, subtree) = match request {
        Request::ResumeAgent(id) => (*id, false),
        Request::ResumeSubtree(id) => (*id, true),
        Request::CreateAgent(..)
        | Request::SendMessage(..)
        | Request::ChangeMessage { .. }
        | Request::InterruptAgent(..)
        | Request::InterruptToolCalls(..)
        | Request::SetTitle { .. }
        | Request::SetPinned { .. }
        | Request::SetInbox { .. }
        | Request::PutRole { .. }
        | Request::DeleteRole { .. }
        | Request::PutSkillFile { .. }
        | Request::DeleteSkillFile { .. }
        | Request::DeleteSkill { .. } => return Ok(None),
    };
    crate::stalls::resume_agents(records, id, subtree).map(Some)
}

/// Applies a request to its agent. Returns the agent, whether to wake it, the ancestors whose
/// stalled descendant counts changed and the caller whose call created it.
pub fn apply_agent_request(
    records: &mut Records<redb::Table<'_, &'static [u8], &'static [u8]>>,
    request: &Request,
) -> Result<(AgentRecord, bool, Vec<u128>, Option<u128>), StoreError> {
    let (mut agent, message, interrupt, include_async_tool_calls, create) = match request {
        Request::CreateAgent(agent, message) => {
            if records
                .get::<AgentRecord>(&records::key(records::AGENT, agent.id, &[]))?
                .is_some()
            {
                return Err(StoreError::Conflict("agent already exists"));
            }
            if crate::agents::deleted(records, agent.id)? {
                return Err(StoreError::Conflict("agent was deleted"));
            }
            let agent = AgentRecord {
                agent: agent.clone(),
                latest_event: None,
                parked_at: None,
                interrupt_intent: false,
                interrupt_includes_async_tool_calls: false,
                tool_call_interrupt_intents: BTreeSet::new(),
                suspended_tool_calls: BTreeSet::new(),
                revision: 1,
                metadata_revision: records::initial_metadata_revision(),
                activity_revision: 1,
                turn_active: false,
                next_position: 0,
                pending_messages: 0,
                consumed_messages: records::MessageCounts::default(),
                pending_tool_calls: 0,
                synchronous_tool_calls: 0,
                stalled: None,
                stalled_until: None,
                stall_token: 0,
                stalled_descendants: 0,
            };
            (agent, message.as_ref(), false, false, true)
        }
        Request::SendMessage(id, message) => {
            (records.agent(*id)?, Some(message), false, false, false)
        }
        Request::InterruptAgent(id, message, include_async_tool_calls) => (
            records.agent(*id)?,
            message.as_ref(),
            true,
            *include_async_tool_calls,
            false,
        ),
        Request::InterruptToolCalls(id, call_ids) => {
            let (agent, wake, ancestors) = interrupt_tool_calls(records, *id, call_ids)?;
            return Ok((agent, wake, ancestors, None));
        }
        Request::ChangeMessage { .. }
        | Request::ResumeAgent(..)
        | Request::ResumeSubtree(..)
        | Request::SetTitle { .. }
        | Request::SetPinned { .. }
        | Request::SetInbox { .. }
        | Request::PutRole { .. }
        | Request::DeleteRole { .. }
        | Request::PutSkillFile { .. }
        | Request::DeleteSkillFile { .. }
        | Request::DeleteSkill { .. } => {
            unreachable!()
        }
    };
    let id = agent.agent.id;
    let activity = agent.activity();
    if !create {
        agent.revision = agent
            .revision
            .checked_add(1)
            .expect("revisions do not overflow");
    }
    if create {
        records.change(id, records::AGENT, &[], None, agent.revision)?;
        records.change(id, records::ACTIVITY, &[], None, agent.revision)?;
    }
    let ancestors = if create {
        crate::stalls::count_children(records, &mut agent)?
    } else {
        crate::stalls::clear(records, &mut agent)?
    };
    if let Some(message) = message {
        records.push_message(&mut agent, message)?;
    }
    if interrupt {
        if !agent.interrupt_intent {
            agent.interrupt_intent = true;
            agent.interrupt_includes_async_tool_calls = false;
        }
        agent.interrupt_includes_async_tool_calls |= include_async_tool_calls;
    }
    if !create {
        records.update_activity(&mut agent, &activity)?;
    }
    records.save_agent(&agent)?;
    let caller = if create {
        crate::agents::count_child(records, &agent)?
    } else {
        None
    };
    Ok((agent, interrupt || message.is_some(), ancestors, caller))
}

fn interrupt_tool_calls(
    records: &mut Records<redb::Table<'_, &'static [u8], &'static [u8]>>,
    id: u128,
    call_ids: &[String],
) -> Result<(AgentRecord, bool, Vec<u128>), StoreError> {
    let mut agent = records.agent(id)?;
    let activity = agent.activity();
    agent.revision = agent
        .revision
        .checked_add(1)
        .expect("revisions do not overflow");
    let ancestors = crate::stalls::clear(records, &mut agent)?;
    for call_id in call_ids {
        let key = records::key(records::TOOL_CALL, id, call_id.as_bytes());
        let mut call = records
            .get::<ToolCallRecord>(&key)?
            .ok_or(StoreError::Conflict("tool call does not exist"))?;
        if call.resolved_at.is_none() && agent.tool_call_interrupt_intents.insert(call_id.clone()) {
            records.change(
                id,
                records::TOOL_CALL,
                call_id.as_bytes(),
                Some(call.revision),
                agent.revision,
            )?;
            call.revision = agent.revision;
            records.put(&key, &call)?;
        }
    }
    records.update_activity(&mut agent, &activity)?;
    records.save_agent(&agent)?;
    Ok((agent, true, ancestors))
}

fn detach_synchronous_tool_call(
    records: &mut Records<redb::Table<'_, &'static [u8], &'static [u8]>>,
    agent: &mut AgentRecord,
    mut record: ToolCallRecord,
    call_id: String,
    detach: data::ToolDetach,
) -> Result<(), StoreError> {
    agent.synchronous_tool_calls = agent
        .synchronous_tool_calls
        .checked_sub(1)
        .expect("synchronous call is pending");
    let event =
        records.append_event(agent, data::EventPayload::ToolCallDetached(call_id, detach))?;
    record.detach = Some(records::ToolCallDetach { event: Some(event) });
    records.change(
        agent.agent.id,
        records::TOOL_CALL,
        record.call.id.as_bytes(),
        Some(record.revision),
        agent.revision,
    )?;
    record.revision = agent.revision;
    records.put(
        &records::key(
            records::TOOL_CALL,
            agent.agent.id,
            record.call.id.as_bytes(),
        ),
        &record,
    )?;
    Ok(())
}

fn tool_call_interrupt_intents<T: redb::ReadableTable<&'static [u8], &'static [u8]>>(
    records: &Records<T>,
    agent: &AgentRecord,
) -> Result<BTreeSet<String>, StoreError> {
    if agent.interrupt_intent && agent.interrupt_includes_async_tool_calls {
        records
            .prefix::<String>(&records::key(records::PENDING_TOOL, agent.agent.id, &[]))?
            .collect()
    } else {
        Ok(agent.tool_call_interrupt_intents.clone())
    }
}

impl ClientStore for Store {
    type Error = StoreError;

    async fn create_agent(
        &self,
        idempotency_key: &str,
        agent: &Agent,
        message: Option<&Message>,
    ) -> Result<(), StoreError> {
        self.request(
            idempotency_key.into(),
            Request::CreateAgent(agent.clone().into(), message.cloned().map(Into::into)),
        )
        .await
    }

    async fn interrupt_agent(
        &self,
        idempotency_key: &str,
        agent_id: AgentId,
        include_async_tool_calls: bool,
        message: Option<&Message>,
    ) -> Result<(), StoreError> {
        self.request(
            idempotency_key.into(),
            Request::InterruptAgent(
                agent_id.into(),
                message.cloned().map(Into::into),
                include_async_tool_calls,
            ),
        )
        .await
    }

    async fn interrupt_tool_calls(
        &self,
        idempotency_key: &str,
        agent_id: AgentId,
        call_ids: &[ToolCallId],
    ) -> Result<(), StoreError> {
        self.request(
            idempotency_key.into(),
            Request::InterruptToolCalls(
                agent_id.into(),
                call_ids.iter().cloned().map(Into::into).collect(),
            ),
        )
        .await
    }

    async fn send_message(
        &self,
        idempotency_key: &str,
        agent_id: AgentId,
        message: &Message,
    ) -> Result<(), StoreError> {
        self.request(
            idempotency_key.into(),
            Request::SendMessage(agent_id.into(), message.clone().into()),
        )
        .await
    }

    async fn resume_agent(
        &self,
        idempotency_key: &str,
        agent_id: AgentId,
    ) -> Result<(), StoreError> {
        self.request(
            idempotency_key.into(),
            Request::ResumeAgent(agent_id.into()),
        )
        .await
    }
}

impl RuntimeStore for Store {
    type Error = StoreError;

    async fn agent(&self, agent_id: AgentId) -> Result<Option<Agent>, StoreError> {
        self.worker()
            .call(move |worker| {
                let transaction = worker.database.begin_read()?;
                let records = Records(transaction.open_table(records::RECORDS)?);
                Ok(records
                    .get::<AgentRecord>(&records::key(records::AGENT, agent_id.into(), &[]))?
                    .map(|record| record.agent.into()))
            })
            .await
    }

    async fn agent_state(&self, agent_id: AgentId) -> Result<Option<AgentState>, StoreError> {
        self.worker()
            .call(move |worker| {
                let transaction = worker.database.begin_read()?;
                let records = Records(transaction.open_table(records::RECORDS)?);
                let Some(agent) = records.get::<AgentRecord>(&records::key(
                    records::AGENT,
                    agent_id.into(),
                    &[],
                ))?
                else {
                    return Ok(None);
                };
                Ok(Some(AgentState {
                    latest_event: agent.latest_event.map(Into::into),
                    parked_at: agent.parked_at.map(Into::into),
                    interrupt_intent: agent.interrupt_intent,
                    tool_call_interrupt_intents: tool_call_interrupt_intents(&records, &agent)?
                        .into_iter()
                        .map(Into::into)
                        .collect(),
                    suspended_tool_calls: agent
                        .suspended_tool_calls
                        .iter()
                        .cloned()
                        .map(Into::into)
                        .collect(),
                    has_pending_messages: agent.pending_messages != 0,
                    is_stalled: agent.stalled.is_some(),
                    stall_token: agent.stall_token.into(),
                }))
            })
            .await
    }

    fn wakes(&self) -> impl Stream<Item = Result<Wake, StoreError>> + Send {
        let state = WakeStream {
            store: self.clone(),
            sequence: None,
            pending: VecDeque::new(),
            idle: false,
        };
        stream::try_unfold(state, async move |mut state| {
            loop {
                if let Some(wake) = state.pending.pop_front() {
                    return Ok(Some((wake, state)));
                }
                let notified = state.store.listeners().listen(Topic::Wakes);
                let sequence = state.sequence;
                let (latest, wakes) = state
                    .store
                    .worker
                    .call(move |worker| {
                        let wakes = if let Some(sequence) = sequence {
                            worker
                                .wakes
                                .values()
                                .filter(|(updated, _)| *updated > sequence)
                                .map(|(_, wake)| *wake)
                                .collect::<VecDeque<_>>()
                        } else {
                            let transaction = worker.database.begin_read()?;
                            let records = Records(transaction.open_table(records::RECORDS)?);
                            records
                                .prefix::<(u128, bool)>(&[records::READY])?
                                .map(|item| {
                                    item.map(|(id, interrupt)| {
                                        if interrupt {
                                            Wake::Interrupt(id.into())
                                        } else {
                                            Wake::Reconcile(id.into())
                                        }
                                    })
                                })
                                .collect::<Result<_, _>>()?
                        };
                        Ok((worker.wake_sequence, wakes))
                    })
                    .await?;
                state.sequence = Some(latest);
                if !wakes.is_empty() {
                    state.pending = wakes;
                    state.idle = false;
                } else if !state.idle {
                    state.idle = true;
                    return Ok(Some((Wake::Idle, state)));
                } else {
                    notified.await;
                }
            }
        })
    }

    fn events(
        &self,
        agent_id: AgentId,
        from: EventCursor,
        until: Option<EventCursor>,
    ) -> impl Stream<Item = Result<Event, StoreError>> + Send {
        stream::try_unfold(
            (self.clone(), Some(u128::from(from)), VecDeque::new()),
            move |(store, mut from, mut pending)| async move {
                loop {
                    if let Some(event) = pending.pop_front() {
                        return Ok(Some((event, (store, from, pending))));
                    }
                    let Some(cursor) = from else {
                        return Ok(None);
                    };
                    pending = store
                        .worker
                        .call(move |worker| {
                            let transaction = worker.database.begin_read()?;
                            let records = Records(transaction.open_table(records::RECORDS)?);
                            records.agent(agent_id.into())?;
                            let prefix = records::key(records::EVENT, agent_id.into(), &[]);
                            let start = match until.map(u128::from) {
                                Some(until) if until >= cursor => return Ok(VecDeque::new()),
                                Some(until) => records::key(
                                    records::EVENT,
                                    agent_id.into(),
                                    &until
                                        .checked_add(1)
                                        .expect("cursor is below upper bound")
                                        .to_be_bytes(),
                                ),
                                None => prefix.clone(),
                            };
                            let end = cursor.checked_add(1).map_or_else(
                                || records::prefix_end(&prefix),
                                |next| {
                                    records::key(
                                        records::EVENT,
                                        agent_id.into(),
                                        &next.to_be_bytes(),
                                    )
                                },
                            );
                            records
                                .range::<EventRecord>(&start, &end)?
                                .rev()
                                .take(128)
                                .map(|event| event.map(|record| record.event.into()))
                                .collect::<Result<VecDeque<Event>, StoreError>>()
                        })
                        .await?;
                    from = pending
                        .back()
                        .and_then(|event| u128::from(event.cursor).checked_sub(1));
                    if pending.is_empty() {
                        return Ok(None);
                    }
                }
            },
        )
    }

    async fn settle_interrupt(
        &self,
        agent_id: AgentId,
        expected_latest_event: Option<EventCursor>,
        tool_results: &[ToolResult],
    ) -> Result<(), StoreError> {
        let results = tool_results
            .iter()
            .cloned()
            .map(Into::into)
            .collect::<Vec<data::ToolResult>>();
        self.worker()
            .call(move |worker| {
                worker.mutate(agent_id.into(), |records, agent| {
                    agent.check_latest_event(expected_latest_event.map(Into::into))?;
                    if !agent.interrupt_intent {
                        return Err(StoreError::Conflict("agent has no interrupt intent"));
                    }
                    let intents = tool_call_interrupt_intents(records, agent)?;
                    let pending = records
                        .prefix::<String>(&records::key(
                            records::PENDING_TOOL,
                            agent_id.into(),
                            &[],
                        ))?
                        .collect::<Result<Vec<_>, _>>()?;
                    let mut interrupted = BTreeSet::new();
                    for id in pending {
                        let call = records
                            .get::<ToolCallRecord>(&records::key(
                                records::TOOL_CALL,
                                agent_id.into(),
                                id.as_bytes(),
                            ))?
                            .expect("pending tool call exists");
                        if !call.is_async() || intents.contains(&id) {
                            interrupted.insert(id);
                        }
                    }
                    let provided = results
                        .iter()
                        .map(|result| result.call_id.clone())
                        .collect::<BTreeSet<_>>();
                    if provided.len() != results.len() || interrupted != provided {
                        return Err(StoreError::Conflict(
                            "results must match all interrupted tool calls",
                        ));
                    }
                    for result in results {
                        crate::worker::append_tool_result(records, agent, result)?;
                    }
                    records.append_event(
                        agent,
                        data::EventPayload::TurnEnd(data::TurnEnd::Interrupted),
                    )?;
                    agent.interrupt_intent = false;
                    agent.interrupt_includes_async_tool_calls = false;
                    agent.parked_at = agent.latest_event;
                    Ok(())
                })
            })
            .await
    }

    async fn park(
        &self,
        agent_id: AgentId,
        expected_latest_event: Option<EventCursor>,
    ) -> Result<(), StoreError> {
        self.worker()
            .call(move |worker| {
                worker.mutate(agent_id.into(), |_, agent| {
                    agent.check_latest_event(expected_latest_event.map(Into::into))?;
                    agent.parked_at = agent.latest_event;
                    Ok(())
                })
            })
            .await
    }

    async fn stall(
        &self,
        agent_id: AgentId,
        expected_latest_event: Option<EventCursor>,
        expected_stall_token: StallToken,
        reason: &StallReason,
        until: Option<Timestamp>,
    ) -> Result<(), StoreError> {
        let reason: data::StallReason = reason.clone().into();
        let until = until.map(u64::from);
        self.worker()
            .call(move |worker| {
                let ancestors = worker.mutate(agent_id.into(), |records, agent| {
                    agent.check_latest_event(expected_latest_event.map(Into::into))?;
                    if agent.stall_token != u128::from(expected_stall_token) {
                        return Err(StoreError::Conflict("stall token does not match"));
                    }
                    crate::stalls::stall(records, agent, reason, until)
                })?;
                worker.notify_changed(&ancestors);
                if until.is_some() {
                    worker.listeners.notify(Topic::StallDeadlines);
                }
                Ok(())
            })
            .await
    }

    async fn consume_messages(
        &self,
        agent_id: AgentId,
        expected_latest_event: Option<EventCursor>,
        allow_queued: bool,
    ) -> Result<bool, StoreError> {
        self.worker()
            .call(move |worker| {
                worker.mutate(agent_id.into(), |records, agent| {
                    agent.check_latest_event(expected_latest_event.map(Into::into))?;
                    if agent.interrupt_intent {
                        return Err(StoreError::Conflict("agent has an interrupt intent"));
                    }
                    let ids = records
                        .prefix::<u128>(&records::key(records::QUEUE, agent.agent.id, &[]))?
                        .collect::<Result<Vec<_>, _>>()?;
                    let mut messages = Vec::new();
                    let mut queued = None;
                    for id in ids {
                        let message_key =
                            records::key(records::MESSAGE, agent.agent.id, &id.to_be_bytes());
                        let record = records
                            .get::<MessageRecord>(&message_key)?
                            .expect("queued message exists");
                        let message = record.message.as_ref().expect("queued message is pending");

                        match message.mode {
                            data::MessageMode::Steer => messages.push(record),
                            data::MessageMode::Queue if allow_queued && queued.is_none() => {
                                queued = Some(record);
                            }
                            data::MessageMode::Queue => {}
                        }
                    }
                    if messages.is_empty() {
                        messages.extend(queued);
                    }
                    let consumed = !messages.is_empty();
                    for mut record in messages {
                        let id = record.id;
                        let message_key =
                            records::key(records::MESSAGE, agent.agent.id, &id.to_be_bytes());
                        let message = record.message.take().expect("queued message is pending");
                        let consumed = match message.mode {
                            data::MessageMode::Steer => &mut agent.consumed_messages.steering,
                            data::MessageMode::Queue => &mut agent.consumed_messages.queued,
                        };
                        *consumed = consumed
                            .checked_add(1)
                            .expect("message count does not overflow");
                        let cursor = records.append_event(
                            agent,
                            data::EventPayload::Input(id, message.content, message.origin),
                        )?;
                        records.change(
                            agent.agent.id,
                            records::MESSAGE,
                            &id.to_be_bytes(),
                            Some(record.revision),
                            agent.revision,
                        )?;
                        record.revision = agent.revision;
                        record.input_cursor = Some(cursor);
                        records.put(&message_key, &record)?;
                        records.remove(&records::key(
                            records::QUEUE,
                            agent.agent.id,
                            &record.position.to_be_bytes(),
                        ))?;
                        agent.pending_messages = agent
                            .pending_messages
                            .checked_sub(1)
                            .expect("message is pending");
                    }
                    Ok(consumed)
                })
            })
            .await
    }

    async fn publish_model_response_chunk(
        &self,
        agent_id: AgentId,
        input_cursor: EventCursor,
        sequence: u32,
        chunk: &ModelResponseChunk,
    ) -> Result<(), StoreError> {
        let chunk = chunk.clone();
        self.worker()
            .call(move |worker| {
                worker.publish(agent_id.into(), input_cursor.into(), sequence, &chunk)
            })
            .await
    }

    async fn publish_compaction_started(
        &self,
        agent_id: AgentId,
        input_cursor: EventCursor,
    ) -> Result<(), StoreError> {
        self.worker()
            .call(move |worker| {
                worker.publish_compaction_started(agent_id.into(), input_cursor.into())
            })
            .await
    }

    async fn append_model_response(
        &self,
        agent_id: AgentId,
        expected_latest_event: EventCursor,
        ends_turn: bool,
        response: &ModelResponse,
    ) -> Result<(), StoreError> {
        let response: data::ModelResponse = response.clone().into();
        self.worker()
            .call(move |worker| {
                let notified = worker.mutate_in(agent_id.into(), |tx, records, agent| {
                    agent.check_latest_event(Some(expected_latest_event.into()))?;
                    if agent.parked_at == agent.latest_event {
                        return Err(StoreError::Conflict("agent is parked at the input cursor"));
                    }
                    if agent.synchronous_tool_calls != 0 {
                        return Err(StoreError::Conflict(
                            "agent has unresolved synchronous tool calls",
                        ));
                    }
                    let mut ids = BTreeSet::new();
                    let mut tool_calls = Vec::new();
                    for output in &response.output {
                        if let data::ModelOutput::ToolCall(call) = output {
                            tool_calls.push(call.clone());
                            if !ids.insert(&call.id) {
                                return Err(StoreError::Conflict(
                                    "duplicate tool call ID in response",
                                ));
                            }
                            if records
                                .get::<ToolCallRecord>(&records::key(
                                    records::TOOL_CALL,
                                    agent.agent.id,
                                    call.id.as_bytes(),
                                ))?
                                .is_some()
                            {
                                return Err(StoreError::Conflict("tool call ID already exists"));
                            }
                        }
                    }
                    crate::usage_records::record_response(tx, agent, &response)?;
                    let cursor =
                        records.append_event(agent, data::EventPayload::ModelResponse(response))?;
                    for call in tool_calls {
                        let id = call.id.clone();
                        agent.pending_tool_calls = agent
                            .pending_tool_calls
                            .checked_add(1)
                            .expect("tool call count does not overflow");
                        if !call.is_async {
                            agent.synchronous_tool_calls = agent
                                .synchronous_tool_calls
                                .checked_add(1)
                                .expect("tool call count does not overflow");
                        }
                        records.put(
                            &records::key(records::TOOL_CALL, agent.agent.id, id.as_bytes()),
                            &ToolCallRecord {
                                call,
                                created_at: cursor,
                                resolved_at: None,
                                prepared: false,
                                revision: agent.revision,
                                consumed_messages: agent.consumed_messages,
                                detach: None,
                                task_handles: BTreeSet::new(),
                                suspension: None,
                            },
                        )?;
                        records.put(
                            &records::key(records::PENDING_TOOL, agent.agent.id, id.as_bytes()),
                            &id,
                        )?;
                        records.change(
                            agent.agent.id,
                            records::TOOL_CALL,
                            id.as_bytes(),
                            None,
                            agent.revision,
                        )?;
                    }
                    if ends_turn {
                        let cursor = records.append_event(
                            agent,
                            data::EventPayload::TurnEnd(data::TurnEnd::Completed),
                        )?;
                        if agent.pending_messages == 0
                            && crate::metadata::agent_parent(&agent.agent.extensions).is_none()
                        {
                            crate::notification_records::record(records, agent.agent.id, cursor)?;
                            return Ok(true);
                        }
                    }
                    Ok(false)
                })?;
                if notified {
                    worker.listeners.notify(Topic::Notifications);
                }
                Ok(())
            })
            .await
    }

    async fn append_compaction(
        &self,
        agent_id: AgentId,
        expected_latest_event: EventCursor,
        compaction: &Compaction,
    ) -> Result<(), StoreError> {
        let compaction: data::Compaction = compaction.clone().into();
        self.worker()
            .call(move |worker| {
                worker.mutate_in(agent_id.into(), |tx, records, agent| {
                    agent.check_latest_event(Some(expected_latest_event.into()))?;
                    if records
                        .get::<EventRecord>(&records::key(
                            records::EVENT,
                            agent.agent.id,
                            &compaction.last_event.to_be_bytes(),
                        ))?
                        .is_none()
                    {
                        return Err(StoreError::Conflict("compaction cursor does not exist"));
                    }
                    let pending = records
                        .prefix::<ToolCallRecord>(&records::key(
                            records::TOOL_CALL,
                            agent.agent.id,
                            &[],
                        ))?
                        .filter_map(|record| match record {
                            Ok(record)
                                if record.created_at <= compaction.last_event
                                    && record
                                        .resolved_at
                                        .is_none_or(|cursor| cursor > compaction.last_event) =>
                            {
                                let is_async = record.is_async_at(compaction.last_event);
                                let call = data::ToolCall {
                                    is_async,
                                    ..record.call
                                };
                                Some(Ok((call.id.clone(), call)))
                            }
                            Ok(_) => None,
                            Err(error) => Some(Err(error)),
                        })
                        .collect::<Result<BTreeMap<_, _>, StoreError>>()?;
                    if pending.values().any(|call| !call.is_async) {
                        return Err(StoreError::Conflict(
                            "agent has unresolved synchronous tool calls",
                        ));
                    }
                    let provided = compaction
                        .pending_tool_calls
                        .iter()
                        .map(|call| (call.id.clone(), call.clone()))
                        .collect::<BTreeMap<_, _>>();
                    if provided.len() != compaction.pending_tool_calls.len() || provided != pending
                    {
                        return Err(StoreError::Conflict("pending tool calls do not match"));
                    }
                    crate::usage_records::record_compaction(tx, agent, &compaction)?;
                    let parked = agent.parked_at == agent.latest_event;
                    records.append_event(agent, data::EventPayload::Compaction(compaction))?;
                    if parked {
                        agent.parked_at = agent.latest_event;
                    }
                    Ok(())
                })
            })
            .await
    }

    async fn prepare_tool_call(
        &self,
        agent_id: AgentId,
        call_id: &ToolCallId,
    ) -> Result<bool, StoreError> {
        let call_id = call_id.clone();
        self.worker()
            .call(move |worker| {
                worker.mutate(agent_id.into(), |records, agent| {
                    let key = records::key(
                        records::TOOL_CALL,
                        agent.agent.id,
                        call_id.as_ref().as_bytes(),
                    );
                    let mut record = records
                        .get::<ToolCallRecord>(&key)?
                        .ok_or(StoreError::Conflict("tool call does not exist"))?;
                    if record.resolved_at.is_some() {
                        return Err(StoreError::Conflict("tool call is already resolved"));
                    }
                    let prepared = core::mem::replace(&mut record.prepared, true);
                    records.put(&key, &record)?;
                    Ok(prepared)
                })
            })
            .await
    }

    async fn detach_tool_call(
        &self,
        agent_id: AgentId,
        call_id: &ToolCallId,
        output: &ToolOutput,
    ) -> Result<(), StoreError> {
        let call_id = String::from(call_id.clone());
        let detach = data::ToolDetach {
            output: output.clone().into(),
        };
        self.worker()
            .call(move |worker| {
                let key = records::key(records::TOOL_CALL, agent_id.into(), call_id.as_bytes());
                let transaction = worker.database.begin_write()?;
                let synchronous = {
                    let mut records = Records(transaction.open_table(records::RECORDS)?);
                    let agent = records.agent(agent_id.into())?;
                    let mut record = records
                        .get::<ToolCallRecord>(&key)?
                        .ok_or(StoreError::Conflict("tool call does not exist"))?;
                    if record.resolved_at.is_some() {
                        return Err(StoreError::Conflict("tool call is already resolved"));
                    }
                    if record.detach.is_some() {
                        return Ok(());
                    }
                    if agent.tool_call_interrupt_intents.contains(&call_id)
                        || (agent.interrupt_intent
                            && (agent.interrupt_includes_async_tool_calls || !record.call.is_async))
                    {
                        return Err(StoreError::Conflict("tool call is interrupted"));
                    }
                    if record.call.is_async {
                        record.detach = Some(records::ToolCallDetach { event: None });
                        records.put(&key, &record)?;
                        None
                    } else {
                        Some(record)
                    }
                };
                let Some(record) = synchronous else {
                    transaction.commit()?;
                    return Ok(());
                };
                transaction.abort()?;
                worker.mutate(agent_id.into(), |records, agent| {
                    detach_synchronous_tool_call(records, agent, record, call_id, detach)
                })?;
                worker.notify_wake(agent_id.into(), false);
                Ok(())
            })
            .await
    }

    async fn suspend_tool_call(
        &self,
        agent_id: AgentId,
        call_id: &ToolCallId,
        until: Timestamp,
    ) -> Result<(), StoreError> {
        let call_id = String::from(call_id.clone());
        let until = u64::from(until);
        self.worker()
            .call(move |worker| {
                let (waits, wake) = worker.mutate(agent_id.into(), |records, agent| {
                    let key = records::key(records::TOOL_CALL, agent.agent.id, call_id.as_bytes());
                    let mut record = records
                        .get::<ToolCallRecord>(&key)?
                        .ok_or(StoreError::Conflict("tool call does not exist"))?;
                    if record.resolved_at.is_some() {
                        return Err(StoreError::Conflict("tool call is already resolved"));
                    }
                    let waits = crate::suspensions::suspend(
                        records,
                        agent,
                        &mut record,
                        until,
                        crate::agents::now_millis(),
                    )?;
                    records.put(&key, &record)?;
                    let wake =
                        (!waits && agent.stalled.is_none()).then_some(agent.interrupt_intent);
                    Ok((waits, wake))
                })?;
                if waits {
                    worker.listeners.notify(Topic::ToolCallWakes);
                }
                if let Some(interrupt) = wake {
                    worker.notify_wake(agent_id.into(), interrupt);
                }
                Ok(())
            })
            .await
    }

    async fn append_tool_result(
        &self,
        agent_id: AgentId,
        result: &ToolResult,
    ) -> Result<(), StoreError> {
        let result: data::ToolResult = result.clone().into();
        self.worker()
            .call(move |worker| {
                worker.mutate(agent_id.into(), |records, agent| {
                    crate::worker::append_tool_result(records, agent, result)
                })
            })
            .await
    }
}
