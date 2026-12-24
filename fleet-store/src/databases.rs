//! One serial executor per store, independent of the agent store worker. Only this executor
//! touches SQLite, including for cleanup. Checking a wait and parking it are one operation.

mod catalog;
mod sqlite;

use self::sqlite::{Access, Outcome, Query};
use crate::{Store, StoreError, database_records::Cleanup};
use core::time::Duration;
use fleet_core::{AgentId, ToolCallId};
use futures_channel::oneshot;
use sha2::{Digest as _, Sha256};
use std::{
    collections::{BTreeMap, VecDeque},
    fs,
    path::{Path, PathBuf},
    sync::{Arc, mpsc},
    thread,
};

/// One operation per tool call, including calls made through tool access.
pub enum DatabaseRequest {
    /// Create a database owned by the calling agent.
    Create,
    /// Run a JSON request with database, SQL, optional positional parameters and wait flag.
    Sql(String),
}

/// A completed database tool operation.
#[derive(Debug, PartialEq, Eq)]
pub enum DatabaseResult {
    /// A new database's bearer URI.
    Created(String),
    /// Columns and rows as JSON.
    Rows(String),
    /// An invalid request or unavailable database.
    Rejected(String),
}

const UNAVAILABLE: &str = "Database not found or deleted.";
const MAX_INPUT: usize = 64 * 1024;

pub struct Handle {
    sender: mpsc::Sender<Command>,
    thread: Option<thread::JoinHandle<()>>,
    next: u64,
    jobs: Arc<()>,
}

struct Registration {
    id: u64,
    sender: mpsc::Sender<Command>,
    result: oneshot::Receiver<Result<DatabaseResult, StoreError>>,
}

enum Command {
    Run(Box<Job>),
    Cancel(u64),
    Cleanup,
    Stop,
}

struct Job {
    _slot: Arc<()>,
    id: u64,
    caller: Caller,
    query: Option<Query>,
    reply: oneshot::Sender<Result<DatabaseResult, StoreError>>,
}

struct Caller {
    agent: u128,
    driver: String,
    key: [u8; 32],
}

struct Waiter {
    job: Box<Job>,
    access: Access,
    dirty: bool,
}

struct Executor {
    store: Arc<redb::Database>,
    directory: Option<PathBuf>,
    connections: BTreeMap<u128, rusqlite::Connection>,
    waiters: BTreeMap<u64, Waiter>,
    ready: VecDeque<u64>,
}

impl Store {
    /// Runs a database operation scoped to a driving call and its nested path.
    /// Dropping the future unregisters a wait but cannot undo an in-flight write.
    ///
    /// # Errors
    /// Returns an error if the call is closing or the store cannot run the operation.
    pub async fn database(
        &self,
        agent: AgentId,
        driver: ToolCallId,
        keys: &[(u64, String)],
        request: DatabaseRequest,
    ) -> Result<DatabaseResult, StoreError> {
        let agent = u128::from(agent);
        let key = Sha256::digest(serde_json::to_vec(&(agent, driver.as_ref(), keys))?).into();
        let caller = Caller {
            agent,
            driver: driver.to_string(),
            key,
        };
        let query = match request {
            DatabaseRequest::Create => None,
            DatabaseRequest::Sql(input) => {
                if input.len() > MAX_INPUT {
                    return Ok(DatabaseResult::Rejected("SQL input exceeds 64 KiB.".into()));
                }
                match Query::parse(&input) {
                    Ok(query) => Some(query),
                    Err(message) => return Ok(DatabaseResult::Rejected(message)),
                }
            }
        };
        let mut registration = self
            .worker()
            .call(move |worker| worker.databases.submit(caller, query))
            .await?;
        (&mut registration.result)
            .await
            .map_err(|_| StoreError::Closed)?
    }
}

impl Handle {
    pub fn new(store: Arc<redb::Database>, path: Option<&Path>) -> Result<Self, StoreError> {
        let directory = path.map(|path| path.with_added_extension("databases"));
        let (sender, receiver) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("fleet-sql".into())
            .spawn(move || {
                Executor {
                    store,
                    directory,
                    connections: BTreeMap::new(),
                    waiters: BTreeMap::new(),
                    ready: VecDeque::new(),
                }
                .run(&receiver);
            })
            .map_err(StoreError::Io)?;
        Ok(Self {
            sender,
            thread: Some(thread),
            next: 0,
            jobs: Arc::default(),
        })
    }

    fn submit(&mut self, caller: Caller, query: Option<Query>) -> Result<Registration, StoreError> {
        if Arc::strong_count(&self.jobs) > 4096 {
            return Err(StoreError::BudgetExceeded);
        }
        let id = self.next;
        self.next = id.checked_add(1).expect("registration IDs do not overflow");
        let (reply, result) = oneshot::channel();
        let job = Job {
            _slot: self.jobs.clone(),
            id,
            caller,
            query,
            reply,
        };
        self.sender
            .send(Command::Run(Box::new(job)))
            .map_err(|_| StoreError::Closed)?;
        Ok(Registration {
            id,
            sender: self.sender.clone(),
            result,
        })
    }

