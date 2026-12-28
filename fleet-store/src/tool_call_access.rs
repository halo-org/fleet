use crate::{
    Store, StoreError, Topic, data,
    records::{self, AgentRecord, EventRecord, MessageRecord, Records, Request, ToolCallRecord},
    scope_records::REQUESTS,
    waits::Registration,
};
use fleet_core::{AgentId, ToolCall, ToolCallId};
use fleet_kit::{
    MessageCounts, PendingToolCall, Revision, TaskStatus, TaskWait, ToolCallsErrorKind,
    ToolCallsState,
};
use futures_util::future::{self, Either};
use redb::{ReadableDatabase as _, ReadableTable as _};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, OnceLock},
};

/// Access to an agent's own tool calls within a driving tool call.
///
/// Access closes once the driving call is absent, resolved or being interrupted. The store keeps
/// task handle bindings but does not read tool definitions, so callers supply the handles that
/// unbound calls declare when they read the state.
#[derive(Clone)]
pub struct ToolCallAccess {
    store: Store,
    agent: AgentId,
    call: ToolCallId,
    keys: Vec<(u64, String)>,
    timer: Arc<OnceLock<Registration>>,
}

type ReadRecords = Records<redb::ReadOnlyTable<&'static [u8], &'static [u8]>>;

impl Store {
    /// Grants access to an agent's own tool calls for one attempt of a driving tool call.
    /// Drop the access and its clones when the attempt ends.
    #[must_use]
    pub fn tool_call_access(&self, agent: AgentId, call: ToolCallId) -> ToolCallAccess {
        ToolCallAccess {
            store: self.clone(),
            agent,
            call,
            keys: Vec::new(),
            timer: Arc::default(),
        }
    }

    /// Returns the task handles bound to each of the given tool calls of an agent.
    ///
    /// Resolved calls keep the handles they held. Calls that do not exist are left out.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::AgentNotFound`] when the agent does not exist.
    pub async fn task_handles(
        &self,
        agent: AgentId,
        calls: BTreeSet<ToolCallId>,
    ) -> Result<BTreeMap<ToolCallId, BTreeSet<String>>, StoreError> {
        let agent_id = u128::from(agent);
        self.worker()
            .call(move |worker| {
                let transaction = worker.database.begin_read()?;
                let records = Records(transaction.open_table(records::RECORDS)?);
                records.agent(agent_id)?;
                calls
                    .into_iter()
                    .filter_map(|call| {
                        let record = tool_call(&records, agent_id, call.as_ref()).transpose()?;
                        Some(record.map(|record| (call, record.task_handles)))
                    })
                    .collect()
            })
            .await
    }
}

impl ToolCallAccess {
    /// Namespaces operation keys by the generations and keys of the tool access calls leading to
    /// the caller.
    #[must_use]
    pub fn nested(mut self, keys: Vec<(u64, String)>) -> Self {
        self.keys = keys;
        self
    }

    /// Binds a task handle to the driving call.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::ScopeClosed`] once access closes and
    /// [`StoreError::TaskHandleInUse`] while another unresolved call of the agent holds the handle.
    pub async fn bind(&self, task_handle: &str) -> Result<(), StoreError> {
        let agent_id = u128::from(self.agent);
        let call = self.call.to_string();
        let task_handle = task_handle.to_owned();
        self.store
            .worker()
            .call(move |worker| {
                let record = {
                    let transaction = worker.database.begin_read()?;
                    let records = Records(transaction.open_table(records::RECORDS)?);
                    driving_call(&records, &records.agent(agent_id)?, &call)?
                };
                if record.task_handles.contains(&task_handle) {
                    return Ok(());
                }
                worker.mutate(agent_id, |records, _| {
                    records.bind_task(agent_id, record, task_handle)
                })
            })
            .await
    }

    /// Reports the active count and the eligibility sampled at resolution. Probe only.
    ///
    /// # Errors
    /// Returns an error if the driver cannot be read.
    pub async fn turn_end_probe(&self) -> Result<(usize, bool), StoreError> {
        let agent = u128::from(self.agent);
        let call = self.call.to_string();
        self.store
            .worker()
            .call(move |worker| {
                let transaction = worker.database.begin_read()?;
                let records = Records(transaction.open_table(records::RECORDS)?);
                let record = tool_call(&records, agent, &call)?.ok_or(StoreError::ScopeClosed)?;
                Ok(match record.turn_end_probe {
                    None => (0, false),
                    Some(records::TurnEndProbe::Open(requests)) => (requests.active(), false),
                    Some(records::TurnEndProbe::Resolved { active, eligible }) => {
                        (active, eligible)
                    }
                })
            })
            .await
    }

