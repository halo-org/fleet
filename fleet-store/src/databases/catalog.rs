//! The redb catalog reserves an operation before any SQLite work. A receipt can be
//! forgotten only once its driving call can no longer submit the operation.

use super::{Caller, DatabaseResult, Executor, Query};
use crate::{
    Store, StoreError,
    database_records::{self, CLEANUP, CREATED, Cleanup, DATABASE, Operation},
    records::{self, Records},
    scope_records::SCOPES,
};
use fleet_core::{AgentId, ToolCallId};
use redb::{ReadableDatabase as _, ReadableTable};
use std::fs;

impl Store {
    /// Lists the bearer URIs of ready databases created by the driving agent.
    ///
    /// # Errors
    /// Returns an error if the driving scope is closed or the catalog cannot be read.
    pub async fn list_databases(
        &self,
        agent: AgentId,
        driver: ToolCallId,
    ) -> Result<Vec<String>, StoreError> {
        let agent = u128::from(agent);
        self.worker()
            .call(move |worker| {
                let transaction = worker.database.begin_read()?;
                let records = Records(transaction.open_table(records::RECORDS)?);
                crate::agent_access::open_scope(
                    &records,
                    &transaction.open_table(SCOPES)?,
                    agent,
                    driver.as_ref(),
                )?
                .ok_or(StoreError::ScopeClosed)?;
                let mut uris = Vec::new();
                for id in records.prefix::<u128>(&records::key(CREATED, agent, &[]))? {
                    let id = id?;
                    if records
                        .get::<bool>(&records::key(DATABASE, id, &[]))?
                        .ok_or(StoreError::UnsupportedFormat)?
                    {
                        uris.push(uri(id));
                    }
                }
                uris.sort_unstable();
                Ok(uris)
            })
            .await
    }
}

fn uri(id: u128) -> String {
    format!("fleet://db/{id:032x}")
}

impl Caller {
    fn check<T: ReadableTable<&'static [u8], &'static [u8]>>(
        &self,
        records: &Records<T>,
        scopes: &impl ReadableTable<u128, &'static [u8]>,
    ) -> Result<(), StoreError> {
        crate::agent_access::open_scope(records, scopes, self.agent, &self.driver)?
            .ok_or(StoreError::ScopeClosed)?;
        Ok(())
    }

    fn operation(&self) -> Vec<u8> {
        let mut key = database_records::driver(self.agent, &self.driver);
        key.extend(self.key);
        key
    }
}

impl Executor {
    pub(super) fn create(&mut self, caller: &Caller) -> Result<DatabaseResult, StoreError> {
        let transaction = self.store.begin_write()?;
        let (id, ready) = {
            let mut records = Records(transaction.open_table(records::RECORDS)?);
            caller.check(&records, &transaction.open_table(SCOPES)?)?;
            let key = records::key(CREATED, caller.agent, &caller.key);
            if let Some(id) = records.get::<u128>(&key)? {
                (
                    id,
                    records
                        .get::<bool>(&records::key(DATABASE, id, &[]))?
                        .ok_or(StoreError::UnsupportedFormat)?,
                )
            } else {
                if records.get::<Operation>(&caller.operation())?.is_some() {
                    return Err(StoreError::IdempotencyConflict);
                }
                if records
                    .prefix::<bool>(&[DATABASE])?
                    .nth(127)
                    .transpose()?
                    .is_some()
                {
                    return Ok(DatabaseResult::Rejected("Database limit reached.".into()));
                }
                let mut bytes = [0; 16];
                getrandom::fill(&mut bytes).map_err(StoreError::Random)?;
                let id = u128::from_be_bytes(bytes);
                let database = records::key(DATABASE, id, &[]);
                if records.get::<bool>(&database)?.is_some()
                    || records
                        .prefix::<Cleanup>(&records::key(CLEANUP, id, &[]))?
                        .next()
                        .transpose()?
                        .is_some()
                {
                    return Err(StoreError::Conflict("database ID collision"));
                }
                records.put(&database, &false)?;
                records.put(&key, &id)?;
                (id, false)
            }
        };
        transaction.commit()?;
        if !ready {
            let path = self.path(id);
            if let Some(path) = &path {
                fs::create_dir_all(path).map_err(StoreError::Io)?;
                self.connections.clear();
            }
            let connection = super::sqlite::open(path.as_deref(), true)?;
            let transaction = self.store.begin_write()?;
            {
                let mut records = Records(transaction.open_table(records::RECORDS)?);
                let key = records::key(DATABASE, id, &[]);
                records.get::<bool>(&key)?.ok_or(StoreError::ScopeClosed)?;
                records.put(&key, &true)?;
            }
            transaction.commit()?;
            self.connections.insert(id, connection);
        }
        Ok(DatabaseResult::Created(uri(id)))
    }

    pub(super) fn active(&self, id: u128) -> Result<bool, StoreError> {
        let transaction = self.store.begin_read()?;
        let records = Records(transaction.open_table(records::RECORDS)?);
        Ok(records.get::<bool>(&records::key(DATABASE, id, &[]))? == Some(true))
    }

    pub(super) fn register(&self, caller: &Caller, query: &Query) -> Result<bool, StoreError> {
        let key = caller.operation();
        let database = records::key(DATABASE, query.database, &[]);
        {
            let transaction = self.store.begin_read()?;
            let records = Records(transaction.open_table(records::RECORDS)?);
            caller.check(&records, &transaction.open_table(SCOPES)?)?;
            if records.get::<bool>(&database)? != Some(true) {
                return Ok(false);
            }
            if let Some(previous) = records.get::<Operation>(&key)? {
                return if previous.database == query.database
                    && previous.fingerprint == query.fingerprint
                {
                    Ok(true)
                } else {
                    Err(StoreError::IdempotencyConflict)
                };
            }
            if records
                .get::<u128>(&records::key(CREATED, caller.agent, &caller.key))?
                .is_some()
            {
                return Err(StoreError::IdempotencyConflict);
            }
        }
        let transaction = self.store.begin_write()?;
        {
            let mut records = Records(transaction.open_table(records::RECORDS)?);
            caller.check(&records, &transaction.open_table(SCOPES)?)?;
            if records.get::<bool>(&database)? != Some(true) {
                return Ok(false);
            }
            records.put(
                &key,
                &Operation {
                    database: query.database,
                    key: caller.key,
                    fingerprint: query.fingerprint,
                },
            )?;
        }
        transaction.commit()?;
        Ok(true)
    }

    pub(super) fn cleanup(&mut self) -> Result<(), StoreError> {
        let pending = {
            let transaction = self.store.begin_read()?;
            let records = Records(transaction.open_table(records::RECORDS)?);
            records
                .prefix::<Cleanup>(&[CLEANUP])?
                .collect::<Result<Vec<_>, _>>()?
        };
        if pending.is_empty() {
            return Ok(());
        }
        let mut done = Vec::new();
        let mut result = Ok(());
        for group in pending.chunk_by(
            |a, b| matches!((a, b), (Cleanup::Receipt(x, _), Cleanup::Receipt(y, _)) if x == y),
        ) {
            for batch in group.chunks(128) {
                match self.clean(batch) {
                    Ok(()) => done.extend(batch.iter().map(Cleanup::key)),
                    Err(error) => result = Err(error),
                }
            }
        }
        let transaction = self.store.begin_write()?;
        {
            let mut records = Records(transaction.open_table(records::RECORDS)?);
            for key in done {
                records.remove(&key)?;
            }
        }
        transaction.commit()?;
        result
    }
}
