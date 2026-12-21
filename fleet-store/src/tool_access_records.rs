//! Receipts and state of tool access within driving calls, maintained with all feature sets.
//!
//! Keys are the agent ID and a JSON array: `[call]` for the scope's stored size, `[call, keys]`
//! for the state of the call made through the keys, and `[call, keys, key]` for a receipt. The
//! keys are pairs of the generation a call started in and its key. A state is stored after the
//! caller's nonzero generation as eight big-endian bytes. An initial zero (never written by
//! legacy saves) instead encodes [zero, generation, metadata length, metadata, state].

use crate::{
    Store, StoreError, data,
    records::{self, Records},
};
use fleet_core::{AgentId, ToolCallId};
use redb::{ReadableDatabase as _, ReadableTable as _, Table};

/// A receipt, state or size of tool access within a driving call, keyed by the agent.
pub const TOOL_ACCESS: u8 = 26;

#[derive(serde::Serialize, serde::Deserialize)]
pub struct Receipt {
    pub request: [u8; 32],
    pub generation: u64,
    pub output: Option<data::ToolOutput>,
    /// The key, tool and input needed to interrupt an unfinished invocation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending: Option<data::ToolCall>,
}

impl Store {
    /// Returns a pending tool call's private checkpoint, including during interruption.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::ScopeClosed`] for an absent or resolved call.
    pub async fn tool_checkpoint(
        &self,
        agent: AgentId,
        call: &ToolCallId,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        Ok(read(self, agent, call, &[]).await?.map(|(state, _)| state))
    }
}

pub async fn read(
    store: &Store,
    agent: AgentId,
    call: &ToolCallId,
    keys: &[(u64, String)],
) -> Result<Option<(Vec<u8>, Vec<u8>)>, StoreError> {
    let agent = u128::from(agent);
    let call = call.to_string();
    let key = key(agent, &(&call, keys))?;
    store
        .worker()
        .call(move |worker| {
            let transaction = worker.database.begin_read()?;
            let records = Records(transaction.open_table(records::RECORDS)?);
            if records
                .get::<String>(&records::key(records::PENDING_TOOL, agent, call.as_bytes()))?
                .is_none()
            {
                return Err(StoreError::ScopeClosed);
            }
            records
                .0
                .get(key.as_slice())?
                .map(|value| {
                    let (_, state, metadata) = checkpoint(value.value())?;
                    Ok((state.to_vec(), metadata.to_vec()))
                })
                .transpose()
        })
        .await
}

/// Removes the receipts and state of a driving call.
pub fn remove(
    records: &mut Records<Table<'_, &'static [u8], &'static [u8]>>,
    agent: u128,
    call: &str,
) -> Result<(), StoreError> {
    let prefix = prefix(agent, &(call,))?;
    records.0.retain_in(
        prefix.as_slice()..records::prefix_end(&prefix).as_slice(),
        |_, _| false,
    )?;
    Ok(())
}

/// Returns the key of a JSON array of the agent's tool access.
pub fn key(agent: u128, value: &impl serde::Serialize) -> Result<Vec<u8>, StoreError> {
    Ok(records::key(
        TOOL_ACCESS,
        agent,
        serde_json::to_string(value)?.as_bytes(),
    ))
}

/// Returns the key of a JSON array without its closing brackets.
///
/// This is the prefix of arrays that extend the array and of arrays whose last array extends its
/// last array.
pub fn prefix(agent: u128, value: &impl serde::Serialize) -> Result<Vec<u8>, StoreError> {
    let mut key = key(agent, value)?;
    while key.pop_if(|byte| *byte == b']').is_some() {}
    Ok(key)
}

/// Replaces the checkpoint and accounts for it and any forgotten receipts.
pub fn save(
    records: &mut Records<Table<'_, &'static [u8], &'static [u8]>>,
    size: &[u8],
    key: &[u8],
    state: &[u8],
    removed: u64,
    metadata: &[u8],
    budget: u64,
) -> Result<(), StoreError> {
    let previous = records.0.get(key)?;
    let (generation, _, attached) = previous
        .as_ref()
        .map_or(Ok((0, &[][..], &[][..])), |value| checkpoint(value.value()))?;
    if !metadata.is_empty() && !attached.is_empty() && metadata != attached {
        return Err(StoreError::IdempotencyConflict);
    }
    let metadata = if metadata.is_empty() {
        attached
    } else {
        metadata
    };
    if len(metadata).saturating_add(len(state)) > budget {
        return Err(StoreError::BudgetExceeded);
    }
    let generation = generation.saturating_add(1).to_be_bytes();
    let value = if metadata.is_empty() {
        [generation.as_slice(), state].concat()
    } else {
        [
            &[0; 8][..],
            &generation,
            &len(metadata).to_be_bytes(),
            metadata,
            state,
        ]
        .concat()
    };
    let framed = !metadata.is_empty();
    drop(previous);
    if framed && records.get::<u32>(&[])? != Some(u32::MAX) {
        records.put(&[], &u32::MAX)?;
    }
    replace(records, size, key, &value, removed)
}