    async fn update_requests<T: Send + 'static>(
        &self,
        update: impl FnOnce(&mut records::Requests) -> Result<T, StoreError> + Send + 'static,
    ) -> Result<T, StoreError> {
        let agent = u128::from(self.agent);
        let call = self.call.to_string();
        self.store
            .worker()
            .call(move |worker| {
                let transaction = worker.database.begin_write()?;
                let value = {
                    let mut records = Records(transaction.open_table(records::RECORDS)?);
                    let mut driver = driving_call(&records, &records.agent(agent)?, &call)?;
                    let probe = driver.turn_end_probe.get_or_insert_with(|| {
                        records::TurnEndProbe::Open(records::Requests::default())
                    });
                    let records::TurnEndProbe::Open(requests) = probe else {
                        return Err(StoreError::ScopeClosed);
                    };
                    let value = update(requests)?;
                    records.put(
                        &records::key(records::TOOL_CALL, agent, call.as_bytes()),
                        &driver,
                    )?;
                    value
                };
                transaction.commit()?;
                Ok(value)
            })
            .await
    }

    /// Sets the non-withdrawable control bit.
    ///
    /// # Errors
    /// Fails once access closes.
    pub async fn finish_turn(&self) -> Result<(), StoreError> {
        self.update_requests(|requests| {
            requests.sticky = true;
            Ok(())
        })
        .await
    }

    /// Writes a driver-wide slot once per operation.
    ///
    /// # Errors
    /// Fails on key conflict or once access closes.
    pub async fn set_turn_end(
        &self,
        key: &str,
        name: &str,
        active: bool,
    ) -> Result<(), StoreError> {
        let id = serde_json::to_string(&(&self.keys, key))?;
        let name = name.to_owned();
        self.update_requests(move |requests| {
            if let Some(previous) = requests.writes.get(&id) {
                return if previous == &(name, active) {
                    Ok(())
                } else {
                    Err(StoreError::IdempotencyConflict)
                };
            }
            if active {
                requests.names.insert(name.clone());
            } else {
                requests.names.remove(&name);
            }
            requests.writes.insert(id, (name, active));
            Ok(())
        })
        .await
    }

    /// Returns a stable token even after withdrawal.
    ///
    /// # Errors
    /// Fails once access closes or if token generation fails.
    pub async fn request_turn_end(&self, key: &str) -> Result<String, StoreError> {
        let id = serde_json::to_string(&(&self.keys, key))?;
        self.update_requests(move |requests| {
            if let Some(ticket) = requests.issued.get(&id) {
                return Ok(ticket.token.clone());
            }
            loop {
                let mut bytes = [0; 16];
                getrandom::fill(&mut bytes).map_err(StoreError::Random)?;
                let token = format!("{:032x}", u128::from_be_bytes(bytes));
                if !requests.issued.values().any(|ticket| ticket.token == token) {
                    requests.issued.insert(
                        id,
                        records::Ticket {
                            token: token.clone(),
                            withdrawn: false,
                        },
                    );
                    return Ok(token);
                }
            }
        })
        .await
    }

    /// Withdraws one request. No operation key is needed.
    ///
    /// # Errors
    /// Fails for an unknown token or once access closes.
    pub async fn withdraw_turn_end(&self, token: &str) -> Result<(), StoreError> {
        let token = token.to_owned();
        self.update_requests(move |requests| {
            let ticket = requests
                .issued
                .values_mut()
                .find(|ticket| ticket.token == token)
                .ok_or(StoreError::Conflict("unknown request"))?;
            ticket.withdrawn = true;
            Ok(())
        })
        .await
    }

    /// Signals an independent detach timer for this execution. Nested detaches are ignored.
    pub fn detaching(&self) {
        if self.keys.is_empty() {
            self.timer.get_or_init(|| {
                self.store
                    .waits()
                    .detaching(self.agent.into(), self.call.clone())
            });
        }
    }

    /// Returns the other unresolved calls in the driving call's context that have bound no task
    /// handle, in event order.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::ScopeClosed`] once access closes.
    pub async fn unbound_calls(&self) -> Result<Vec<ToolCall>, StoreError> {
        let agent_id = u128::from(self.agent);
        let call = self.call.to_string();
        self.store
            .worker()
            .call(move |worker| {
                let transaction = worker.database.begin_read()?;
                let records = Records(transaction.open_table(records::RECORDS)?);
                let driving_call = driving_call(&records, &records.agent(agent_id)?, &call)?;
                Ok(context(&records, agent_id, &driving_call)?
                    .into_iter()
                    .filter(|record| unbound(&driving_call, record))
                    .map(|record| record.call.into())
                    .collect())
            })
            .await
    }

    /// Returns the state once the agent's revision is newer than `after`.
    ///
    /// Without `after`, returns the current state. `declared` holds the task handles that calls
    /// declare, by call. A requested handle that is not pending is left out while another
    /// unresolved call in the context declares it and has bound no handle.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::ScopeClosed`] once access closes and
    /// [`StoreError::InvalidRevision`] when `after` is newer than the agent's revision.
    pub async fn state(
        &self,
        after: Option<Revision>,
        task_handles: &[String],
        declared: &BTreeMap<ToolCallId, String>,
    ) -> Result<ToolCallsState, StoreError> {
        let agent_id = u128::from(self.agent);
        loop {
            let notified = self.store.listeners().listen(Topic::Agent(agent_id));
            let call = self.call.to_string();
            let task_handles = task_handles.to_vec();
            let declared = declared.clone();
            let state = self
                .store
                .worker()
                .call(move |worker| {
                    let transaction = worker.database.begin_read()?;
                    let records = Records(transaction.open_table(records::RECORDS)?);
                    let agent = records.agent(agent_id)?;
                    let driving_call = driving_call(&records, &agent, &call)?;
                    match after.map(u128::from) {
                        Some(after) if after > agent.revision => Err(StoreError::InvalidRevision),
                        Some(after) if after == agent.revision => Ok(None),
                        _ => read_state(&records, &agent, &driving_call, &task_handles, &declared)
                            .map(Some),
                    }
                })
                .await?;
            if let Some(state) = state {
                return Ok(state);
            }
            notified.await;
        }
    }

    /// Waits for a newer revision while depending on pending calls from `after`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Conflict`] for a dependency cycle. Other errors are as for
    /// [`state`](Self::state).
    pub async fn wait(&self, after: Revision, tasks: TaskWait) -> Result<(), StoreError> {
        let agent_id = u128::from(self.agent);
        let call = self.call.to_string();
        let pending = self
            .store
            .worker()
            .call(move |worker| {
                let transaction = worker.database.begin_read()?;
                let records = Records(transaction.open_table(records::RECORDS)?);
                let agent = records.agent(agent_id)?;
                let driver = driving_call(&records, &agent, &call)?;
                match u128::from(after).cmp(&agent.revision) {
                    core::cmp::Ordering::Greater => Err(StoreError::InvalidRevision),
                    core::cmp::Ordering::Less => Ok(None),
                    core::cmp::Ordering::Equal => {
                        let changed = worker.listeners.listen(Topic::Agent(agent_id));
                        Ok(Some((changed, driver.is_async())))
                    }
                }
            })
            .await?;
        let Some((changed, is_async)) = pending else {
            return Ok(());
        };
        let foreground = !is_async && !self.store.waits().has_timer(agent_id, &self.call);
        let (_registration, rejected) =
            self.store
                .waits()
                .tasks(agent_id, after.into(), self.call.clone(), tasks, foreground);
        if let Either::Right(_) = future::select(changed, rejected).await {
            return Err(StoreError::Conflict("task wait dependency cycle"));
        }
        Ok(())
    }

    /// Interrupts unresolved tool calls of the agent.
    ///
    /// Resolved calls are ignored. Keys identify operations within the agent and driving call. A
    /// retry never repeats an operation and succeeds even after access closes.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::ScopeClosed`] for new operations once access closes,
    /// [`StoreError::IdempotencyConflict`] when a key is reused with different calls and
    /// [`StoreError::Conflict`] when the calls include the driving call.
    pub async fn interrupt(&self, key: &str, calls: &[ToolCallId]) -> Result<(), StoreError> {
        let agent_id = u128::from(self.agent);
        let call = self.call.to_string();
        let receipt = if self.keys.is_empty() {
            serde_json::to_string(&("tool_calls", agent_id, &call, key))?
        } else {
            serde_json::to_string(&("tool_calls", agent_id, &call, &self.keys, key))?
        };
        let request =
            Request::InterruptToolCalls(agent_id, calls.iter().map(ToString::to_string).collect());
        self.store
            .worker()
            .call(move |worker| {
                let transaction = worker.database.begin_write()?;
                let (interrupt, summary_changed) = {
                    let mut receipts = transaction.open_table(REQUESTS)?;
                    if let Some(previous) = receipts.get(receipt.as_str())? {
                        let previous: Request = serde_json::from_slice(previous.value())?;
                        return if previous == request {
                            Ok(())
                        } else {
                            Err(StoreError::IdempotencyConflict)
                        };
                    }
                    let mut records = Records(transaction.open_table(records::RECORDS)?);
                    driving_call(&records, &records.agent(agent_id)?, &call)?;
                    if let Request::InterruptToolCalls(_, ids) = &request
                        && ids.contains(&call)
                    {
                        return Err(StoreError::Conflict(
                            "the driving call cannot be interrupted",
                        ));
                    }
                    let (agent, _, ancestors, _) =
                        crate::store::apply_agent_request(&mut records, &request)?;
                    let summary_changed = crate::agents::sync_agent(
                        &mut records,
                        &agent,
                        crate::agents::now_millis(),
                    )?;
                    receipts.insert(receipt.as_str(), serde_json::to_vec(&request)?.as_slice())?;
                    (agent.interrupt_intent, (summary_changed, ancestors))
                };
                transaction.commit()?;
                let (summary_changed, ancestors) = summary_changed;
                if summary_changed {
                    worker.listeners.notify(Topic::Agents);
                    worker.listeners.notify(Topic::Snoozes);
                }
                worker.notify_changed(&ancestors);
                worker.listeners.notify(Topic::Agent(agent_id));
                worker.listeners.notify(Topic::AgentScopes);
                worker.notify_wake(agent_id, interrupt);
                Ok(())
            })
            .await
    }
}

