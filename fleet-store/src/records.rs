use crate::{StoreError, data, skill_records::SkillPrecondition};
use redb::{ReadableTable, Table, TableDefinition};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest as _, Sha256};
use std::collections::BTreeSet;

pub const RECORDS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("records");
pub const AGENT: u8 = 1;
pub const EVENT: u8 = 2;
pub const MESSAGE: u8 = 3;
pub const QUEUE: u8 = 4;
pub const TOOL_CALL: u8 = 5;
pub const PENDING_TOOL: u8 = 6;
pub const TURN_END: u8 = 7;
pub const READY: u8 = 8;
pub const CHANGE: u8 = 9;
pub const REQUEST: u8 = 10;
pub const ACTIVITY: u8 = 11;
pub const RESOURCE_CHANGE: u8 = 12;
/// The fingerprint of a request receipt removed with its agent.
pub const FINGERPRINT: u8 = 22;
/// A request receipt, keyed by the agent it applies to.
pub const AGENT_REQUEST: u8 = 24;
pub const STASH: u8 = 44;
pub const STASH_POSITION: u8 = 45;

pub struct Records<T>(pub T);

#[derive(Serialize, Deserialize)]
pub struct AgentRecord {
    pub agent: data::Agent,
    pub latest_event: Option<u128>,
    pub parked_at: Option<u128>,
    pub interrupt_intent: bool,
    #[serde(default = "legacy_interrupt_includes_async_tool_calls")]
    pub interrupt_includes_async_tool_calls: bool,
    #[serde(default)]
    pub tool_call_interrupt_intents: BTreeSet<String>,
    /// The suspended tool calls, absent in earlier records.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub suspended_tool_calls: BTreeSet<String>,
    pub revision: u128,
    #[serde(default = "initial_metadata_revision")]
    pub metadata_revision: u128,
    pub activity_revision: u128,
    pub turn_active: bool,
    pub next_position: u128,
    pub pending_messages: u64,
    #[serde(default)]
    pub consumed_messages: MessageCounts,
    pub pending_tool_calls: u64,
    pub synchronous_tool_calls: u64,
    #[serde(default)]
    pub stalled: Option<data::StallReason>,
    #[serde(default)]
    pub stalled_until: Option<u64>,
    #[serde(default)]
    pub stall_token: u128,
    #[serde(default)]
    pub stalled_descendants: u64,
}

/// Message counts by mode.
#[derive(Clone, Copy, Default, Serialize, Deserialize)]
pub struct MessageCounts {
    pub steering: u64,
    pub queued: u64,
}

/// The state reported as an agent's activity.
#[derive(PartialEq, Eq)]
pub struct Activity {
    pub turn_active: bool,
    pub interrupt_pending: bool,
    pub interrupt_includes_async_tool_calls: bool,
    pub stalled: Option<data::StallReason>,
    pub stalled_until: Option<u64>,
    pub stalled_descendants: u64,
}

pub const fn initial_metadata_revision() -> u128 {
    1
}

pub const fn legacy_interrupt_includes_async_tool_calls() -> bool {
    true
}

#[derive(Serialize, Deserialize)]
pub struct EventRecord {
    pub event: data::Event,
    pub revision: u128,
    /// When the store appended the event in Unix milliseconds, not when it was produced. Absent in
    /// earlier records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub appended_at: Option<u64>,
}

#[derive(Serialize, Deserialize)]
pub struct MessageRecord {
    pub id: u128,
    pub message: Option<data::Message>,
    /// The driving call after the message leaves the queue. Absent in earlier records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender: Option<String>,
    pub position: u128,
    pub input_cursor: Option<u128>,
    #[serde(default)]
    pub deleted: bool,
    pub revision: u128,
}

impl MessageRecord {
    /// Removes the pending message, keeping its sender for consumption waits.
    pub fn take_message(&mut self) -> data::Message {
        let message = self.message.take().expect("message is pending");
        if let data::MessageOrigin::ToolCall(call) = &message.origin {
            self.sender = Some(call.clone());
        }
        message
    }
}

