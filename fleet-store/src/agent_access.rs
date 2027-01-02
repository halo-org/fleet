mod tasks;

pub use self::tasks::{AgentDelivery, AgentTaskAccess};

use crate::{
    Store, StoreError, Topic, data,
    listeners::Notified,
    records::{self, AgentRecord, MessageChange, Records, Request, ToolCallRecord},
    scope_records::{REQUESTS, SCOPES},
};
use fleet_core::{
    Agent, AgentId, Configured, ContentBlock, Event, JsonObject, Message, MessageId, MessageMode,
    MessageOrigin, RoleName, ToolCallId,
};
use fleet_kit::{
    AgentParent, Agents, AgentsErrorKind, EventQuery, EventRecord, Extension as _, Queries as _,
    TurnEndEvent,
};
use futures_util::future;
use redb::{ReadableDatabase as _, ReadableTable as _};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeMap, BTreeSet};

/// Agent access scoped to a caller and, optionally, its driving tool call.
#[derive(Clone)]
pub struct AgentAccess {
    store: Store,
    agent: AgentId,
    call: Option<ToolCallId>,
    keys: Vec<(u64, String)>,
}

#[derive(Serialize, Deserialize)]
struct Scope {
    agent: u128,
    call: String,
    closing: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    grant: Option<String>,
}

/// A change the driving call makes to the messages it sends the caller.
enum OwnMessage {
    Send(data::Message),
    Edit(u128, Vec<data::ContentBlock>),
    Withdraw(u128),
}

/// The driving call's state and the agents that keep its scope open.
#[derive(Default)]
pub struct OpenScope {
    agents: BTreeSet<u128>,
    revision: u128,
    is_async: bool,
}

enum Consumption {
    Pending(Vec<Notified>, OpenScope),
    Consumed,
    Withdrawn,
}

pub(crate) fn check_alias(role: &fleet_core::Role, alias: &str) -> Result<(), StoreError> {
    let key = fleet_core::ToolAlias::from(alias);
    if role.tools.contains_key(&key)
        || role.toolkits.contains_key(&alias.into())
        || role.parameters.values().any(
            |p| matches!(&p.target, fleet_core::RoleParameterTarget::Tool(name, _) if *name == key),
        )
    {
        return Err(StoreError::AgentDenied);
    }
    Ok(())
}

impl Store {
    /// Scratch: read the grant only while the child and all driving calls are live.
    pub async fn live_grant(&self, child: AgentId) -> Result<Option<String>, StoreError> {
        self.worker()
            .call(move |worker| {
                let tx = worker.database.begin_read()?;
                let scopes = tx.open_table(SCOPES)?;
                let Some(row) = scopes.get(u128::from(child))? else {
                    return Ok(None);
                };
                let scope: Scope = serde_json::from_slice(row.value())?;
                if scope.closing || scope.grant.is_none() {
                    return Ok(None);
                }
                let records = Records(tx.open_table(records::RECORDS)?);
                if open_scope(&records, &scopes, scope.agent, &scope.call)?.is_none() {
                    return Ok(None);
                }
                Ok(scope.grant)
            })
            .await
    }

    /// Grants metadata access to an agent and its ancestors and descendants.
    #[must_use]
    pub fn agent_access(&self, agent: AgentId) -> AgentAccess {
        AgentAccess {
            store: self.clone(),
            agent,
            call: None,
            keys: Vec::new(),
        }
    }

    /// Subscribes to changes relevant to scoped agent execution.
    pub fn agent_scopes_changed(&self) -> impl Future<Output = ()> + Send {
        self.listeners().listen(Topic::AgentScopes)
    }

    /// Stops execution whose driving call has ended. Returns the number still closing.
    ///
    /// Run after changes and on startup. Pending input is withdrawn before interruption. A scope
    /// remains closed until its agent settles, which ends the agent and schedules the release of
    /// its workspace.
    ///
    /// # Errors
    ///
    /// Returns an error if the scope records cannot be read or updated.
    pub async fn reconcile_agent_scopes(&self) -> Result<u64, StoreError> {
        self.worker()
            .call(|worker| {
                let transaction = worker.database.begin_write()?;
                let mut changes = ScopeChanges::default();
                {
                    let mut records = Records(transaction.open_table(records::RECORDS)?);
                    let mut scopes = transaction.open_table(SCOPES)?;
                    for (id, scope) in closing_scopes(&records, &scopes)? {
                        changes.close(&mut records, &mut scopes, id, scope)?;
                    }
                }
                transaction.commit()?;
                let remaining = changes.remaining;
                changes.notify(worker);
                Ok(remaining)
            })
            .await
    }
}

