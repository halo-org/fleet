//! Client messages saved outside the queue.

use crate::{
    Store, StoreError, data,
    records::{self, AgentRecord, MessageChange, Records, Request, StashEdit, StashRecord},
};
use fleet_core::{AgentId, ContentBlock, MessageId, MessageMode};
use redb::Table;

type WriteRecords<'a> = Records<Table<'a, &'static [u8], &'static [u8]>>;

/// A client change to an agent's stash.
#[derive(Debug)]
pub enum StashChange {
    /// Saves a new message.
    Save(MessageId, Vec<ContentBlock>),
    /// Replaces the content without changing the message's position.
    Edit(MessageId, Vec<ContentBlock>),
    /// Removes a stashed message.
    Delete(MessageId),
    /// Sends a stashed message as a new client message.
    Send {
        /// The stashed message.
        source: MessageId,
        /// The new message ID.
        destination: MessageId,
        /// How to deliver the message.
        mode: MessageMode,
    },
    /// Withdraws a queued client message into the stash.
    FromQueue {
        /// The queued message.
        source: MessageId,
        /// The new stash ID.
        destination: MessageId,
    },
}

impl Store {
    /// Changes the stash in one transaction. Only sending wakes the agent.
    ///
    /// # Errors
    ///
    /// Returns [`MessageNotStashed`](StoreError::MessageNotStashed) for a missing stash entry,
    /// [`MessageNotPending`](StoreError::MessageNotPending) for a missing pending message or
    /// [`Conflict`](StoreError::Conflict) for a steering or tool message. Other errors are as
    /// for sending a message.
    pub async fn change_stash(
        &self,
        idempotency_key: &str,
        agent_id: AgentId,
        change: StashChange,
    ) -> Result<(), StoreError> {
        let id = agent_id.into();
        let edit = |message: MessageId, change| Request::ChangeStash {
            id,
            message: message.into(),
            change,
        };
        let request = match change {
            StashChange::Save(message, content) => edit(
                message,
                StashEdit::Save(content.into_iter().map(Into::into).collect()),
            ),
            StashChange::Edit(message, content) => edit(
                message,
                StashEdit::Edit(content.into_iter().map(Into::into).collect()),
            ),
            StashChange::Delete(message) => edit(message, StashEdit::Delete),
            StashChange::Send {
                source,
                destination,
                mode,
            } => Request::SendStashed {
                id,
                source: source.into(),
                destination: destination.into(),
                mode: mode.into(),
            },
            StashChange::FromQueue {
                source,
                destination,
            } => Request::ChangeMessage {
                id,
                message: source.into(),
                change: MessageChange::Stash(destination.into()),
            },
        };
        self.request(idempotency_key.into(), request).await
    }
}

pub fn change(
    records: &mut WriteRecords<'_>,
    id: u128,
    message: u128,
    change: &StashEdit,
) -> Result<(), StoreError> {
    let agent = records.agent_for_update(id)?;
    if crate::metadata::agent_parent(&agent.agent.extensions).is_some() {
        return Err(StoreError::AgentDenied);
    }
    match change {
        StashEdit::Save(content) => insert(records, &agent, message, content.clone())?,
        StashEdit::Edit(content) => {
            let mut record = stashed(records, id, message)?;
            crate::blob_records::attach(records, id, content)?;
            record.content = Some(content.clone());
            save(records, &agent, record)?;
        }
        StashEdit::Delete => {
            take(records, &agent, message)?;
        }
    }
    records.save_agent(&agent)
}

pub fn insert(
    records: &mut WriteRecords<'_>,
    agent: &AgentRecord,
    id: u128,
    content: Vec<data::ContentBlock>,
) -> Result<(), StoreError> {
    records.check_message_id(agent.agent.id, id)?;
    crate::blob_records::attach(records, agent.agent.id, &content)?;
    let position = agent.revision;
    records.put(
        &records::key(
            records::STASH_POSITION,
            agent.agent.id,
            &position.to_be_bytes(),
        ),
        &id,
    )?;
    let record = StashRecord {
        id,
        position,
        content: Some(content),
        revision: agent.revision,
    };
    records.change(
        agent.agent.id,
        records::STASH,
        &id.to_be_bytes(),
        None,
        agent.revision,
    )?;
    records.put(
        &records::key(records::STASH, agent.agent.id, &id.to_be_bytes()),
        &record,
    )
}

pub fn take(
    records: &mut WriteRecords<'_>,
    agent: &AgentRecord,
    id: u128,
) -> Result<Vec<data::ContentBlock>, StoreError> {
    let mut record = stashed(records, agent.agent.id, id)?;
    let content = record.content.take().expect("message is stashed");
    records.remove(&records::key(
        records::STASH_POSITION,
        agent.agent.id,
        &record.position.to_be_bytes(),
    ))?;
    save(records, agent, record)?;
    Ok(content)
}

fn stashed(records: &WriteRecords<'_>, agent: u128, id: u128) -> Result<StashRecord, StoreError> {
    records
        .get::<StashRecord>(&records::key(records::STASH, agent, &id.to_be_bytes()))?
        .filter(|record| record.content.is_some())
        .ok_or(StoreError::MessageNotStashed)
}

fn save(
    records: &mut WriteRecords<'_>,
    agent: &AgentRecord,
    mut record: StashRecord,
) -> Result<(), StoreError> {
    let suffix = record.id.to_be_bytes();
    records.change(
        agent.agent.id,
        records::STASH,
        &suffix,
        Some(record.revision),
        agent.revision,
    )?;
    record.revision = agent.revision;
    records.put(
        &records::key(records::STASH, agent.agent.id, &suffix),
        &record,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Topic;
    use fleet_core::{
        Agent, ClientStore as _, Configured, JsonObject, RuntimeStore as _, StallReason,
    };
    use futures_util::FutureExt as _;

    #[test]
    fn only_sending_from_the_stash_clears_a_stall_and_wakes_the_agent() {
        let store = Store::memory().unwrap();
        let agent = Agent {
            id: 1.into(),
            role: Configured {
                name: "test".into(),
                config: JsonObject::new(),
            },
            extensions: JsonObject::new(),
        };
        let id = agent.id;
        let reason = StallReason::RoleNotFound {
            role: "test".into(),
        };
        let send = || StashChange::Send {
            source: 1.into(),
            destination: 2.into(),
            mode: MessageMode::Steer,
        };

        futures_executor::block_on(async {
            store.create_agent("create", &agent, None).await.unwrap();
            let state = store.agent_state(id).await.unwrap().unwrap();
            store
                .stall(id, None, state.stall_token, &reason, None)
                .await
                .unwrap();
            let stalled = store.agent_state(id).await.unwrap();
            let wake = store.listeners().listen(Topic::Wakes);
            let save = StashChange::Save(1.into(), vec![]);
            store.change_stash("save", id, save).await.unwrap();
            let edit = StashChange::Edit(1.into(), vec![ContentBlock::Text("Hello".into())]);
            store.change_stash("edit", id, edit).await.unwrap();
            assert_eq!(store.agent_state(id).await.unwrap(), stalled);
            assert_eq!(wake.now_or_never(), None);

            let wake = store.listeners().listen(Topic::Wakes);
            store.change_stash("send", id, send()).await.unwrap();
            assert_eq!(wake.now_or_never(), Some(()));
            assert!(!store.agent_state(id).await.unwrap().unwrap().is_stalled);
            assert!(store.consume_messages(id, None, false).await.unwrap());

            let wake = store.listeners().listen(Topic::Wakes);
            store.change_stash("send", id, send()).await.unwrap();
            assert_eq!(wake.now_or_never(), None);
        });
    }
}