#[derive(Serialize, Deserialize)]
pub struct StashRecord {
    pub id: u128,
    pub position: u128,
    /// Absent once deleted or sent.
    pub content: Option<Vec<data::ContentBlock>>,
    pub revision: u128,
}

#[derive(Serialize, Deserialize)]
pub struct ToolCallRecord {
    pub call: data::ToolCall,
    pub created_at: u128,
    pub resolved_at: Option<u128>,
    pub prepared: bool,
    pub revision: u128,
    #[serde(default)]
    pub consumed_messages: MessageCounts,
    /// The call's first detach, absent in earlier records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detach: Option<ToolCallDetach>,
    /// The task handles bound to the call.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub task_handles: BTreeSet<String>,
    /// The call's latest timed suspension, absent in earlier records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suspension: Option<ToolCallSuspension>,
}

/// A tool call's first detach.
#[derive(Serialize, Deserialize)]
pub struct ToolCallDetach {
    /// The cursor of its event, absent for an async call.
    pub event: Option<u128>,
}

/// A tool call's latest timed suspension.
#[derive(Serialize, Deserialize)]
pub struct ToolCallSuspension {
    pub until: u64,
}

#[derive(Serialize, Deserialize)]
pub struct Change {
    pub revision: u128,
    pub kind: u8,
    pub suffix: Vec<u8>,
}

#[derive(PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    CreateAgent(data::Agent, Option<data::Message>),
    SendMessage(u128, data::Message),
    ChangeMessage {
        id: u128,
        message: u128,
        change: MessageChange,
    },
    ChangeStash {
        id: u128,
        message: u128,
        change: StashEdit,
    },
    SendStashed {
        id: u128,
        source: u128,
        destination: u128,
        mode: data::MessageMode,
    },
    InterruptAgent(
        u128,
        Option<data::Message>,
        #[serde(default = "legacy_interrupt_includes_async_tool_calls")] bool,
    ),
    InterruptToolCalls(u128, Vec<String>),
    ResumeAgent(u128),
    ResumeSubtree(u128),
    SetTitle {
        id: u128,
        expected: u128,
        title: Option<String>,
    },
    SetPinned {
        id: u128,
        expected: u128,
        pinned: bool,
    },
    SetInbox {
        id: u128,
        expected: u128,
        inbox: u8,
        until: Option<u64>,
    },
    PutRole {
        expected: Option<u128>,
        role: data::Role,
    },
    DeleteRole {
        name: String,
        expected: u128,
    },
    PutSkillFile {
        name: String,
        path: String,
        precondition: SkillPrecondition,
        digest: [u8; 32],
    },
    DeleteSkillFile {
        name: String,
        path: String,
        expected: Option<u128>,
    },
    DeleteSkill {
        name: String,
        expected: u128,
    },
}

/// A change to a pending message.
#[derive(PartialEq, Eq, Serialize, Deserialize)]
pub enum MessageChange {
    /// Replaces its content.
    Edit(Vec<data::ContentBlock>),
    /// Withdraws it.
    Withdraw,
    /// Moves it before another pending message, or to the end of the queue.
    Move(Option<u128>),
    /// Withdraws it into the stash with a new ID.
    Stash(u128),
}

#[derive(PartialEq, Eq, Serialize, Deserialize)]
pub enum StashEdit {
    Save(Vec<data::ContentBlock>),
    Edit(Vec<data::ContentBlock>),
    Delete,
}

impl Request {
    /// Returns a fingerprint that identifies the request without its contents.
    pub fn fingerprint(&self) -> Result<[u8; 32], StoreError> {
        Ok(Sha256::digest(serde_json::to_vec(self)?).into())
    }

    /// Returns the agent the request applies to.
    pub const fn agent(&self) -> Option<u128> {
        match self {
            Self::CreateAgent(agent, _) => Some(agent.id),
            Self::SendMessage(id, _)
            | Self::ChangeMessage { id, .. }
            | Self::ChangeStash { id, .. }
            | Self::SendStashed { id, .. }
            | Self::InterruptAgent(id, ..)
            | Self::InterruptToolCalls(id, _)
            | Self::ResumeAgent(id)
            | Self::ResumeSubtree(id)
            | Self::SetTitle { id, .. }
            | Self::SetPinned { id, .. }
            | Self::SetInbox { id, .. } => Some(*id),
            Self::PutRole { .. }
            | Self::DeleteRole { .. }
            | Self::PutSkillFile { .. }
            | Self::DeleteSkillFile { .. }
            | Self::DeleteSkill { .. } => None,
        }
    }
}