#[derive(Default)]
struct ScopeChanges {
    changed: Vec<(u128, bool)>,
    ancestors: Vec<u128>,
    summaries: bool,
    released: Vec<u128>,
    remaining: u64,
}

impl ScopeChanges {
    fn close(
        &mut self,
        records: &mut Records<redb::Table<'_, &'static [u8], &'static [u8]>>,
        scopes: &mut redb::Table<'_, u128, &'static [u8]>,
        id: u128,
        mut scope: Scope,
    ) -> Result<(), StoreError> {
        let closed = !core::mem::replace(&mut scope.closing, true);
        let mut agent = records.agent(id)?;
        let interrupt = !(agent.interrupt_intent && agent.interrupt_includes_async_tool_calls)
            && (agent.turn_active || agent.pending_tool_calls != 0);
        if interrupt || closed || agent.pending_messages != 0 {
            let activity = agent.activity();
            agent.revision = agent
                .revision
                .checked_add(1)
                .expect("revisions do not overflow");
            withdraw_messages(records, &mut agent)?;
            if interrupt {
                agent.interrupt_intent = true;
                agent.interrupt_includes_async_tool_calls = true;
            }
            if interrupt || closed {
                self.ancestors
                    .extend(crate::stalls::clear(records, &mut agent)?);
            }
            records.update_activity(&mut agent, &activity)?;
            records.save_agent(&agent)?;
            self.changed.push((id, agent.interrupt_intent));
        }
        let now = crate::agents::now_millis();
        if agent.idle() {
            scopes.remove(id)?;
            crate::release_records::schedule(
                records,
                crate::release_records::ENDED,
                now,
                id,
                agent.revision,
            )?;
            self.summaries |= crate::agents::end(records, &agent, now)?;
            self.released.push(id);
        } else {
            self.summaries |= crate::agents::sync_agent(records, &agent, now)?;
            scopes.insert(id, serde_json::to_vec(&scope)?.as_slice())?;
            self.remaining = self
                .remaining
                .checked_add(1)
                .expect("scope count fits in u64");
        }
        Ok(())
    }

    fn notify(self, worker: &mut crate::worker::Worker) {
        if self.summaries {
            worker.listeners.notify(Topic::Agents);
        }
        worker.notify_changed(&self.ancestors);
        if !self.released.is_empty() {
            for id in self.released {
                worker.listeners.notify(Topic::Agent(id));
            }
            worker.listeners.notify(Topic::WorkspaceReleases);
        }
        for (id, interrupt) in self.changed {
            worker.listeners.notify(Topic::Agent(id));
            if interrupt {
                if let Some(preview) = worker.previews.get_mut(&id) {
                    preview.invalidate();
                }
                worker.listeners.notify(Topic::Preview(id));
            }
            worker.notify_wake(id, interrupt);
        }
    }
}

impl AgentAccess {
    /// Grants conversation access and execution owned by this tool call.
    #[must_use]
    pub fn for_call(mut self, call: ToolCallId) -> Self {
        self.call = Some(call);
        self
    }

    /// Namespaces operation keys by the generations and keys of the tool access calls leading to
    /// the caller.
    ///
    /// The calls belong to the driving call, which owns the agents they create.
    #[must_use]
    pub fn nested(mut self, keys: Vec<(u64, String)>) -> Self {
        self.keys = keys;
        self
    }

    fn key(&self, key: &str) -> Result<String, StoreError> {
        let agent = u128::from(self.agent);
        let call = self.call.as_ref().ok_or(StoreError::ScopeClosed)?.as_ref();
        Ok(if self.keys.is_empty() {
            serde_json::to_string(&(agent, call, key))?
        } else {
            serde_json::to_string(&(agent, call, &self.keys, key))?
        })
    }

