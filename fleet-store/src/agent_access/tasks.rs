//! Scratch: publish a task's child without granting general sibling access.

use super::{AgentAccess, ChildRequest, Scope};
use crate::{
    StoreError, Topic, data,
    records::{self, Records, Request, ToolCallRecord},
    scope_records::{REQUESTS, SCOPES},
};
use fleet_core::{Agent, AgentId, Configured, ContentBlock, JsonObject, MessageId, RoleName};
use fleet_kit::{AgentParent, Extension as _, TaskStatus};
use redb::ReadableTable as _;
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, PartialEq, Eq)]
struct Delivery {
    task: String,
    message: data::Message,
}

// A tuple, not a user-supplied operation key. Only spawn_task can write this receipt.
fn publication(parent: u128, owner: &str, task: &str) -> Result<String, StoreError> {
    Ok(serde_json::to_string(&(parent, owner, ("spawn", task)))?)
}

fn queued(key: &str, content: &[ContentBlock]) -> data::Message {
    data::Message {
        id: super::identity(key, b'm'),
        origin: data::MessageOrigin::Client,
        mode: data::MessageMode::Queue,
        content: content.iter().cloned().map(Into::into).collect(),
    }
}

impl AgentAccess {
    /// Binds the driving call's first handle and publishes its child with the initial prompt.
    /// Only a direct async call can own a published child.
    ///
    /// # Errors
    /// Fails if the call cannot own the child, the handle is taken or the arguments changed.
    pub async fn spawn_task(
        &self,
        task: &str,
        role: &Configured<RoleName>,
        extensions: &JsonObject,
        prompt: &[ContentBlock],
    ) -> Result<AgentId, StoreError> {
        if !self.keys.is_empty() {
            return Err(StoreError::AgentDenied);
        }
        let call = self.call.clone().ok_or(StoreError::ScopeClosed)?;
        let key = publication(self.agent.into(), call.as_ref(), task)?;
        let id = super::identity(&key, b'a').into();
        let mut agent = Agent {
            id,
            role: role.clone(),
            extensions: extensions.clone(),
        };
        AgentParent {
            agent: self.agent,
            call,
        }
        .insert(&mut agent.extensions)?;
        let request = ChildRequest::Spawn(agent.into(), queued(&key, prompt), task.into());
        self.mutate(key, request).await?;
        Ok(id)
    }

    /// Queues input to a published child. The task status is a hint from the sender's
    /// `ToolCalls` state, not authority. Replays depend only on the original name and content.
    ///
    /// # Errors
    /// Denies unpublished, later or closing tasks. Conflicts if the operation key was reused.
    pub async fn send_task(
        &self,
        key: &str,
        task: &str,
        status: Option<&TaskStatus>,
        content: &[ContentBlock],
    ) -> Result<MessageId, StoreError> {
        let parent = u128::from(self.agent);
        let sender = self.call.clone().ok_or(StoreError::ScopeClosed)?;
        let key = serde_json::to_string(&(parent, sender.as_ref(), &self.keys, ("send", key)))?;
        let delivery = Delivery {
            task: task.into(),
            message: queued(&key, content),
        };
        let status = status.cloned();
        self.store
            .worker()
            .call(move |worker| {
                let transaction = worker.database.begin_write()?;
                let message = delivery.message.id.into();
                let (child, ancestors) = {
                    let mut receipts = transaction.open_table(REQUESTS)?;
                    if let Some(previous) = receipts.get(key.as_str())? {
                        return if serde_json::from_slice::<Delivery>(previous.value())? == delivery
                        {
                            Ok(message)
                        } else {
                            Err(StoreError::IdempotencyConflict)
                        };
                    }
                    let mut records = Records(transaction.open_table(records::RECORDS)?);
                    let scopes = transaction.open_table(SCOPES)?;
                    super::open_scope(&records, &scopes, parent, sender.as_ref())?
                        .ok_or(StoreError::ScopeClosed)?;
                    let Some(TaskStatus::Pending(owner)) = status else {
                        return Err(StoreError::AgentDenied);
                    };
                    let key_for =
                        |id: &str| records::key(records::TOOL_CALL, parent, id.as_bytes());
                    let driver = records
                        .get::<ToolCallRecord>(&key_for(sender.as_ref()))?
                        .ok_or(StoreError::ScopeClosed)?;
                    let target = records
                        .get::<ToolCallRecord>(&key_for(owner.as_ref()))?
                        .ok_or(StoreError::AgentDenied)?;
                    // An unresolved call from this or an earlier response survives compaction.
                    if owner == sender
                        || target.created_at > driver.created_at
                        || !target.task_handles.contains(&delivery.task)
                        || target.resolved_at.is_some()
                        || records.agent(parent)?.interrupts_tool_call(&target)
                    {
                        return Err(StoreError::AgentDenied);
                    }
                    let published = publication(parent, owner.as_ref(), &delivery.task)?;
                    if receipts.get(published.as_str())?.is_none() {
                        return Err(StoreError::AgentDenied);
                    }
                    let child = super::identity(&published, b'a');
                    let scope = scopes.get(child)?.ok_or(StoreError::AgentDenied)?;
                    let scope: Scope = serde_json::from_slice(scope.value())?;
                    if scope.closing || scope.agent != parent || scope.call != owner.as_ref() {
                        return Err(StoreError::AgentDenied);
                    }
                    receipts.insert(key.as_str(), serde_json::to_vec(&delivery)?.as_slice())?;
                    let request = Request::SendMessage(child, delivery.message);
                    let (agent, _, ancestors, _) =
                        crate::store::apply_agent_request(&mut records, &request)?;
                    crate::agents::sync_agent(&mut records, &agent, crate::agents::now_millis())?;
                    (child, ancestors)
                };
                transaction.commit()?;
                worker.listeners.notify(Topic::Agent(child));
                worker.listeners.notify(Topic::Agents);
                worker.notify_changed(&ancestors);
                worker.notify_wake(child, false);
                Ok(message)
            })
            .await
    }
}