impl<T: ReadableTable<&'static [u8], &'static [u8]>> Records<T> {
    pub fn get<V: DeserializeOwned>(&self, key: &[u8]) -> Result<Option<V>, StoreError> {
        self.0
            .get(key)?
            .map(|value| serde_json::from_slice(value.value()).map_err(Into::into))
            .transpose()
    }

    pub fn range<'a, V: DeserializeOwned + 'a>(
        &'a self,
        start: &[u8],
        end: &[u8],
    ) -> Result<
        impl DoubleEndedIterator<Item = Result<V, StoreError>> + 'a + use<'a, T, V>,
        StoreError,
    > {
        Ok(self.0.range(start..end)?.map(|entry| {
            let (_, value) = entry?;
            Ok(serde_json::from_slice(value.value())?)
        }))
    }

    pub fn prefix<'a, V: DeserializeOwned + 'a>(
        &'a self,
        prefix: &[u8],
    ) -> Result<
        impl DoubleEndedIterator<Item = Result<V, StoreError>> + 'a + use<'a, T, V>,
        StoreError,
    > {
        self.range(prefix, &prefix_end(prefix))
    }

    pub fn agent(&self, id: u128) -> Result<AgentRecord, StoreError> {
        self.get(&key(AGENT, id, &[]))?
            .ok_or(StoreError::AgentNotFound)
    }

    /// Loads an agent at its next revision for a write.
    pub fn agent_for_update(&self, id: u128) -> Result<AgentRecord, StoreError> {
        let mut agent = self.agent(id)?;
        agent.revision = agent
            .revision
            .checked_add(1)
            .expect("revisions do not overflow");
        Ok(agent)
    }

    /// Returns whether a client request was applied with the idempotency key.
    ///
    /// Fails with [`StoreError::IdempotencyConflict`] if the key was used for another request.
    pub fn applied(&self, idempotency_key: &str, request: &Request) -> Result<bool, StoreError> {
        let applied = if let Some(previous) =
            self.get::<Request>(&key(REQUEST, 0, idempotency_key.as_bytes()))?
        {
            previous == *request
        } else if let Some(previous) =
            self.get::<[u8; 32]>(&key(FINGERPRINT, 0, idempotency_key.as_bytes()))?
        {
            previous == request.fingerprint()?
        } else {
            return Ok(false);
        };
        if applied {
            Ok(true)
        } else {
            Err(StoreError::IdempotencyConflict)
        }
    }
}

