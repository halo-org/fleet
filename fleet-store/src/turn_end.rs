//! A driving call owns the ID receipts. Nested edits stay with the attempt until a
//! checkpoint or successful output commits them to an unfinished caller's receipt.

use crate::{StoreError, tool_access_records};
#[cfg(any(feature = "tool-access", feature = "tool-calls"))]
use crate::{records::Records, tool_access_records::Receipt};
#[cfg(any(feature = "tool-access", feature = "tool-calls"))]
use redb::Table;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Default, Serialize, Deserialize)]
pub struct Requests {
    receipts: BTreeMap<String, String>,
    provisional: BTreeSet<String>,
    active: BTreeSet<String>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Edits {
    requests: BTreeSet<String>,
    withdrawals: BTreeSet<String>,
}

impl Edits {
    pub fn is_empty(&self) -> bool {
        self.requests.is_empty() && self.withdrawals.is_empty()
    }

    #[cfg(any(feature = "tool-access", feature = "tool-calls"))]
    pub fn merge(&mut self, edits: Self) {
        self.requests.extend(edits.requests);
        self.withdrawals.extend(edits.withdrawals);
    }
}

pub fn key(agent: u128, call: &str) -> Result<Vec<u8>, StoreError> {
    tool_access_records::key(agent, &(call, "turn_end"))
}

impl Requests {
    pub fn active(&self) -> bool {
        !self.active.is_empty()
    }

    #[cfg(feature = "tool-calls")]
    pub fn request(&mut self, key: String, nested: bool) -> Result<String, StoreError> {
        if let Some(id) = self.receipts.get(&key) {
            return Ok(id.clone());
        }
        if self.receipts.len() >= 256 {
            return Err(StoreError::Conflict("turn request limit reached"));
        }
        let mut bytes = [0; 16];
        getrandom::fill(&mut bytes).map_err(StoreError::Random)?;
        let id = format!("{:032x}", u128::from_be_bytes(bytes));
        self.receipts.insert(key, id.clone());
        if nested {
            self.provisional.insert(id.clone());
        } else {
            self.active.insert(id.clone());
        }
        Ok(id)
    }

    #[cfg(feature = "tool-calls")]
    pub fn withdraw(&mut self, id: &str, nested: bool) -> Result<(), StoreError> {
        if !self.receipts.values().any(|known| known == id) {
            return Err(StoreError::Conflict("unknown turn request"));
        }
        if !nested {
            self.retire(id);
        }
        Ok(())
    }

    #[cfg(any(feature = "tool-access", feature = "tool-calls"))]
    fn retire(&mut self, id: &str) {
        self.active.remove(id);
        self.provisional.remove(id);
    }
}

#[cfg(feature = "tool-calls")]
impl Edits {
    pub fn request(&mut self, id: String) {
        self.requests.insert(id);
    }

    pub fn withdraw(&mut self, id: String) {
        self.withdrawals.insert(id);
    }
}

#[cfg(any(feature = "tool-calls", feature = "tool-access"))]
pub fn pending(
    records: &Records<Table<'_, &'static [u8], &'static [u8]>>,
    agent: u128,
    call: &str,
    path: &[(u64, String)],
) -> Result<(Vec<u8>, Receipt), StoreError> {
    let ((generation, name), parent) = path.split_last().ok_or(StoreError::ScopeClosed)?;
    let key = tool_access_records::key(agent, &(call, parent, name))?;
    let receipt = records
        .get::<Receipt>(&key)?
        .filter(|receipt| receipt.generation == *generation && receipt.output.is_none())
        .ok_or(StoreError::ScopeClosed)?;
    Ok((key, receipt))
}

#[cfg(feature = "tool-access")]
pub fn apply(
    records: &mut Records<Table<'_, &'static [u8], &'static [u8]>>,
    agent: u128,
    call: &str,
    path: &[(u64, String)],
    edits: Edits,
) -> Result<(), StoreError> {
    if edits.is_empty() {
        return Ok(());
    }
    if path.is_empty() {
        let key = key(agent, call)?;
        let mut requests = records
            .get::<Requests>(&key)?
            .ok_or(StoreError::UnsupportedFormat)?;
        for id in edits.withdrawals {
            requests.retire(&id);
        }
        for id in edits.requests {
            if requests.provisional.remove(&id) {
                requests.active.insert(id);
            }
        }
        records.put(&key, &requests)
    } else {
        let (key, mut receipt) = pending(records, agent, call, path)?;
        receipt.turn_end.merge(edits);
        let size = tool_access_records::key(agent, &(call,))?;
        tool_access_records::replace(records, &size, &key, &serde_json::to_vec(&receipt)?, 0)
    }
}
