//! Ownership and pending SQLite work. Deletion and call resolution maintain these indexes
//! even when the store is opened without SQL support.

use crate::{
    StoreError,
    records::{self, Records},
};
use redb::Table;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

pub const DATABASE: u8 = 36;
pub const CREATED: u8 = 37;
pub const OPERATION: u8 = 38;
pub const CLEANUP: u8 = 39;

type Index<'a> = Records<Table<'a, &'static [u8], &'static [u8]>>;

#[derive(Serialize, Deserialize)]
pub struct Operation {
    pub database: u128,
    pub key: [u8; 32],
    pub fingerprint: [u8; 32],
}

#[derive(Serialize, Deserialize)]
pub enum Cleanup {
    Database(u128),
    Receipt(u128, [u8; 32]),
}

impl Cleanup {
    pub fn key(&self) -> Vec<u8> {
        match self {
            Self::Database(id) => records::key(CLEANUP, *id, &[]),
            Self::Receipt(id, key) => records::key(CLEANUP, *id, key),
        }
    }
}

pub fn driver(agent: u128, call: &str) -> Vec<u8> {
    records::key(OPERATION, agent, &Sha256::digest(call.as_bytes()))
}

pub fn finish(records: &mut Index<'_>, prefix: &[u8]) -> Result<(), StoreError> {
    let operations = records
        .prefix::<Operation>(prefix)?
        .collect::<Result<Vec<_>, _>>()?;
    if !operations.is_empty() {
        for op in operations {
            let cleanup = Cleanup::Receipt(op.database, op.key);
            records.put(&cleanup.key(), &cleanup)?;
        }
        records
            .0
            .retain_in(prefix..records::prefix_end(prefix).as_slice(), |_, _| false)?;
    }
    Ok(())
}

pub fn delete(records: &mut Index<'_>, agent: u128) -> Result<(), StoreError> {
    finish(records, &records::key(OPERATION, agent, &[]))?;
    let created = records
        .prefix::<u128>(&records::key(CREATED, agent, &[]))?
        .collect::<Result<Vec<_>, _>>()?;
    for id in created {
        records.remove(&records::key(DATABASE, id, &[]))?;
        let cleanup = Cleanup::Database(id);
        records.put(&cleanup.key(), &cleanup)?;
    }
    Ok(())
}