impl Records<Table<'_, &'static [u8], &'static [u8]>> {
    /// Binds a new handle, exclusive among the agent's unresolved calls.
    #[cfg(any(feature = "subagents", feature = "tool-calls"))]
    pub fn bind_task(
        &mut self,
        agent: u128,
        mut call: ToolCallRecord,
        handle: String,
    ) -> Result<(), StoreError> {
        for id in self.prefix::<String>(&key(PENDING_TOOL, agent, &[]))? {
            let other = self
                .get::<ToolCallRecord>(&key(TOOL_CALL, agent, id?.as_bytes()))?
                .ok_or(StoreError::UnsupportedFormat)?;
            if other.task_handles.contains(&handle) {
                return Err(StoreError::TaskHandleInUse);
            }
        }
        call.task_handles.insert(handle);
        self.put(&key(TOOL_CALL, agent, call.call.id.as_bytes()), &call)
    }

    /// Stores a client request receipt and indexes it by the agent it applies to.
    pub fn put_request(
        &mut self,
        idempotency_key: &str,
        request: &Request,
    ) -> Result<(), StoreError> {
        self.put(&key(REQUEST, 0, idempotency_key.as_bytes()), request)?;
        if let Some(agent) = request.agent() {
            self.put(&key(AGENT_REQUEST, agent, idempotency_key.as_bytes()), &())?;
        }
        Ok(())
    }

    /// Indexes client request receipts stored before format 6 by their agents.
    pub fn index_requests(&mut self) -> Result<(), StoreError> {
        let prefix = key(REQUEST, 0, &[]);
        let mut receipts = Vec::new();
        for entry in self
            .0
            .range(prefix.as_slice()..prefix_end(&prefix).as_slice())?
        {
            let (key, value) = entry?;
            if let Some(agent) = serde_json::from_slice::<Request>(value.value())?.agent() {
                let idempotency_key = key.value().strip_prefix(prefix.as_slice());
                let idempotency_key = idempotency_key.expect("key has the prefix").to_vec();
                receipts.push((agent, idempotency_key));
            }
        }
        for (agent, idempotency_key) in receipts {
            self.put(&key(AGENT_REQUEST, agent, &idempotency_key), &())?;
        }
        Ok(())
    }

    /// Message IDs stay reserved after consumption, withdrawal or deletion from the stash.
    pub fn check_message_id(&self, agent: u128, id: u128) -> Result<(), StoreError> {
        for kind in [MESSAGE, STASH] {
            if self
                .0
                .get(key(kind, agent, &id.to_be_bytes()).as_slice())?
                .is_some()
            {
                return Err(StoreError::Conflict("message ID already exists"));
            }
        }
        Ok(())
    }

    pub fn push_message(
        &mut self,
        agent: &mut AgentRecord,
        message: &data::Message,
    ) -> Result<(), StoreError> {
        let id = agent.agent.id;
        self.check_message_id(id, message.id)?;
        let message_key = key(MESSAGE, id, &message.id.to_be_bytes());
        if let data::MessageOrigin::ToolCall(call) = &message.origin
            && self
                .get::<ToolCallRecord>(&key(TOOL_CALL, id, call.as_bytes()))?
                .is_some_and(|call| call.resolved_at.is_some())
        {
            return Err(StoreError::Conflict("tool call is already resolved"));
        }
        crate::blob_records::attach(self, id, &message.content)?;
        let before = crate::messages::arrival(self, id, message)?;
        let position = crate::messages::place(self, agent, message.id, before)?;
        agent.pending_messages = agent
            .pending_messages
            .checked_add(1)
            .expect("message count does not overflow");
        self.put(
            &message_key,
            &MessageRecord {
                id: message.id,
                message: Some(message.clone()),
                sender: None,
                position,
                input_cursor: None,
                deleted: false,
                revision: agent.revision,
            },
        )?;
        self.change(id, MESSAGE, &message.id.to_be_bytes(), None, agent.revision)?;
        Ok(())
    }

    pub fn put<V: Serialize>(&mut self, key: &[u8], value: &V) -> Result<(), StoreError> {
        self.0.insert(key, serde_json::to_vec(value)?.as_slice())?;
        Ok(())
    }

    pub fn remove(&mut self, key: &[u8]) -> Result<(), StoreError> {
        self.0.remove(key)?;
        Ok(())
    }

    pub fn change(
        &mut self,
        agent_id: u128,
        kind: u8,
        suffix: &[u8],
        previous: Option<u128>,
        revision: u128,
    ) -> Result<(), StoreError> {
        let change_keys = |revision: u128| {
            [
                key(
                    CHANGE,
                    agent_id,
                    &[revision.to_be_bytes().as_slice(), &[kind], suffix].concat(),
                ),
                key(
                    RESOURCE_CHANGE,
                    agent_id,
                    &[&[kind], revision.to_be_bytes().as_slice(), suffix].concat(),
                ),
            ]
        };
        if let Some(previous) = previous {
            for key in change_keys(previous) {
                self.remove(&key)?;
            }
        }
        let change = Change {
            revision,
            kind,
            suffix: suffix.to_vec(),
        };
        for key in change_keys(revision) {
            self.put(&key, &change)?;
        }
        Ok(())
    }

    /// Commits a metadata-only edit within the caller's transaction.
    pub fn update_metadata(
        &mut self,
        agent: &mut AgentRecord,
        metadata: data::Agent,
    ) -> Result<bool, StoreError> {
        if metadata.id != agent.agent.id {
            return Err(StoreError::Conflict("agent ID cannot change"));
        }
        if metadata == agent.agent {
            return Ok(false);
        }
        agent.revision = agent
            .revision
            .checked_add(1)
            .expect("revisions do not overflow");
        self.change(
            agent.agent.id,
            AGENT,
            &[],
            Some(agent.metadata_revision),
            agent.revision,
        )?;
        agent.metadata_revision = agent.revision;
        agent.agent = metadata;
        self.save_agent(agent)?;
        Ok(true)
    }

    /// Records an activity change if the agent's activity differs from `previous`.
    pub fn update_activity(
        &mut self,
        agent: &mut AgentRecord,
        previous: &Activity,
    ) -> Result<(), StoreError> {
        if agent.activity() != *previous {
            self.change(
                agent.agent.id,
                ACTIVITY,
                &[],
                Some(agent.activity_revision),
                agent.revision,
            )?;
            agent.activity_revision = agent.revision;
        }
        Ok(())
    }

    pub fn save_agent(&mut self, agent: &AgentRecord) -> Result<(), StoreError> {
        let id = agent.agent.id;
        self.put(&key(AGENT, id, &[]), agent)?;
        let ready = agent.stalled.is_none()
            && (agent.latest_event != agent.parked_at
                || agent.interrupt_intent
                || agent.pending_messages != 0
                || agent.pending_tool_calls != 0);
        if ready {
            self.put(&key(READY, id, &[]), &(id, agent.interrupt_intent))?;
        } else {
            self.remove(&key(READY, id, &[]))?;
        }
        Ok(())
    }

    pub fn append_event(
        &mut self,
        agent: &mut AgentRecord,
        payload: data::EventPayload,
    ) -> Result<u128, StoreError> {
        crate::blob_records::record_event(self, agent.agent.id, &payload)?;
        let cursor = agent.latest_event.map_or(0, |cursor| {
            cursor
                .checked_add(1)
                .expect("event cursors do not overflow")
        });
        match &payload {
            data::EventPayload::Input(_, blocks, data::MessageOrigin::Client) => {
                crate::message_index::append_input(self, agent.agent.id, cursor, blocks)?;
                agent.turn_active = true;
            }
            data::EventPayload::ModelResponse(response) => {
                let output = response
                    .output
                    .iter()
                    .filter(|block| !matches!(block, data::ModelOutput::Opaque(_)))
                    .map(|block| match block {
                        data::ModelOutput::Text(text) => Some(text.as_str()),
                        _ => None,
                    });
                crate::message_index::append_response(self, agent.agent.id, cursor, output)?;
                agent.turn_active = true;
            }
            data::EventPayload::Input(..)
            | data::EventPayload::ToolCallDetached(..)
            | data::EventPayload::ToolResult(_) => agent.turn_active = true,
            data::EventPayload::TurnEnd(turn_end) => {
                agent.turn_active = false;
                self.put(
                    &key(TURN_END, agent.agent.id, &cursor.to_be_bytes()),
                    &(cursor, turn_end),
                )?;
            }
            data::EventPayload::Compaction(_) => {}
        }
        self.put(
            &key(EVENT, agent.agent.id, &cursor.to_be_bytes()),
            &EventRecord {
                event: data::Event { cursor, payload },
                revision: agent.revision,
                appended_at: Some(crate::agents::now_millis()),
            },
        )?;
        self.change(
            agent.agent.id,
            EVENT,
            &cursor.to_be_bytes(),
            None,
            agent.revision,
        )?;
        agent.latest_event = Some(cursor);
        Ok(cursor)
    }
}