    async fn history(&self, agent: AgentId) -> Result<(), StoreError> {
        if self.call.is_none() {
            return Err(StoreError::ScopeClosed);
        }
        let caller = u128::from(self.agent);
        self.store
            .worker()
            .call(move |worker| {
                let transaction = worker.database.begin_read()?;
                let records = Records(transaction.open_table(records::RECORDS)?);
                if ancestor(&records, caller, agent.into())? {
                    Ok(())
                } else {
                    Err(StoreError::AgentDenied)
                }
            })
            .await
    }

    async fn mutate(&self, key: String, request: Request, id: u128) -> Result<(), StoreError> {
        let owner = u128::from(self.agent);
        let call = self
            .call
            .as_ref()
            .ok_or(StoreError::ScopeClosed)?
            .to_string();
        self.store
            .worker()
            .call(move |worker| {
                let transaction = worker.database.begin_write()?;
                let wake = {
                    let mut receipts = transaction.open_table(REQUESTS)?;
                    if let Some(previous) = receipts.get(key.as_str())? {
                        let previous: Request = serde_json::from_slice(previous.value())?;
                        return if previous == request {
                            Ok(())
                        } else {
                            Err(StoreError::IdempotencyConflict)
                        };
                    }
                    let mut records = Records(transaction.open_table(records::RECORDS)?);
                    let mut scopes = transaction.open_table(SCOPES)?;
                    if open_scope(&records, &scopes, owner, &call)?.is_none() {
                        return Err(StoreError::ScopeClosed);
                    }
                    if let Request::SendMessage(..) = &request {
                        let agent = records.agent(id)?;
                        if crate::metadata::agent_parent(&agent.agent.extensions)
                            != Some((owner, call.as_str()))
                        {
                            return Err(StoreError::AgentDenied);
                        }
                        let scope = scopes.get(id)?.ok_or(StoreError::ScopeClosed)?;
                        let scope: Scope = serde_json::from_slice(scope.value())?;
                        if scope.closing || scope.agent != owner || scope.call != call {
                            return Err(StoreError::ScopeClosed);
                        }
                    }
                    let (agent, wake, ancestors, caller) =
                        crate::store::apply_agent_request(&mut records, &request)?;
                    crate::agents::sync_agent(&mut records, &agent, crate::agents::now_millis())?;
                    if matches!(request, Request::CreateAgent(..)) {
                        scopes.insert(
                            id,
                            serde_json::to_vec(&Scope {
                                agent: owner,
                                call,
                                closing: false,
                                grant: None,
                            })?
                            .as_slice(),
                        )?;
                    }
                    receipts.insert(key.as_str(), serde_json::to_vec(&request)?.as_slice())?;
                    (wake, ancestors, caller)
                };
                transaction.commit()?;
                let (wake, ancestors, caller) = wake;
                worker.listeners.notify(Topic::Agent(id));
                worker.listeners.notify(Topic::Agents);
                worker.listeners.notify(Topic::AgentScopes);
                worker.notify_changed(&ancestors);
                if let Some(caller) = caller {
                    worker.listeners.notify(Topic::Agent(caller));
                }
                if wake {
                    worker.notify_wake(id, false);
                }
                Ok(())
            })
            .await
    }