/// Reads the state.
///
/// A requested handle that is not pending is left out while an unbound call declares it.
fn read_state(
    records: &ReadRecords,
    agent: &AgentRecord,
    driving_call: &ToolCallRecord,
    task_handles: &[String],
    declared: &BTreeMap<ToolCallId, String>,
) -> Result<ToolCallsState, StoreError> {
    let agent_id = agent.agent.id;

    let mut statuses = BTreeMap::new();
    if !task_handles.is_empty() {
        let context = context(records, agent_id, driving_call)?;
        let held = context
            .iter()
            .filter(|record| unbound(driving_call, record))
            .filter_map(|record| declared.get(&ToolCallId::from(record.call.id.as_str())))
            .collect::<BTreeSet<_>>();
        for task_handle in task_handles {
            let status = task_status(&context, task_handle);
            if matches!(status, TaskStatus::Pending(_)) || !held.contains(task_handle) {
                statuses.insert(task_handle.clone(), status);
            }
        }
    }

    let mut pending_tool_calls = Vec::new();
    for id in records.prefix::<String>(&records::key(records::PENDING_TOOL, agent_id, &[]))? {
        let id = id?;
        if id != driving_call.call.id {
            let record = tool_call(records, agent_id, &id)?.ok_or(StoreError::UnsupportedFormat)?;
            let is_async = record.is_async();
            let call = ToolCall::from(record.call);
            pending_tool_calls.push(PendingToolCall {
                id: call.id,
                tool: call.tool,
                is_async,
            });
        }
    }

    let mut messages = MessageCounts {
        steering: consumed_since(
            agent.consumed_messages.steering,
            driving_call.consumed_messages.steering,
        )?,
        queued: consumed_since(
            agent.consumed_messages.queued,
            driving_call.consumed_messages.queued,
        )?,
    };
    for id in records.prefix::<u128>(&records::key(records::QUEUE, agent_id, &[]))? {
        let key = records::key(records::MESSAGE, agent_id, &id?.to_be_bytes());
        let record = records
            .get::<MessageRecord>(&key)?
            .ok_or(StoreError::UnsupportedFormat)?;
        let message = record.message.ok_or(StoreError::UnsupportedFormat)?;
        let count = match message.mode {
            crate::data::MessageMode::Steer => &mut messages.steering,
            crate::data::MessageMode::Queue => &mut messages.queued,
        };
        *count = count
            .checked_add(1)
            .expect("message count does not overflow");
    }

    Ok(ToolCallsState {
        revision: agent.revision.into(),
        pending_tool_calls,
        task_handles: statuses,
        messages,
    })
}

