//! Pending messages and their order in the queue, maintained with all feature sets.

use crate::{
    Store, StoreError, data,
    records::{self, AgentRecord, MessageChange, MessageRecord, Records, Request},
};
use fleet_core::{AgentId, ContentBlock, MessageId};
use redb::{ReadableTable, Table};

impl Store {
    /// Replaces the content of an agent's pending message.
    ///
    /// The message keeps its ID, origin, mode and place in the queue. Content is validated as when
    /// sending. Editing does not clear a stall.
    ///
    /// # Errors
    ///
    /// Returns [`MessageNotPending`](StoreError::MessageNotPending) if the message was consumed or
    /// withdrawn or does not exist. Returns other errors as for sending a message.
    pub async fn edit_message(
        &self,
        idempotency_key: &str,
        agent_id: AgentId,
        message_id: MessageId,
        content: &[ContentBlock],
    ) -> Result<(), StoreError> {
        let content = content.iter().cloned().map(Into::into).collect();
        self.change_message(
            idempotency_key,
            agent_id,
            message_id,
            MessageChange::Edit(content),
        )
        .await
    }

    /// Withdraws an agent's pending message so that it is never consumed.
    ///
    /// Withdrawing does not clear a stall.
    ///
    /// # Errors
    ///
    /// Returns [`MessageNotPending`](StoreError::MessageNotPending) if the message was consumed or
    /// withdrawn or does not exist. Returns other errors as for sending a message.
    pub async fn withdraw_message(
        &self,
        idempotency_key: &str,
        agent_id: AgentId,
        message_id: MessageId,
    ) -> Result<(), StoreError> {
        self.change_message(
            idempotency_key,
            agent_id,
            message_id,
            MessageChange::Withdraw,
        )
        .await
    }

    /// Moves an agent's pending message before another pending message, or to the end of the
    /// queue.
    ///
    /// Moving does not clear a stall.
    ///
    /// # Errors
    ///
    /// Returns [`MessageNotPending`](StoreError::MessageNotPending) if the message was consumed or
    /// withdrawn or does not exist, and [`Conflict`](StoreError::Conflict) if `before` is the
    /// message itself or is not pending. Returns other errors as for sending a message.
    pub async fn move_message(
        &self,
        idempotency_key: &str,
        agent_id: AgentId,
        message_id: MessageId,
        before: Option<MessageId>,
    ) -> Result<(), StoreError> {
        let before = before.map(Into::into);
        self.change_message(
            idempotency_key,
            agent_id,
            message_id,
            MessageChange::Move(before),
        )
        .await
    }

    async fn change_message(
        &self,
        idempotency_key: &str,
        agent_id: AgentId,
        message_id: MessageId,
        change: MessageChange,
    ) -> Result<(), StoreError> {
        self.request(
            idempotency_key.into(),
            Request::ChangeMessage {
                id: agent_id.into(),
                message: message_id.into(),
                change,
            },
        )
        .await
    }
}

/// Changes a pending message for a client at a new agent revision. Returns whether the agent's
/// summary changed.
///
/// Managed children are denied, as when sending them messages.
pub fn change(
    records: &mut Records<Table<'_, &'static [u8], &'static [u8]>>,
    id: u128,
    message: u128,
    change: &MessageChange,
) -> Result<bool, StoreError> {
    let mut agent = records.agent(id)?;
    if crate::metadata::agent_parent(&agent.agent.extensions).is_some() {
        return Err(StoreError::AgentDenied);
    }
    agent.revision = agent
        .revision
        .checked_add(1)
        .expect("revisions do not overflow");
    match change {
        MessageChange::Edit(content) => edit(records, &agent, message, content.clone()),
        MessageChange::Withdraw => withdraw(records, &mut agent, message),
        MessageChange::Move(before) => move_before(records, &mut agent, message, *before),
    }?;
    records.save_agent(&agent)?;
    crate::agents::sync_agent(records, &agent, crate::agents::now_millis())
}