impl AgentRecord {
    pub fn new(agent: data::Agent) -> Self {
        Self {
            agent,
            latest_event: None,
            parked_at: None,
            interrupt_intent: false,
            interrupt_includes_async_tool_calls: false,
            tool_call_interrupt_intents: BTreeSet::new(),
            suspended_tool_calls: BTreeSet::new(),
            revision: 1,
            metadata_revision: initial_metadata_revision(),
            activity_revision: 1,
            turn_active: false,
            next_position: 0,
            pending_messages: 0,
            consumed_messages: MessageCounts::default(),
            pending_tool_calls: 0,
            synchronous_tool_calls: 0,
            stalled: None,
            stalled_until: None,
            stall_token: 0,
            stalled_descendants: 0,
        }
    }

    /// Returns whether a pending interrupt covers the tool call.
    #[cfg(any(feature = "subagents", feature = "tool-calls", feature = "tool-access"))]
    pub fn interrupts_tool_call(&self, call: &ToolCallRecord) -> bool {
        self.tool_call_interrupt_intents.contains(&call.call.id)
            || (self.interrupt_intent
                && (self.interrupt_includes_async_tool_calls || !call.is_async()))
    }

    /// Returns whether the agent has no turn, interruption, input or tool call in progress.
    #[cfg(feature = "queries")]
    pub const fn idle(&self) -> bool {
        !self.turn_active
            && !self.interrupt_intent
            && self.pending_messages == 0
            && self.pending_tool_calls == 0
    }