    pub fn cleanup(&self) {
        drop(self.sender.send(Command::Cleanup));
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        drop(self.sender.send(Command::Cancel(self.id)));
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        drop(self.sender.send(Command::Stop));
        if let Some(thread) = self.thread.take() {
            drop(thread.join());
        }
    }
}

impl Executor {
    fn run(&mut self, receiver: &mpsc::Receiver<Command>) {
        let mut cleanup = true;
        loop {
            if cleanup {
                cleanup = match self.cleanup() {
                    Ok(()) => false,
                    Err(error) => {
                        eprintln!("Could not clean up agent databases: {error}");
                        true
                    }
                };
            }
            let command = if let Some(id) = self.ready.pop_front() {
                if let Some(waiter) = self.waiters.remove(&id) {
                    self.run_job(waiter.job);
                }
                let Ok(command) = receiver.try_recv() else {
                    continue;
                };
                command
            } else if cleanup {
                let Ok(command) = receiver.recv_timeout(Duration::from_secs(5)) else {
                    continue;
                };
                command
            } else {
                let Ok(command) = receiver.recv() else { return };
                command
            };
            match command {
                Command::Run(job) => self.run_job(job),
                Command::Cancel(id) => {
                    self.waiters.remove(&id);
                }
                Command::Cleanup => cleanup = true,
                Command::Stop => return,
            }
        }
    }

    fn run_job(&mut self, job: Box<Job>) {
        if job.reply.is_canceled() {
            return;
        }
        let Some(query) = job.query.as_ref() else {
            drop(job.reply.send(self.create(&job.caller)));
            return;
        };
        let id = query.database;
        let result = match self.execute(&job.caller, query) {
            Ok(Outcome::Wait(access)) => {
                if self.waiters.len() < 2048 {
                    self.waiters.insert(
                        job.id,
                        Waiter {
                            job,
                            access,
                            dirty: false,
                        },
                    );
                    return;
                }
                Ok(DatabaseResult::Rejected("Too many database waits.".into()))
            }
            Ok(Outcome::Complete(result, changes)) => {
                if let Some(changes) = changes {
                    self.invalidate(id, Some(&changes));
                }
                Ok(result)
            }
            Err(error) => Err(error),
        };
        drop(job.reply.send(result));
    }

    fn invalidate(&mut self, id: u128, changes: Option<&Access>) {
        for (&key, waiter) in &mut self.waiters {
            if !waiter.dirty
                && waiter
                    .job
                    .query
                    .as_ref()
                    .is_some_and(|query| query.database == id)
                && changes.is_none_or(|changes| waiter.access.affected(changes))
            {
                self.ready.push_back(key);
                waiter.dirty = true;
            }
        }
    }

    fn connection(&mut self, id: u128) -> Result<&mut rusqlite::Connection, StoreError> {
        if !self.connections.contains_key(&id) {
            let path = self.path(id).ok_or(StoreError::UnsupportedFormat)?;
            self.connections.clear();
            self.connections
                .insert(id, sqlite::open(Some(&path), false)?);
        }
        Ok(self.connections.get_mut(&id).expect("connection opened"))
    }

    fn path(&self, id: u128) -> Option<PathBuf> {
        self.directory
            .as_ref()
            .map(|directory| directory.join(format!("{id:032x}")))
    }

    fn execute(&mut self, caller: &Caller, query: &Query) -> Result<Outcome, StoreError> {
        if !self.register(caller, query)? {
            return Ok(Outcome::Complete(
                DatabaseResult::Rejected(UNAVAILABLE.into()),
                None,
            ));
        }
        let result = sqlite::execute(self.connection(query.database)?, &caller.key, query);
        if result.is_err() {
            if self.directory.is_some() {
                self.connections.clear();
            }
            self.invalidate(query.database, None);
        }
        result
    }

    fn clean(&mut self, batch: &[Cleanup]) -> Result<(), StoreError> {
        match *batch.first().expect("nonempty cleanup batch") {
            Cleanup::Database(id) => {
                self.invalidate(id, None);
                self.connections.remove(&id);
                if let Some(path) = self.path(id)
                    && let Err(error) = fs::remove_dir_all(path)
                    && error.kind() != std::io::ErrorKind::NotFound
                {
                    return Err(StoreError::Io(error));
                }
            }
            Cleanup::Receipt(id, _) => {
                if self.active(id)? {
                    let transaction = self.connection(id)?.transaction()?;
                    {
                        let mut delete =
                            transaction.prepare("DELETE FROM private.receipts WHERE key=?")?;
                        for receipt in batch {
                            let Cleanup::Receipt(_, key) = receipt else {
                                unreachable!("only receipts are batched");
                            };
                            delete.execute([key.as_slice()])?;
                        }
                    }
                    transaction.commit()?;
                }
            }
        }
        Ok(())
    }
}