/// Replaces the content of a pending message.
pub fn edit(
    records: &mut Records<Table<'_, &'static [u8], &'static [u8]>>,
    agent: &AgentRecord,
    id: u128,
    content: Vec<data::ContentBlock>,
) -> Result<(), StoreError> {
    let mut record = pending(records, agent.agent.id, id)?;
    crate::blob_records::attach(records, agent.agent.id, &content)?;
    record.message.as_mut().expect("message is pending").content = content;
    save(records, agent, record)
}

/// Withdraws a pending message.
pub fn withdraw(
    records: &mut Records<Table<'_, &'static [u8], &'static [u8]>>,
    agent: &mut AgentRecord,
    id: u128,
) -> Result<(), StoreError> {
    let mut record = pending(records, agent.agent.id, id)?;
    record.take_message();
    record.deleted = true;
    remove_pending(records, agent, record)
}

/// Selects all steering or, when allowed and there is no steering, the first queued message.
pub fn select<T: ReadableTable<&'static [u8], &'static [u8]>>(
    records: &Records<T>,
    agent_id: u128,
    allow_queued: bool,
) -> Result<Vec<MessageRecord>, StoreError> {
    let mut messages = Vec::new();
    let mut queued = None;
    for record in queue(records, agent_id)? {
        let record = record?;
        let message = record.message.as_ref().expect("queued message is pending");
        match message.mode {
            data::MessageMode::Steer => messages.push(record),
            data::MessageMode::Queue if allow_queued && queued.is_none() => queued = Some(record),
            data::MessageMode::Queue => {}
        }
    }
    if messages.is_empty() {
        messages.extend(queued);
    }
    Ok(messages)
}

/// Appends a pending message to the event log at the agent's revision.
pub fn consume(
    records: &mut Records<Table<'_, &'static [u8], &'static [u8]>>,
    agent: &mut AgentRecord,
    mut record: MessageRecord,
) -> Result<(), StoreError> {
    let message = record.take_message();
    let consumed = match message.mode {
        data::MessageMode::Steer => &mut agent.consumed_messages.steering,
        data::MessageMode::Queue => &mut agent.consumed_messages.queued,
    };
    *consumed = consumed
        .checked_add(1)
        .expect("message count does not overflow");
    let input = data::EventPayload::Input(record.id, message.content, message.origin);
    record.input_cursor = Some(records.append_event(agent, input)?);
    remove_pending(records, agent, record)
}

fn remove_pending(
    records: &mut Records<Table<'_, &'static [u8], &'static [u8]>>,
    agent: &mut AgentRecord,
    record: MessageRecord,
) -> Result<(), StoreError> {
    records.remove(&records::key(
        records::QUEUE,
        agent.agent.id,
        &record.position.to_be_bytes(),
    ))?;
    agent.pending_messages = agent
        .pending_messages
        .checked_sub(1)
        .expect("message is pending");
    save(records, agent, record)
}

/// Moves a pending message before another pending message, or to the end of the queue.
pub fn move_before(
    records: &mut Records<Table<'_, &'static [u8], &'static [u8]>>,
    agent: &mut AgentRecord,
    id: u128,
    before: Option<u128>,
) -> Result<(), StoreError> {
    let mut record = pending(records, agent.agent.id, id)?;
    let before = before
        .map(|before| {
            if before == id {
                return Err(StoreError::Conflict("message cannot move before itself"));
            }
            match pending(records, agent.agent.id, before) {
                Ok(before) => Ok(before.position),
                Err(StoreError::MessageNotPending) => Err(StoreError::Conflict(
                    "message to move before is not pending",
                )),
                Err(error) => Err(error),
            }
        })
        .transpose()?;
    records.remove(&records::key(
        records::QUEUE,
        agent.agent.id,
        &record.position.to_be_bytes(),
    ))?;
    record.position = place(records, agent, id, before)?;
    save(records, agent, record)
}