    /// Applies a change to the messages the driving call sends the caller.
    ///
    /// Unlike a message to a child, a message to the caller neither clears its stall nor scopes it.
    async fn mutate_own(&self, key: String, change: OwnMessage) -> Result<(), StoreError> {
        let owner = u128::from(self.agent);
        let call = self
            .call
            .as_ref()
            .ok_or(StoreError::ScopeClosed)?
            .to_string();
        self.store
            .worker()
            .call(move |worker| {
                {
                    let transaction = worker.database.begin_read()?;
                    let receipts = transaction.open_table(REQUESTS)?;
                    if let Some(previous) = receipts.get(key.as_str())? {
                        let previous: Request = serde_json::from_slice(previous.value())?;
                        return if previous == change.into_request(owner) {
                            Ok(())
                        } else {
                            Err(StoreError::IdempotencyConflict)
                        };
                    }
                }
                let wake = worker.mutate_in(owner, |transaction, records, agent| {
                    if open_scope(records, &transaction.open_table(SCOPES)?, owner, &call)?
                        .is_none()
                    {
                        return Err(StoreError::ScopeClosed);
                    }
                    if let OwnMessage::Edit(message, _) | OwnMessage::Withdraw(message) = &change {
                        let origin = crate::messages::pending(records, owner, *message)?
                            .message
                            .map(|message| message.origin);
                        if origin != Some(data::MessageOrigin::ToolCall(call.clone())) {
                            return Err(StoreError::MessageDenied);
                        }
                    }
                    let wake = match &change {
                        OwnMessage::Send(message) => {
                            records.push_message(agent, message)?;
                            agent.stalled.is_none().then_some(agent.interrupt_intent)
                        }
                        OwnMessage::Edit(message, content) => {
                            crate::messages::edit(records, agent, *message, content.clone())?;
                            None
                        }
                        OwnMessage::Withdraw(message) => {
                            crate::messages::withdraw(records, agent, *message)?;
                            None
                        }
                    };
                    let request = change.into_request(owner);
                    transaction
                        .open_table(REQUESTS)?
                        .insert(key.as_str(), serde_json::to_vec(&request)?.as_slice())?;
                    Ok(wake)
                })?;
                if let Some(interrupt) = wake {
                    worker.notify_wake(owner, interrupt);
                }
                Ok(())
            })
            .await
    }
}

impl Agents for AgentAccess {
    type Error = StoreError;

    async fn get(&self, agent: AgentId) -> Result<Agent, StoreError> {
        let caller = u128::from(self.agent);
        self.store
            .worker()
            .call(move |worker| {
                let transaction = worker.database.begin_read()?;
                let records = Records(transaction.open_table(records::RECORDS)?);
                let id = agent.into();
                if !ancestor(&records, caller, id)? && !ancestor(&records, id, caller)? {
                    return Err(StoreError::AgentDenied);
                }
                Ok(records.agent(id)?.agent.into())
            })
            .await
    }

    async fn events(&self, agent: AgentId, query: EventQuery) -> Result<Vec<Event>, StoreError> {
        self.history(agent).await?;
        Ok(self
            .store
            .events(agent, query)
            .await?
            .value
            .events
            .into_iter()
            .filter_map(|record| match record {
                EventRecord::Settled(event) => Some(event),
                EventRecord::Deleted(_) => None,
            })
            .collect())
    }

    async fn wait_for_turn_end(
        &self,
        agent: AgentId,
        message: MessageId,
    ) -> Result<TurnEndEvent, StoreError> {
        self.history(agent).await?;
        self.store.wait_for_turn_end(agent, message).await
    }

    async fn create(
        &self,
        key: &str,
        role: &Configured<RoleName>,
        extensions: &JsonObject,
    ) -> Result<AgentId, StoreError> {
        let key = self.key(key)?;
        let id = identity(&key, b'a');
        let parent = AgentParent {
            agent: self.agent,
            call: self.call.clone().ok_or(StoreError::ScopeClosed)?,
        };
        let agent = child(parent, id, role, extensions)?;
        self.mutate(key, Request::CreateAgent(agent, None), id)
            .await?;
        Ok(id.into())
    }

    async fn send(
        &self,
        key: &str,
        agent: AgentId,
        content: &[ContentBlock],
    ) -> Result<MessageId, StoreError> {
        let key = self.key(key)?;
        let id = identity(&key, b'm');
        let origin = if agent == self.agent {
            MessageOrigin::ToolCall(self.call.clone().ok_or(StoreError::ScopeClosed)?)
        } else {
            MessageOrigin::Client
        };
        let message = Message {
            id: id.into(),
            origin,
            mode: MessageMode::Queue,
            content: content.to_vec(),
        };
        if agent == self.agent {
            self.mutate_own(key, OwnMessage::Send(message.into()))
                .await?;
        } else {
            self.mutate(
                key,
                Request::SendMessage(agent.into(), message.into()),
                agent.into(),
            )
            .await?;
        }
        Ok(id.into())
    }

