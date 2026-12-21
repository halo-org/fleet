//! Suspended tool calls and their wake times, maintained with all feature sets.

use crate::{
    Store, StoreError, Topic,
    records::{self, AgentRecord, Records, ToolCallRecord, ToolCallSuspension},
};
use redb::{ReadableDatabase as _, Table};
use std::collections::BTreeMap;

/// A suspended tool call's wake time, keyed by its time, agent and call.
const WAKE: u8 = 31;

/// Suspends the tool call until `until` and returns whether it waits for a wake time.
///
/// A time at or before `now` makes the call immediately runnable.
pub fn suspend(
    records: &mut Records<Table<'_, &'static [u8], &'static [u8]>>,
    agent: &mut AgentRecord,
    call: &mut ToolCallRecord,
    until: u64,
    now: u64,
) -> Result<bool, StoreError> {
    remove(records, agent, call)?;
    call.prepared = false;
    call.suspension = Some(ToolCallSuspension { until });
    if until <= now {
        return Ok(false);
    }
    records.put(
        &wake_key(until, agent.agent.id, &call.call.id),
        &(agent.agent.id, call.call.id.clone(), until),
    )?;
    agent.suspended_tool_calls.insert(call.call.id.clone());
    Ok(true)
}

/// Removes the call's suspension and its wake time, if it is waiting for one.
pub fn remove(
    records: &mut Records<Table<'_, &'static [u8], &'static [u8]>>,
    agent: &mut AgentRecord,
    call: &mut ToolCallRecord,
) -> Result<(), StoreError> {
    let waiting = agent.suspended_tool_calls.remove(&call.call.id);
    if let Some(suspension) = call.suspension.take() && waiting
    {
        records.remove(&wake_key(suspension.until, agent.agent.id, &call.call.id))?;
    }
    Ok(())
}

/// Removes the wake times of the agent's suspended tool calls.
pub fn remove_all(
    records: &mut Records<Table<'_, &'static [u8], &'static [u8]>>,
    agent: &AgentRecord,
) -> Result<(), StoreError> {
    for call_id in &agent.suspended_tool_calls {
        let call = records
            .get::<ToolCallRecord>(&records::key(
                records::TOOL_CALL,
                agent.agent.id,
                call_id.as_bytes(),
            ))?
            .ok_or(StoreError::UnsupportedFormat)?;
        if let Some(suspension) = call.suspension {
            records.remove(&wake_key(suspension.until, agent.agent.id, call_id))?;
        }
    }
    Ok(())
}

/// Wakes the tool calls whose times are at or before `now`.
///
/// Returns the agents to wake and whether they have an interrupt intent. Stalled agents are not
/// woken until their stall is cleared.
pub fn wake(
    records: &mut Records<Table<'_, &'static [u8], &'static [u8]>>,
    now: u64,
) -> Result<BTreeMap<u128, bool>, StoreError> {
    let end = if now == u64::MAX {
        vec![WAKE + 1]
    } else {
        [&[WAKE], now.saturating_add(1).to_be_bytes().as_slice()].concat()
    };
    let due = records
        .range::<(u128, String, u64)>(&[WAKE], &end)?
        .collect::<Result<Vec<_>, _>>()?;
    let mut woken = BTreeMap::new();
    for (id, call_id, until) in due {
        records.remove(&wake_key(until, id, &call_id))?;
        let Some(mut agent) = records.get::<AgentRecord>(&records::key(records::AGENT, id, &[]))?
        else {
            continue;
        };
        let call = records.get::<ToolCallRecord>(&records::key(
            records::TOOL_CALL,
            id,
            call_id.as_bytes(),
        ))?;
        let is_current = call
            .and_then(|call| call.suspension)
            .is_some_and(|suspension| suspension.until == until);
        if !is_current || !agent.suspended_tool_calls.remove(&call_id) {
            continue;
        }
        records.save_agent(&agent)?;
        if agent.stalled.is_none() {
            woken.insert(id, agent.interrupt_intent);
        }
    }
    Ok(woken)
}

fn wake_key(until: u64, id: u128, call_id: &str) -> Vec<u8> {
    [
        &[WAKE],
        until.to_be_bytes().as_slice(),
        id.to_be_bytes().as_slice(),
        call_id.as_bytes(),
    ]
    .concat()
}

impl Store {
    /// Wakes suspended tool calls whose times have passed, including while no clients are
    /// connected.
    ///
    /// # Errors
    /// Returns an error if the store cannot commit the wakes.
    pub async fn wake_tool_calls(&self, now: u64) -> Result<(), StoreError> {
        self.worker()
            .call(move |worker| {
                let transaction = worker.database.begin_write()?;
                let woken = wake(&mut Records(transaction.open_table(records::RECORDS)?), now)?;
                transaction.commit()?;
                for (id, interrupt) in woken {
                    worker.notify_wake(id, interrupt);
                }
                Ok(())
            })
            .await
    }

    /// Reads the next wake time of a suspended tool call in Unix milliseconds.
    ///
    /// # Errors
    /// Returns an error if the store cannot be read.
    pub async fn next_tool_call_wake(&self) -> Result<Option<u64>, StoreError> {
        self.worker()
            .call(|worker| {
                let transaction = worker.database.begin_read()?;
                let records = Records(transaction.open_table(records::RECORDS)?);
                let first = records
                    .prefix::<(u128, String, u64)>(&[WAKE])?
                    .next()
                    .transpose()?;
                Ok(first.map(|(_, _, until)| until))
            })
            .await
    }

    /// Registers immediately for earlier tool call wake times. Register before reading
    /// `next_tool_call_wake`.
    pub fn tool_call_wake_changed(&self) -> impl Future<Output = ()> + Send + use<> {
        self.listeners().listen(Topic::ToolCallWakes)
    }
}

impl Store {
    /// Prototype only: park an already detached call, with no alarm record.
    pub async fn hold(&self, owner: u128, id: String) -> Result<(), StoreError> {
        self.worker().call(move |w| w.mutate(owner, |records, agent| {
            let key = records::key(records::TOOL_CALL, owner, id.as_bytes());
            let mut call = records.get::<ToolCallRecord>(&key)?.unwrap();
            assert!(call.is_async() && call.resolved_at.is_none());
            remove(records, agent, &mut call)?;
            call.prepared = false;
            agent.suspended_tool_calls.insert(id);
            records.put(&key, &call)
        })).await
    }
}
