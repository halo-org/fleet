use super::{Scope, ScopeChanges, identity, open_scope};
use crate::{
    Store, StoreError, Topic, data,
    records::{self, Records, Request, ToolCallRecord},
    scope_records::{REQUESTS, SCOPES},
};
use fleet_core::{
    AgentId, Configured, ContentBlock, JsonObject, Message, MessageId, MessageMode, MessageOrigin,
    RoleName, ToolCall, ToolCallId,
};
use fleet_kit::{AgentParent, AgentScope, Revision};
use redb::{ReadableDatabase as _, ReadableTable, Table};

/// The outcome of looking up and messaging a named child.
#[derive(Debug)]
pub enum AgentDelivery {
    /// The message was queued or its receipt recovered.
    Queued(AgentId, MessageId),
    /// No call held this name. Check these calls for declarations before reporting a miss.
    Unbound {
        /// Wait for a newer revision before retrying if a call declares the name.
        revision: Revision,
        /// Other unresolved calls in context that have not bound a name.
        calls: Vec<ToolCall>,
    },
}

type Receipts<'a> = Table<'a, &'static str, &'static [u8]>;
type Index<'a> = Records<Table<'a, &'static [u8], &'static [u8]>>;

/// Permission to publish and message named children in a driving call's context.
#[derive(Clone)]
pub struct AgentTaskAccess {
    store: Store,
    parent: AgentParent,
    keys: Vec<(u64, String)>,
    grant: Option<String>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct SpawnReceipt(
    String,
    Request,
    #[serde(default, skip_serializing_if = "Option::is_none")] Option<String>,
);

impl Store {
    /// Grants named child access to a tool call. This does not grant tool call access.
    #[must_use]
    pub fn agent_task_access(&self, agent: AgentId, call: ToolCallId) -> AgentTaskAccess {
        AgentTaskAccess {
            store: self.clone(),
            parent: AgentParent { agent, call },
            keys: Vec::new(),
            grant: None,
        }
    }
}

impl AgentTaskAccess {
    /// Namespaces operations by the generations and keys leading to the nested caller.
    /// Nested spawns are local to the outermost driving call.
    #[must_use]
    pub fn nested(mut self, keys: Vec<(u64, String)>) -> Self {
        self.keys = keys;
        self
    }

    /// Scratch: host-approved fixture alias, not a guest parameter.
    #[must_use]
    pub fn grant(mut self, alias: &str) -> Self {
        self.grant = Some(alias.into());
        self
    }

    fn task_key(&self, key: &str) -> Result<String, StoreError> {
        Ok(serde_json::to_string(&(
            u128::from(self.parent.agent),
            self.parent.call.as_ref(),
            "agent_tasks",
            &self.keys,
            key,
        ))?)
    }

