//! Receipts and state of tool access within driving calls, maintained with all feature sets.
//!
//! Keys are the agent ID and a JSON array: `[call]` for the scope's stored size, `[call, keys]`
//! for the state of the call made through the keys, and `[call, keys, key]` for a receipt. The
//! keys are pairs of the generation a call started in and its key. A state is stored after the
//! caller's generation as eight big-endian bytes.

use crate::{
    StoreError,
    records::{self, Records},
};
use redb::Table;

/// A receipt, state or size of tool access within a driving call, keyed by the agent.
pub const TOOL_ACCESS: u8 = 26;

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