    async fn edit(
        &self,
        key: &str,
        message: MessageId,
        content: &[ContentBlock],
    ) -> Result<(), StoreError> {
        let content = content.iter().cloned().map(Into::into).collect();
        self.mutate_own(self.key(key)?, OwnMessage::Edit(message.into(), content))
            .await
    }

    async fn withdraw(&self, key: &str, message: MessageId) -> Result<(), StoreError> {
        self.mutate_own(self.key(key)?, OwnMessage::Withdraw(message.into()))
            .await
    }

    async fn consumed(&self, message: MessageId) -> Result<bool, StoreError> {
        let owner = u128::from(self.agent);
        let driver = self.call.as_ref().ok_or(StoreError::ScopeClosed)?;
        let message = u128::from(message);
        loop {
            let call = driver.to_string();
            let state = self
                .store
                .worker()
                .call(move |worker| {
                    let transaction = worker.database.begin_read()?;
                    let records = Records(transaction.open_table(records::RECORDS)?);
                    let scopes = transaction.open_table(SCOPES)?;
                    let scope = open_scope(&records, &scopes, owner, &call)?
                        .ok_or(StoreError::ScopeClosed)?;
                    let key = records::key(records::MESSAGE, owner, &message.to_be_bytes());
                    let record = records
                        .get::<records::MessageRecord>(&key)?
                        .ok_or(StoreError::MessageDenied)?;
                    if let Some(pending) = record.message {
                        if pending.origin != data::MessageOrigin::ToolCall(call) {
                            return Err(StoreError::MessageDenied);
                        }
                        let changes = scope
                            .agents
                            .iter()
                            .map(|id| worker.listeners.listen(Topic::Agent(*id)))
                            .collect();
                        return Ok(Consumption::Pending(changes, scope));
                    }
                    if record.sender.as_deref() != Some(&call) {
                        return Err(StoreError::MessageDenied);
                    }
                    if record.input_cursor.is_some() {
                        Ok(Consumption::Consumed)
                    } else if record.deleted {
                        Ok(Consumption::Withdrawn)
                    } else {
                        Err(StoreError::UnsupportedFormat)
                    }
                })
                .await?;
            match state {
                Consumption::Consumed => return Ok(true),
                Consumption::Withdrawn => return Ok(false),
                Consumption::Pending(changes, scope) => {
                    #[cfg(feature = "tool-calls")]
                    let detaching = self.store.waits().has_timer(owner, driver);
                    #[cfg(not(feature = "tool-calls"))]
                    let detaching = false;
                    if !scope.is_async && !detaching {
                        return Err(StoreError::Conflict(
                            "Cannot wait for pending input in a foreground call. Detach and let the agent finish its turn.",
                        ));
                    }
                    #[cfg(feature = "tool-calls")]
                    let _wait =
                        self.store
                            .waits()
                            .consumption(owner, scope.revision, driver.clone());
                    drop(future::select_all(changes).await);
                }
            }
        }
    }
}

impl OwnMessage {
    fn into_request(self, agent: u128) -> Request {
        match self {
            Self::Send(message) => Request::SendMessage(agent, message),
            Self::Edit(message, content) => Request::ChangeMessage {
                id: agent,
                message,
                change: MessageChange::Edit(content),
            },
            Self::Withdraw(message) => Request::ChangeMessage {
                id: agent,
                message,
                change: MessageChange::Withdraw,
            },
        }
    }
}

fn child(
    parent: AgentParent,
    id: u128,
    role: &Configured<RoleName>,
    extensions: &JsonObject,
) -> Result<data::Agent, StoreError> {
    let mut extensions = extensions.clone();
    parent.insert(&mut extensions)?;
    Ok(Agent {
        id: id.into(),
        role: role.clone(),
        extensions,
    }
    .into())
}

fn withdraw_messages(
    records: &mut Records<redb::Table<'_, &'static [u8], &'static [u8]>>,
    agent: &mut AgentRecord,
) -> Result<(), StoreError> {
    let messages = records
        .prefix::<u128>(&records::key(records::QUEUE, agent.agent.id, &[]))?
        .collect::<Result<Vec<_>, _>>()?;
    for message in messages {
        crate::messages::withdraw(records, agent, message)?;
    }
    Ok(())
}