    /// Publishes a child with optional input. Direct calls bind the name as their first task handle.
    /// Nested calls publish only within their driving call and never bind a task handle.
    ///
    /// # Errors
    /// Returns an error for a closed scope, a name in use or conflicting arguments.
    pub async fn spawn_task(
        &self,
        key: &str,
        task: &str,
        role: &Configured<RoleName>,
        extensions: &JsonObject,
        prompt: Option<&str>,
    ) -> Result<(AgentScope, AgentId), StoreError> {
        let key = self.task_key(key)?;
        let id = identity(&key, b'a');
        let agent = super::child(self.parent.clone(), id, role, extensions)?;
        let message = prompt.map(|text| {
            data::Message::from(Message {
                id: identity(&key, b'm').into(),
                origin: MessageOrigin::Client,
                mode: MessageMode::Queue,
                content: vec![ContentBlock::Text(text.into())],
            })
        });
        let wake = message.is_some();
        let request = Request::CreateAgent(agent, message);
        let grant = self.grant.clone();
        let parent = u128::from(self.parent.agent);
        let call = self.parent.call.to_string();
        let task = task.to_owned();
        let scope = if self.keys.is_empty() {
            AgentScope::Task
        } else {
            AgentScope::Local
        };
        self.store
            .worker()
            .call(move |worker| {
                let transaction = worker.database.begin_write()?;
                {
                    let mut receipts = transaction.open_table(REQUESTS)?;
                    if let Some(previous) = receipts.get(key.as_str())? {
                        let SpawnReceipt(name, previous, granted) =
                            serde_json::from_slice(previous.value())?;
                        return if name == task && previous == request && granted == grant {
                            Ok((scope, id.into()))
                        } else {
                            Err(StoreError::IdempotencyConflict)
                        };
                    }
                    let mut records = Records(transaction.open_table(records::RECORDS)?);
                    let mut scopes = transaction.open_table(SCOPES)?;
                    open_scope(&records, &scopes, parent, &call)?.ok_or(StoreError::ScopeClosed)?;
                    if let Some(alias) = &grant {
                        let Request::CreateAgent(child, _) = &request else {
                            unreachable!()
                        };
                        let role = crate::role_records::get(
                            &transaction.open_table(crate::role_records::ROLES)?,
                            &child.role.name,
                        )?
                        .ok_or(StoreError::AgentDenied)?;
                        super::check_alias(&role.role.into(), alias)?;
                    }
                    let publication = publication(parent, &call, scope, &task)?;
                    if let Some(previous) = published(&receipts, parent, &call, scope, &task)? {
                        let stop = stop_key(parent, &call, previous)?;
                        let Some(receipt) = receipts.get(stop.as_str())? else {
                            return Err(StoreError::TaskHandleInUse);
                        };
                        if scope == AgentScope::Task || live(&scopes, receipt.value())?.is_some() {
                            return Err(StoreError::TaskHandleInUse);
                        }
                    }
                    if scope == AgentScope::Task {
                        let driver = record(&records, parent, &call)?;
                        if !driver.task_handles.is_empty() {
                            return Err(StoreError::TaskHandleInUse);
                        }
                        records.bind_task(parent, driver, task.clone())?;
                    }
                    let (agent, _, _, _) =
                        crate::store::apply_agent_request(&mut records, &request)?;
                    crate::agents::sync_agent(&mut records, &agent, crate::agents::now_millis())?;
                    scopes.insert(
                        id,
                        serde_json::to_vec(&Scope {
                            agent: parent,
                            call,
                            closing: false,
                            grant: grant.clone(),
                        })?
                        .as_slice(),
                    )?;
                    receipts.insert(publication.as_str(), serde_json::to_vec(&id)?.as_slice())?;
                    receipts.insert(
                        key.as_str(),
                        serde_json::to_vec(&SpawnReceipt(task, request, grant))?.as_slice(),
                    )?;
                }
                transaction.commit()?;
                worker.listeners.notify(Topic::Agent(parent));
                worker.listeners.notify(Topic::Agent(id));
                worker.listeners.notify(Topic::Agents);
                worker.listeners.notify(Topic::AgentScopes);
                if wake {
                    worker.notify_wake(id, false);
                }
                Ok((scope, id.into()))
            })
            .await
    }

    /// Closes a local child of this driving call and waits for its whole subtree to end.
    /// The child ID identifies the operation even after the local name is reused.
    ///
    /// # Errors
    /// Returns an error for a closed caller or a child not published locally by this call.
    pub async fn stop_task(&self, agent: AgentId) -> Result<(), StoreError> {
        let parent = u128::from(self.parent.agent);
        let call = self.parent.call.to_string();
        let id = u128::from(agent);
        let key = stop_key(parent, &call, id)?;
        let stop = key.clone();
        self.store
            .worker()
            .call(move |worker| {
                let transaction = worker.database.begin_write()?;
                let mut changes = ScopeChanges::default();
                {
                    let mut receipts = transaction.open_table(REQUESTS)?;
                    if receipts.get(key.as_str())?.is_some() {
                        return Ok(());
                    }
                    let mut records = Records(transaction.open_table(records::RECORDS)?);
                    let mut scopes = transaction.open_table(SCOPES)?;
                    open_scope(&records, &scopes, parent, &call)?.ok_or(StoreError::ScopeClosed)?;
                    let scope: Scope = serde_json::from_slice(
                        scopes.get(id)?.ok_or(StoreError::AgentDenied)?.value(),
                    )?;
                    if scope.agent != parent
                        || scope.call != call
                        || !local_child(&receipts, parent, &call, id)?
                    {
                        return Err(StoreError::AgentDenied);
                    }
                    let mut subtree = vec![(id, scope)];
                    for row in scopes.iter()? {
                        let (child, value) = row?;
                        let scope: Scope = serde_json::from_slice(value.value())?;
                        if super::ancestor(&records, id, scope.agent)? {
                            subtree.push((child.value(), scope));
                        }
                    }
                    let mut pending = Vec::new();
                    for (child, scope) in subtree {
                        changes.close(&mut records, &mut scopes, child, scope)?;
                        if scopes.get(child)?.is_some() {
                            pending.push(child);
                        }
                    }
                    receipts.insert(key.as_str(), serde_json::to_vec(&pending)?.as_slice())?;
                }
                transaction.commit()?;
                changes.notify(worker);
                worker.listeners.notify(Topic::AgentScopes);
                Ok(())
            })
            .await?;
        loop {
            let key = stop.clone();
            let pending = self
                .store
                .worker()
                .call(move |worker| {
                    let transaction = worker.database.begin_read()?;
                    let receipts = transaction.open_table(REQUESTS)?;
                    let scopes = transaction.open_table(SCOPES)?;
                    let receipt = receipts
                        .get(key.as_str())?
                        .ok_or(StoreError::AgentNotFound)?;
                    Ok(live(&scopes, receipt.value())?
                        .map(|agent| worker.listeners.listen(Topic::Agent(agent))))
                })
                .await?;
            let Some(changed) = pending else {
                return Ok(());
            };
            changed.await;
        }
    }