/// Returns the records of the calls in the driving call's context, in event order.
///
/// The context starts with the pending tool calls of the latest compaction before the driving
/// call's response and ends with that response. It includes the driving call.
fn context(
    records: &ReadRecords,
    agent_id: u128,
    driving_call: &ToolCallRecord,
) -> Result<Vec<ToolCallRecord>, StoreError> {
    let end = driving_call
        .created_at
        .checked_add(1)
        .expect("event cursor does not overflow");
    let events = records.range::<EventRecord>(
        &records::key(records::EVENT, agent_id, &[]),
        &records::key(records::EVENT, agent_id, &end.to_be_bytes()),
    )?;
    let mut calls = Vec::new();
    let mut compaction = None::<data::Compaction>;
    for record in events.rev() {
        let event = record?.event;
        if compaction
            .as_ref()
            .is_some_and(|compaction| compaction.last_event >= event.cursor)
        {
            break;
        }
        match event.payload {
            data::EventPayload::ModelResponse(response) => {
                calls.extend(
                    response
                        .output
                        .into_iter()
                        .rev()
                        .filter_map(|output| match output {
                            data::ModelOutput::ToolCall(call) => Some(call),
                            _ => None,
                        }),
                );
            }
            data::EventPayload::Compaction(value) if compaction.is_none() => {
                compaction = Some(value);
            }
            _ => {}
        }
    }
    if let Some(compaction) = compaction {
        calls.extend(compaction.pending_tool_calls.into_iter().rev());
    }
    calls
        .into_iter()
        .rev()
        .map(|call| tool_call(records, agent_id, &call.id)?.ok_or(StoreError::UnsupportedFormat))
        .collect()
}