fn identity(key: &str, kind: u8) -> u128 {
    let digest = Sha256::new()
        .chain_update([kind])
        .chain_update(key)
        .finalize();
    u128::from_be_bytes(*digest.first_chunk().expect("digest contains 16 bytes"))
}

pub fn ancestor<T: redb::ReadableTable<&'static [u8], &'static [u8]>>(
    records: &Records<T>,
    ancestor: u128,
    mut agent: u128,
) -> Result<bool, StoreError> {
    let mut visited = BTreeSet::new();
    loop {
        let record = records.agent(agent)?;
        if agent == ancestor {
            return Ok(true);
        }
        if !visited.insert(agent) {
            return Err(StoreError::UnsupportedFormat);
        }
        let Some(parent) = crate::metadata::agent_parent(&record.agent.extensions) else {
            return Ok(false);
        };
        agent = parent.0;
    }
}

fn closing_scopes<T: redb::ReadableTable<&'static [u8], &'static [u8]>>(
    records: &Records<T>,
    scopes: &impl redb::ReadableTable<u128, &'static [u8]>,
) -> Result<Vec<(u128, Scope)>, StoreError> {
    let mut parents = BTreeMap::new();
    let mut closing = Vec::new();
    for entry in scopes.iter()? {
        let (id, value) = entry?;
        let scope: Scope = serde_json::from_slice(value.value())?;
        if scope.closing
            || read_scope(records, scopes, scope.agent, &scope.call, &mut parents)?.is_none()
        {
            closing.push((id.value(), scope));
        }
    }
    Ok(closing)
}

/// Returns the driving call's state and the agents keeping its scope open, or none if closed.
pub fn open_scope<T: redb::ReadableTable<&'static [u8], &'static [u8]>>(
    records: &Records<T>,
    scopes: &impl redb::ReadableTable<u128, &'static [u8]>,
    agent: u128,
    call: &str,
) -> Result<Option<OpenScope>, StoreError> {
    read_scope(records, scopes, agent, call, &mut BTreeMap::new())
}

fn read_scope<T: redb::ReadableTable<&'static [u8], &'static [u8]>>(
    records: &Records<T>,
    scopes: &impl redb::ReadableTable<u128, &'static [u8]>,
    mut agent: u128,
    call: &str,
    parents: &mut BTreeMap<u128, AgentRecord>,
) -> Result<Option<OpenScope>, StoreError> {
    let mut call = call.to_owned();
    let mut open = OpenScope::default();
    loop {
        let record = match parents.entry(agent) {
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(records.agent(agent)?)
            }
        };
        let Some(call_record) = records
            .get::<ToolCallRecord>(&records::key(records::TOOL_CALL, agent, call.as_bytes()))?
            .filter(|record| record.resolved_at.is_none())
        else {
            return Ok(None);
        };
        if record.interrupts_tool_call(&call_record) {
            return Ok(None);
        }
        if open.agents.is_empty() {
            open.is_async = call_record.is_async();
            open.revision = record.revision;
        }
        if !open.agents.insert(agent) {
            return Err(StoreError::UnsupportedFormat);
        }
        let Some(scope) = scopes.get(agent)? else {
            return Ok(crate::metadata::agent_parent(&record.agent.extensions)
                .is_none()
                .then_some(open));
        };
        let scope: Scope = serde_json::from_slice(scope.value())?;
        if scope.closing {
            return Ok(None);
        }
        agent = scope.agent;
        call = scope.call;
    }
}

impl fleet_core::Error<AgentsErrorKind> for StoreError {
    fn kind(&self) -> AgentsErrorKind {
        match self {
            Self::AgentNotFound => AgentsErrorKind::AgentNotFound,
            Self::MessageNotFound => AgentsErrorKind::MessageNotFound,
            Self::MessageNotPending => AgentsErrorKind::NotPending,
            Self::AgentDenied | Self::BlobDenied | Self::MessageDenied => {
                AgentsErrorKind::AccessDenied
            }
            Self::ScopeClosed => AgentsErrorKind::ScopeClosed,
            Self::Conflict(_) | Self::IdempotencyConflict | Self::TaskHandleInUse => {
                AgentsErrorKind::Conflict
            }
            _ => AgentsErrorKind::Other,
        }
    }
}