    /// Queues a message to a published child visible to the driving call.
    ///
    /// # Errors
    /// Returns an error for closed scopes, private or disallowed destinations, conflicting
    /// arguments or invalid attachments.
    pub async fn send_task(
        &self,
        key: &str,
        task: &str,
        roles: Option<&[String]>,
        content: &[ContentBlock],
    ) -> Result<AgentDelivery, StoreError> {
        let key = self.task_key(key)?;
        let message = data::Message::from(Message {
            id: identity(&key, b'm').into(),
            origin: MessageOrigin::Client,
            mode: MessageMode::Queue,
            content: content.to_vec(),
        });
        let message_id = message.id.into();
        let parent = u128::from(self.parent.agent);
        let call = self.parent.call.to_string();
        let nested = !self.keys.is_empty();
        let task = task.to_owned();
        let roles = roles.map(<[_]>::to_vec);
        self.store
            .worker()
            .call(move |worker| {
                let local = if nested {
                    local_target(&worker.database, parent, &call, &task, &key)?
                } else {
                    None
                };
                let transaction = worker.database.begin_write()?;
                let (id, ancestors) = {
                    let mut receipts = transaction.open_table(REQUESTS)?;
                    if let Some(previous) = receipts.get(key.as_str())? {
                        let SpawnReceipt(name, previous, _) =
                            serde_json::from_slice(previous.value())?;
                        return match previous {
                            Request::SendMessage(id, previous)
                                if name == task && previous == message =>
                            {
                                Ok(AgentDelivery::Queued(id.into(), message_id))
                            }
                            _ => Err(StoreError::IdempotencyConflict),
                        };
                    }
                    let mut records = Records(transaction.open_table(records::RECORDS)?);
                    let scopes = transaction.open_table(SCOPES)?;
                    let sender = open_scope(&records, &scopes, parent, &call)?
                        .ok_or(StoreError::ScopeClosed)?;
                    let (owner, id) =
                        match destination(&records, &receipts, parent, &call, local, &task)? {
                            Destination::Published(owner, id) => (owner, id),
                            Destination::Unbound(calls) => {
                                return Ok(AgentDelivery::Unbound {
                                    revision: sender.revision.into(),
                                    calls,
                                });
                            }
                        };
                    let scope = scopes.get(id)?.ok_or(StoreError::ScopeClosed)?;
                    let scope: Scope = serde_json::from_slice(scope.value())?;
                    let child = records.agent(id)?;
                    if scope.agent != parent
                        || scope.call != owner
                        || crate::metadata::agent_parent(&child.agent.extensions)
                            != Some((parent, &owner))
                        || !fleet_kit::role_allowed(roles.as_deref(), &child.agent.role.name)
                    {
                        return Err(StoreError::AgentDenied);
                    }
                    if scope.closing || open_scope(&records, &scopes, parent, &owner)?.is_none() {
                        return Err(StoreError::ScopeClosed);
                    }
                    let request = Request::SendMessage(id, message);
                    let (agent, _, ancestors, _) =
                        crate::store::apply_agent_request(&mut records, &request)?;
                    crate::agents::sync_agent(&mut records, &agent, crate::agents::now_millis())?;
                    receipts.insert(
                        key.as_str(),
                        serde_json::to_vec(&(task, request))?.as_slice(),
                    )?;
                    (id, ancestors)
                };
                transaction.commit()?;
                worker.listeners.notify(Topic::Agent(id));
                worker.listeners.notify(Topic::Agents);
                worker.notify_changed(&ancestors);
                worker.notify_wake(id, false);
                Ok(AgentDelivery::Queued(id.into(), message_id))
            })
            .await
    }
}

fn stop_key(parent: u128, call: &str, id: u128) -> Result<String, StoreError> {
    Ok(serde_json::to_string(&(parent, call, "stop_local", id))?)
}

/// Check only the local publications of this driver, including pre-upgrade spawns.
fn local_child(
    receipts: &Receipts<'_>,
    parent: u128,
    call: &str,
    id: u128,
) -> Result<bool, StoreError> {
    let mut prefix = serde_json::to_string(&(parent, call, "local"))?;
    prefix.pop();
    let start = format!("{prefix},");
    let end = format!("{prefix}-");
    for row in receipts.range(start.as_str()..end.as_str())? {
        if serde_json::from_slice::<u128>(row?.1.value())? == id {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Scope removal can precede the removal of a descendant's scope.
fn live(
    scopes: &impl ReadableTable<u128, &'static [u8]>,
    receipt: &[u8],
) -> Result<Option<u128>, StoreError> {
    for id in serde_json::from_slice::<Vec<u128>>(receipt)? {
        if scopes.get(id)?.is_some() {
            return Ok(Some(id));
        }
    }
    Ok(None)
}

/// Pin local lookup before delivery, including misses that may wait for a direct task.
fn local_target(
    database: &redb::Database,
    parent: u128,
    call: &str,
    task: &str,
    key: &str,
) -> Result<Option<u128>, StoreError> {
    let target = serde_json::to_string(&(parent, call, "local_target", key))?;
    let transaction = database.begin_write()?;
    let local = {
        let mut receipts = transaction.open_table(REQUESTS)?;
        if receipts.get(key)?.is_some() {
            return Ok(None);
        }
        if let Some(receipt) = receipts.get(target.as_str())? {
            let (name, id): (String, Option<u128>) = serde_json::from_slice(receipt.value())?;
            if name != task {
                return Err(StoreError::IdempotencyConflict);
            }
            return Ok(id);
        }
        let records = Records(transaction.open_table(records::RECORDS)?);
        let scopes = transaction.open_table(SCOPES)?;
        open_scope(&records, &scopes, parent, call)?.ok_or(StoreError::ScopeClosed)?;
        let local = published(&receipts, parent, call, AgentScope::Local, task)?;
        receipts.insert(
            target.as_str(),
            serde_json::to_vec(&(task, local))?.as_slice(),
        )?;
        local
    };
    transaction.commit()?;
    Ok(local)
}

fn publication(
    parent: u128,
    call: &str,
    scope: AgentScope,
    task: &str,
) -> Result<String, StoreError> {
    let namespace = match scope {
        AgentScope::Task => "published",
        AgentScope::Local => "local",
    };
    Ok(serde_json::to_string(&(parent, call, namespace, task))?)
}

fn published(
    receipts: &Receipts<'_>,
    parent: u128,
    call: &str,
    scope: AgentScope,
    task: &str,
) -> Result<Option<u128>, StoreError> {
    let key = publication(parent, call, scope, task)?;
    receipts
        .get(key.as_str())?
        .map(|entry| serde_json::from_slice(entry.value()).map_err(StoreError::from))
        .transpose()
}

fn record(records: &Index<'_>, parent: u128, call: &str) -> Result<ToolCallRecord, StoreError> {
    records
        .get(&records::key(records::TOOL_CALL, parent, call.as_bytes()))?
        .ok_or(StoreError::UnsupportedFormat)
}

enum Destination {
    Published(String, u128),
    Unbound(Vec<ToolCall>),
}

/// Compaction keeps every unresolved call, so only the sender's response bounds the search.
fn destination(
    records: &Index<'_>,
    receipts: &Receipts<'_>,
    parent: u128,
    call: &str,
    local: Option<u128>,
    task: &str,
) -> Result<Destination, StoreError> {
    if let Some(id) = local {
        return Ok(Destination::Published(call.to_owned(), id));
    }
    let sender = record(records, parent, call)?;
    let mut unbound = Vec::new();
    for id in records.prefix::<String>(&records::key(records::PENDING_TOOL, parent, &[]))? {
        let id = id?;
        let other = record(records, parent, &id)?;
        if other.created_at > sender.created_at {
            continue;
        }
        if other.task_handles.contains(task) {
            let child = published(receipts, parent, &id, AgentScope::Task, task)?
                .ok_or(StoreError::AgentDenied)?;
            return Ok(Destination::Published(id, child));
        }
        if id != call && other.task_handles.is_empty() {
            unbound.push(other.call.into());
        }
    }
    Ok(Destination::Unbound(unbound))
}