/// Replaces a checkpoint or receipt, updating the driving call's stored size.
pub fn replace(
    records: &mut Records<Table<'_, &'static [u8], &'static [u8]>>,
    size: &[u8],
    key: &[u8],
    value: &[u8],
    mut removed: u64,
) -> Result<(), StoreError> {
    if let Some(previous) = records.0.insert(key, value)? {
        removed = removed
            .saturating_add(len(key))
            .saturating_add(len(previous.value()));
    }
    let bytes = records
        .get::<u64>(size)?
        .unwrap_or(0)
        .saturating_sub(removed)
        .saturating_add(len(key))
        .saturating_add(len(value));
    records.put(size, &bytes)
}

/// Returns the generation of the caller with the given state key.
pub fn generation<T: redb::ReadableTable<&'static [u8], &'static [u8]>>(
    records: &Records<T>,
    key: &[u8],
) -> Result<u64, StoreError> {
    records
        .0
        .get(key)?
        .map_or(Ok(0), |value| Ok(checkpoint(value.value())?.0))
}

pub fn checkpoint(value: &[u8]) -> Result<(u64, &[u8], &[u8]), StoreError> {
    let invalid = || StoreError::UnsupportedFormat;
    let (generation, state) = value.split_first_chunk().ok_or_else(invalid)?;
    let generation = u64::from_be_bytes(*generation);
    if generation != 0 {
        return Ok((generation, state, &[]));
    }
    let (generation, rest) = state.split_first_chunk().ok_or_else(invalid)?;
    let (length, rest) = rest.split_first_chunk().ok_or_else(invalid)?;
    let length = usize::try_from(u64::from_be_bytes(*length)).map_err(|_| invalid())?;
    let (metadata, state) = rest.split_at_checked(length).ok_or_else(invalid)?;
    if metadata.is_empty() || *generation == [0; 8] {
        return Err(invalid());
    }
    Ok((u64::from_be_bytes(*generation), state, metadata))
}

pub fn len(value: &[u8]) -> u64 {
    u64::try_from(value.len()).expect("stored values fit in u64")
}

/// Moves format 13 resume values to the driving calls' private checkpoints.
pub fn migrate_checkpoints(
    records: &mut Records<Table<'_, &'static [u8], &'static [u8]>>,
) -> Result<(), StoreError> {
    #[derive(serde::Deserialize)]
    struct Transition {
        resume: Option<String>,
    }
    #[derive(serde::Deserialize)]
    struct Legacy {
        detach: Option<Transition>,
        suspension: Option<Transition>,
    }
    let pending = records
        .0
        .range([records::PENDING_TOOL].as_slice()..[records::PENDING_TOOL + 1].as_slice())?
        .map(|entry| {
            let (key, value) = entry?;
            let (_, suffix) = key
                .value()
                .split_first()
                .ok_or(StoreError::UnsupportedFormat)?;
            let (agent, _) = suffix
                .split_first_chunk()
                .ok_or(StoreError::UnsupportedFormat)?;
            Ok((
                u128::from_be_bytes(*agent),
                serde_json::from_slice::<String>(value.value())?,
            ))
        })
        .collect::<Result<Vec<_>, StoreError>>()?;
    for (agent, call) in pending {
        let record_key = records::key(records::TOOL_CALL, agent, call.as_bytes());
        let legacy = records
            .get::<Legacy>(&record_key)?
            .ok_or(StoreError::UnsupportedFormat)?;
        if let Some(old) = legacy.suspension.or(legacy.detach) {
            if let Some(resume) = old.resume {
                let keys: &[(u64, String)] = &[];
                let state = key(agent, &(&call, keys))?;
                if generation(records, &state)? != 0 {
                    return Err(StoreError::UnsupportedFormat);
                }
                let size = key(agent, &(&call,))?;
                save(records, &size, &state, resume.as_bytes(), 0, &[], u64::MAX)?;
            }
            let record = records
                .get::<records::ToolCallRecord>(&record_key)?
                .ok_or(StoreError::UnsupportedFormat)?;
            records.put(&record_key, &record)?;
        }
    }
    Ok(())
}