    pub fn activity(&self) -> Activity {
        Activity {
            turn_active: self.turn_active,
            interrupt_pending: self.interrupt_intent,
            interrupt_includes_async_tool_calls: self.interrupt_intent
                && self.interrupt_includes_async_tool_calls,
            stalled: self.stalled.clone(),
            stalled_until: self.stalled_until,
            stalled_descendants: self.stalled_descendants,
        }
    }

    pub fn check_model_input(&self, expected: u128) -> Result<(), StoreError> {
        self.check_latest_event(Some(expected))?;
        if self.parked_at == self.latest_event {
            return Err(StoreError::Conflict("agent is parked at the input cursor"));
        }
        if self.synchronous_tool_calls != 0 {
            return Err(StoreError::Conflict(
                "agent has unresolved synchronous tool calls",
            ));
        }
        Ok(())
    }

    pub fn check_latest_event(&self, expected: Option<u128>) -> Result<(), StoreError> {
        if self.latest_event != expected {
            return Err(StoreError::Conflict("latest event does not match"));
        }
        Ok(())
    }
}

impl ToolCallRecord {
    /// Returns whether the agent can continue before the call completes.
    pub const fn is_async(&self) -> bool {
        self.call.is_async || self.detach.is_some()
    }

    /// Returns whether the call was async at the event cursor.
    pub fn is_async_at(&self, cursor: u128) -> bool {
        self.call.is_async
            || self
                .detach
                .as_ref()
                .and_then(|detach| detach.event)
                .is_some_and(|event| event <= cursor)
    }
}

pub fn key(kind: u8, agent_id: u128, suffix: &[u8]) -> Vec<u8> {
    [&[kind], agent_id.to_be_bytes().as_slice(), suffix].concat()
}