/// Returns the position of the message a new message is placed before, or `None` to place it at
/// the end of the queue.
///
/// A queued message from a client goes after the last pending queued message from a client and
/// before the queued messages from tool calls that follow it. Other messages go at the end.
pub fn arrival<T: ReadableTable<&'static [u8], &'static [u8]>>(
    records: &Records<T>,
    agent_id: u128,
    message: &data::Message,
) -> Result<Option<u128>, StoreError> {
    if message.mode != data::MessageMode::Queue || message.origin != data::MessageOrigin::Client {
        return Ok(None);
    }
    let mut before = None;
    for record in queue(records, agent_id)?.rev() {
        let record = record?;
        let message = record.message.expect("queued message is pending");
        match (message.mode, message.origin) {
            (data::MessageMode::Queue, data::MessageOrigin::Client) => break,
            (data::MessageMode::Queue, data::MessageOrigin::ToolCall(_)) => {
                before = Some(record.position);
            }
            (data::MessageMode::Steer, _) => {}
        }
    }
    Ok(before)
}

/// Indexes a pending message before the message at a position, or at the end of the queue, and
/// returns its position.
///
/// The messages from that position on each move one place later, as far as needed to make room.
/// The caller stores the message with its position.
pub fn place(
    records: &mut Records<Table<'_, &'static [u8], &'static [u8]>>,
    agent: &mut AgentRecord,
    id: u128,
    before: Option<u128>,
) -> Result<u128, StoreError> {
    let agent_id = agent.agent.id;
    let queue_key =
        |position: u128| records::key(records::QUEUE, agent_id, &position.to_be_bytes());
    let position = if let Some(position) = before {
        let mut end = position;
        while records.get::<u128>(&queue_key(end))?.is_some() {
            end = end
                .checked_add(1)
                .expect("message positions do not overflow");
        }
        for from in (position..end).rev() {
            let to = from
                .checked_add(1)
                .expect("message positions do not overflow");
            let message = records
                .get::<u128>(&queue_key(from))?
                .expect("queued message exists");
            records.remove(&queue_key(from))?;
            records.put(&queue_key(to), &message)?;
            let mut record = records
                .get::<MessageRecord>(&records::key(
                    records::MESSAGE,
                    agent_id,
                    &message.to_be_bytes(),
                ))?
                .expect("queued message exists");
            record.position = to;
            save(records, agent, record)?;
        }
        agent.next_position = agent.next_position.max(
            end.checked_add(1)
                .expect("message positions do not overflow"),
        );
        position
    } else {
        let position = agent.next_position;
        agent.next_position = position
            .checked_add(1)
            .expect("message positions do not overflow");
        position
    };
    records.put(&queue_key(position), &id)?;
    Ok(position)
}

/// Returns pending messages in queue order.
pub fn queue<T: ReadableTable<&'static [u8], &'static [u8]>>(
    records: &Records<T>,
    agent_id: u128,
) -> Result<impl DoubleEndedIterator<Item = Result<MessageRecord, StoreError>>, StoreError> {
    Ok(records
        .prefix::<u128>(&records::key(records::QUEUE, agent_id, &[]))?
        .map(move |id| {
            let key = records::key(records::MESSAGE, agent_id, &id?.to_be_bytes());
            Ok(records.get(&key)?.expect("queued message exists"))
        }))
}

/// Returns a pending message.
pub fn pending<T: ReadableTable<&'static [u8], &'static [u8]>>(
    records: &Records<T>,
    agent_id: u128,
    id: u128,
) -> Result<MessageRecord, StoreError> {
    records
        .get::<MessageRecord>(&records::key(records::MESSAGE, agent_id, &id.to_be_bytes()))?
        .filter(|record| record.message.is_some())
        .ok_or(StoreError::MessageNotPending)
}

/// Stores a message changed at the agent's revision.
fn save(
    records: &mut Records<Table<'_, &'static [u8], &'static [u8]>>,
    agent: &AgentRecord,
    mut record: MessageRecord,
) -> Result<(), StoreError> {
    records.change(
        agent.agent.id,
        records::MESSAGE,
        &record.id.to_be_bytes(),
        Some(record.revision),
        agent.revision,
    )?;
    record.revision = agent.revision;
    records.put(
        &records::key(records::MESSAGE, agent.agent.id, &record.id.to_be_bytes()),
        &record,
    )
}