/// Resolves a handle among the calls that hold it.
///
/// A completed handle names the call whose result came last.
fn task_status(calls: &[ToolCallRecord], task_handle: &str) -> TaskStatus {
    let calls = calls
        .iter()
        .filter(|record| record.task_handles.contains(task_handle))
        .collect::<Vec<_>>();
    if let Some(record) = calls.iter().find(|record| record.resolved_at.is_none()) {
        return TaskStatus::Pending(record.call.id.clone().into());
    }
    calls
        .iter()
        .max_by_key(|record| record.resolved_at)
        .map_or(TaskStatus::Unknown, |record| {
            TaskStatus::Completed(record.call.id.clone().into())
        })
}

/// Returns whether a call other than the driving call has neither bound a handle nor a result.
fn unbound(driving_call: &ToolCallRecord, record: &ToolCallRecord) -> bool {
    record.call.id != driving_call.call.id
        && record.resolved_at.is_none()
        && record.task_handles.is_empty()
}

fn driving_call<T: redb::ReadableTable<&'static [u8], &'static [u8]>>(
    records: &Records<T>,
    agent: &AgentRecord,
    call: &str,
) -> Result<ToolCallRecord, StoreError> {
    tool_call(records, agent.agent.id, call)?
        .filter(|record| record.resolved_at.is_none() && !agent.interrupts_tool_call(record))
        .ok_or(StoreError::ScopeClosed)
}

fn tool_call<T: redb::ReadableTable<&'static [u8], &'static [u8]>>(
    records: &Records<T>,
    agent_id: u128,
    call: &str,
) -> Result<Option<ToolCallRecord>, StoreError> {
    records.get::<ToolCallRecord>(&records::key(records::TOOL_CALL, agent_id, call.as_bytes()))
}

fn consumed_since(now: u64, before: u64) -> Result<u64, StoreError> {
    now.checked_sub(before).ok_or(StoreError::UnsupportedFormat)
}

impl fleet_core::Error<ToolCallsErrorKind> for StoreError {
    fn kind(&self) -> ToolCallsErrorKind {
        match self {
            Self::ScopeClosed | Self::AgentNotFound => ToolCallsErrorKind::ScopeClosed,
            Self::Conflict(_) | Self::IdempotencyConflict | Self::InvalidRevision => {
                ToolCallsErrorKind::Conflict
            }
            Self::TaskHandleInUse => ToolCallsErrorKind::HandleInUse,
            _ => ToolCallsErrorKind::Other,
        }
    }
}