pub fn prefix_end(prefix: &[u8]) -> Vec<u8> {
    let length = prefix
        .iter()
        .rposition(|byte| *byte != u8::MAX)
        .expect("record prefix has a successor");
    let mut end = prefix
        .iter()
        .take(length.checked_add(1).expect("prefix length fits usize"))
        .copied()
        .collect::<Vec<_>>();
    let last = end.last_mut().expect("prefix is not empty");
    *last = last.checked_add(1).expect("prefix has a successor");
    end
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Store;
    use fleet_core::{
        Agent, ClientStore as _, Configured, Event, EventPayload, JsonObject, RuntimeStore as _,
        TurnEnd,
    };
    use futures_util::TryStreamExt as _;
    use redb::ReadableDatabase as _;
    use serde_json::json;

    async fn store_with_agent() -> Store {
        let store = Store::memory().unwrap();
        let agent = Agent {
            id: 1.into(),
            role: Configured {
                name: "assistant".into(),
                config: JsonObject::new(),
            },
            extensions: JsonObject::new(),
        };
        store.create_agent("create", &agent, None).await.unwrap();
        store
    }

    async fn stored_format(store: &Store) -> Option<u32> {
        store
            .worker()
            .call(|worker| {
                let transaction = worker.database.begin_read()?;
                Records(transaction.open_table(RECORDS)?).get::<u32>(&[])
            })
            .await
            .unwrap()
    }

    #[test]
    fn opening_marks_format_6_databases_as_format_20() {
        let path =
            std::env::temp_dir().join(format!("fleet-records-format-{}.redb", std::process::id()));
        let formats = futures_executor::block_on(async {
            let created = {
                let store = Store::open(&path).unwrap();
                store
                    .worker()
                    .call(|worker| {
                        let transaction = worker.database.begin_write()?;
                        Records(transaction.open_table(RECORDS)?).put(&[], &6_u32)?;
                        transaction.commit()?;
                        Ok(())
                    })
                    .await
                    .unwrap();
                stored_format(&store).await
            };
            let reopened = stored_format(&Store::open(&path).unwrap()).await;
            (created, reopened)
        });

        std::fs::remove_file(path).unwrap();
        assert_eq!(formats, (Some(6), Some(20)));
    }

    #[test]
    fn migration_keeps_the_latest_pending_checkpoint() {
        use crate::tool_access_records as access;
        use redb::ReadableTable as _;

        futures_executor::block_on(async {
            let store = store_with_agent().await;
            store
                .worker()
                .call(|worker| {
                    let transaction = worker.database.begin_write()?;
                    let mut records = Records(transaction.open_table(RECORDS)?);
                    let call = key(TOOL_CALL, 1, b"call");
                    records.put(&key(PENDING_TOOL, 1, b"call"), &"call")?;
                    let pending = json!({
                        "call": { "id": "call", "tool": "test", "is_async": false, "input": {} },
                        "prepared": true, "revision": 1, "created_at": 1,
                        "detach": { "event": 2, "resume": "started" },
                        "suspension": { "until": 42, "resume": "waiting" },
                    });
                    records.put(&call, &pending)?;

                    access::migrate_checkpoints(&mut records)?;

                    let state = access::key(1, &json!(["call", []]))?;
                    let stored = records.0.get(state.as_slice())?.unwrap();
                    let (_, bytes) = access::checkpoint(stored.value())?;
                    assert_eq!(bytes, b"waiting");
                    let migrated = records.get::<serde_json::Value>(&call)?.unwrap();
                    assert_eq!(migrated["detach"], json!({ "event": 2 }));
                    assert_eq!(migrated["suspension"], json!({ "until": 42 }));
                    Ok(())
                })
                .await
                .unwrap();
        });
    }

    #[test]
    fn events_record_when_they_were_appended() {
        let usage = data::ModelUsage {
            input: 1,
            output: 1,
            cache_read: 0,
            cache_write: 0,
            context: None,
        };
        let output = data::ToolOutput {
            content: Vec::new(),
            structured_content: None,
            is_error: false,
        };
        let payloads = vec![
            data::EventPayload::Input(1, Vec::new(), data::MessageOrigin::Client),
            data::EventPayload::ModelResponse(data::ModelResponse {
                output: Vec::new(),
                usage: usage.clone(),
                provenance: data::ModelProvenance {
                    provider_id: "test".into(),
                    model_id: "test".into(),
                },
                continuation_token: None,
            }),
            data::EventPayload::ToolCallDetached(
                "call".into(),
                data::ToolDetach {
                    output: output.clone(),
                },
            ),
            data::EventPayload::ToolResult(data::ToolResult {
                call_id: "call".into(),
                output,
            }),
            data::EventPayload::Compaction(data::Compaction {
                last_event: 3,
                input: Vec::new(),
                pending_tool_calls: Vec::new(),
                usage,
            }),
            data::EventPayload::TurnEnd(data::TurnEnd::Completed),
        ];

        let (before, times, after) = futures_executor::block_on(async {
            let store = store_with_agent().await;
            let before = crate::agents::now_millis();
            let times = store
                .worker()
                .call(move |worker| {
                    let transaction = worker.database.begin_write()?;
                    {
                        let mut records = Records(transaction.open_table(RECORDS)?);
                        let mut agent = records.agent(1)?;
                        for payload in payloads {
                            records.append_event(&mut agent, payload)?;
                        }
                        records.save_agent(&agent)?;
                    }
                    transaction.commit()?;
                    let transaction = worker.database.begin_read()?;
                    Records(transaction.open_table(RECORDS)?)
                        .prefix::<EventRecord>(&key(EVENT, 1, &[]))?
                        .map(|record| record.map(|record| record.appended_at))
                        .collect::<Result<Vec<_>, _>>()
                })
                .await
                .unwrap();
            (before, times, crate::agents::now_millis())
        });

        assert_eq!(times.len(), 6);
        assert!(
            times
                .iter()
                .all(|time| time.is_some_and(|time| (before..=after).contains(&time)))
        );
    }

    #[test]
    fn historical_tool_requested_events_still_load() {
        let record: EventRecord = serde_json::from_value(json!({
            "event": { "cursor": 3, "payload": { "TurnEnd": "ToolRequested" } },
            "revision": 6,
        }))
        .unwrap();
        let event = Event::from(record.event);
        assert_eq!(event.payload, EventPayload::TurnEnd(TurnEnd::ToolRequested));
    }

    #[test]
    fn events_stored_without_a_time_still_load() {
        let stored = json!({
            "event": {
                "cursor": 0,
                "payload": {
                    "TurnEnd": "Completed",
                },
            },
            "revision": 1,
        });

        let record = serde_json::from_value::<EventRecord>(stored.clone()).unwrap();
        let events = futures_executor::block_on(async {
            let store = store_with_agent().await;
            let legacy = stored.clone();
            store
                .worker()
                .call(move |worker| {
                    let transaction = worker.database.begin_write()?;
                    {
                        let mut records = Records(transaction.open_table(RECORDS)?);
                        let mut agent = records.agent(1)?;
                        records.put(&key(EVENT, 1, &0_u128.to_be_bytes()), &legacy)?;
                        agent.latest_event = Some(0);
                        records.save_agent(&agent)?;
                    }
                    transaction.commit()?;
                    Ok(())
                })
                .await
                .unwrap();
            store
                .events(1.into(), 0.into(), None)
                .try_collect::<Vec<_>>()
                .await
                .unwrap()
        });

        assert_eq!(record.appended_at, None);
        assert_eq!(serde_json::to_value(record).unwrap(), stored);
        assert_eq!(
            events,
            [Event {
                cursor: 0.into(),
                payload: EventPayload::TurnEnd(TurnEnd::Completed),
            }]
        );
    }

    #[test]
    fn tool_calls_store_a_detach_only_once_detached() {
        let stored = json!({
            "call": {
                "id": "call",
                "tool": "read",
                "is_async": false,
                "input": {},
            },
            "created_at": 1,
            "resolved_at": null,
            "prepared": true,
            "revision": 2,
            "consumed_messages": {
                "steering": 0,
                "queued": 0,
            },
        });
        let mut detached = stored.clone();
        detached["detach"] = json!({
            "event": 3,
        });

        let record = serde_json::from_value::<ToolCallRecord>(stored.clone()).unwrap();
        let detached_record = serde_json::from_value::<ToolCallRecord>(detached.clone()).unwrap();

        assert!(!record.is_async());
        assert!(detached_record.is_async());
        assert!(!detached_record.is_async_at(2));
        assert!(detached_record.is_async_at(3));
        assert_eq!(serde_json::to_value(record).unwrap(), stored);
        assert_eq!(serde_json::to_value(detached_record).unwrap(), detached);
    }

    #[test]
    fn tool_calls_that_recorded_reading_tool_calls_still_load() {
        let stored = json!({
            "call": {
                "id": "call",
                "tool": "read",
                "is_async": false,
                "input": {},
            },
            "created_at": 1,
            "resolved_at": null,
            "prepared": true,
            "revision": 2,
            "task_handles": ["tests"],
            "read_tool_calls": true,
        });

        let record = serde_json::from_value::<ToolCallRecord>(stored).unwrap();

        assert_eq!(record.task_handles, BTreeSet::from(["tests".into()]));
    }
}
