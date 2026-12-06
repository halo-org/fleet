use crate::{
    Store, StoreError, Topic, data,
    records::{self, AgentRecord, EventRecord, MessageRecord, Records, Request, ToolCallRecord},
    scope_records::REQUESTS,
    worker::Worker,
};
use fleet_core::{AgentId, ToolCall, ToolCallId};
use fleet_kit::{
    MessageCounts, PendingToolCall, Revision, TaskStatus, ToolCalls, ToolCallsErrorKind,
    ToolCallsState,
};
use redb::{ReadableDatabase as _, ReadableTable as _};
use std::collections::BTreeMap;

/// Access to an agent's own tool calls within a driving tool call.
///
/// Access closes once the driving call is absent, resolved or being interrupted.
#[derive(Clone)]
pub struct ToolCallAccess {
    store: Store,
    agent: AgentId,
    call: ToolCallId,
    keys: Vec<(u64, String)>,
}

type ReadRecords = Records<redb::ReadOnlyTable<&'static [u8], &'static [u8]>>;

impl Store {
    /// Grants access to an agent's own tool calls within a driving tool call.
    #[must_use]
    pub fn tool_call_access(&self, agent: AgentId, call: ToolCallId) -> ToolCallAccess {
        ToolCallAccess {
            store: self.clone(),
            agent,
            call,
            keys: Vec::new(),
        }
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
}

impl ToolCalls for ToolCallAccess {
    type Error = StoreError;

    /// Binds a task handle to the driving call.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::ScopeClosed`] once access closes and
    /// [`StoreError::TaskHandleInUse`] while another unresolved call of the agent holds the handle.
    async fn bind(&self, task_handle: &str) -> Result<(), StoreError> {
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
                let pending = records::key(records::PENDING_TOOL, agent_id, &[]);
                let key = records::key(records::TOOL_CALL, agent_id, call.as_bytes());
                worker.mutate(agent_id, |records, _| {
                    for id in records.prefix::<String>(&pending)? {
                        let other = tool_call(records, agent_id, &id?)?
                            .ok_or(StoreError::UnsupportedFormat)?;
                        if other.task_handles.contains(&task_handle) {
                            return Err(StoreError::TaskHandleInUse);
                        }
                    }
                    let mut record = record;
                    record.task_handles.insert(task_handle);
                    records.put(&key, &record)
                })
            })
            .await
    }

    /// Returns the state once the agent's revision is newer than `after`.
    ///
    /// Without `after`, returns the current state. Reading the state is recorded with the driving
    /// call, which changes the revision the first time.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::ScopeClosed`] once access closes and
    /// [`StoreError::InvalidRevision`] when `after` is newer than the agent's revision.
    async fn state(
        &self,
        after: Option<Revision>,
        task_handles: &[String],
    ) -> Result<ToolCallsState, StoreError> {
        let agent_id = u128::from(self.agent);
        let call = self.call.to_string();
        self.store
            .worker()
            .call({
                let call = call.clone();
                move |worker| record_read(worker, agent_id, &call)
            })
            .await?;
        loop {
            let notified = self.store.listeners().listen(Topic::Agent(agent_id));
            let call = call.clone();
            let task_handles = task_handles.to_vec();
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
                        _ => read_state(&records, &agent, &driving_call, &task_handles).map(Some),
                    }
                })
                .await?;
            if let Some(state) = state {
                return Ok(state);
            }
            notified.await;
        }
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
    async fn interrupt(&self, key: &str, calls: &[ToolCallId]) -> Result<(), StoreError> {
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
                    let (agent, _, ancestors) =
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

/// Records that the driving call has read the state, unless it already has.
fn record_read(worker: &mut Worker, agent_id: u128, call: &str) -> Result<(), StoreError> {
    let mut record = {
        let transaction = worker.database.begin_read()?;
        let records = Records(transaction.open_table(records::RECORDS)?);
        driving_call(&records, &records.agent(agent_id)?, call)?
    };
    if record.read_tool_calls {
        return Ok(());
    }
    let key = records::key(records::TOOL_CALL, agent_id, call.as_bytes());
    worker.mutate(agent_id, |records, _| {
        record.read_tool_calls = true;
        records.put(&key, &record)
    })
}

/// Reads the state.
///
/// A requested handle that no call in the context holds is left out while a call in the context
/// might still bind it. A completed handle is left out while a call in the driving call's response
/// might still bind it.
fn read_state(
    records: &ReadRecords,
    agent: &AgentRecord,
    driving_call: &ToolCallRecord,
    task_handles: &[String],
) -> Result<ToolCallsState, StoreError> {
    let agent_id = agent.agent.id;

    let mut statuses = BTreeMap::new();
    if !task_handles.is_empty() {
        let context = context(records, agent_id, driving_call)?;
        let binding = context
            .iter()
            .filter(|record| may_bind(agent, record))
            .collect::<Vec<_>>();
        for task_handle in task_handles {
            let status = task_status(&context, task_handle);
            let left_out = match status {
                TaskStatus::Unknown => !binding.is_empty(),
                TaskStatus::Pending(_) => false,
                TaskStatus::Completed(_) => binding
                    .iter()
                    .any(|record| record.created_at == driving_call.created_at),
            };
            if !left_out {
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

/// Returns whether a call might still bind a handle.
///
/// A call binds its handles before it reads the state or detaches, and cannot bind once access
/// closes. Only detaches with an event count, since only they change the revision.
fn may_bind(agent: &AgentRecord, record: &ToolCallRecord) -> bool {
    record.resolved_at.is_none()
        && record.task_handles.is_empty()
        && record
            .detach
            .as_ref()
            .is_none_or(|detach| detach.event.is_none())
        && !record.read_tool_calls
        && !agent.interrupts_tool_call(record)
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
