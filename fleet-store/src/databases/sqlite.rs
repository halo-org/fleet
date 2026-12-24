//! The host and the caller use different schemas. DELETE journals on both files let
//! SQLite commit them with a super-journal. The caller cannot attach or create TEMP objects.

#[cfg(test)]
mod tests;

use super::{DatabaseResult, StoreError};
use core::{fmt::Write as _, time::Duration};
use rusqlite::{
    Batch, Connection, Error, ErrorCode, OpenFlags, OptionalExtension as _, Statement,
    config::DbConfig,
    fallible_iterator::FallibleIterator as _,
    ffi,
    hooks::{AuthAction, AuthContext, Authorization},
    limits::Limit,
    types::{Value as Parameter, ValueRef},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use std::{
    collections::BTreeSet,
    path::Path,
    sync::{Arc, Mutex},
    time::Instant,
};

const MAX_RESULT: usize = 96 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    database: String,
    sql: String,
    #[serde(default)]
    params: Vec<Value>,
    #[serde(default)]
    wait: bool,
}

pub struct Query {
    pub database: u128,
    pub fingerprint: [u8; 32],
    pub sql: String,
    pub params: Vec<Parameter>,
    pub wait: bool,
}

#[derive(Debug)]
pub enum Outcome {
    Wait(Access),
    Complete(DatabaseResult, Option<Access>),
}

#[derive(Debug, Default)]
pub struct Access {
    reads: BTreeSet<String>,
    writes: BTreeSet<String>,
    schema: bool,
    broad: bool,
}

enum Failure {
    Invalid(String),
    Storage(Error),
}

impl From<Error> for StoreError {
    fn from(error: Error) -> Self {
        Self::Sqlite(error)
    }
}

impl From<Error> for Failure {
    fn from(error: Error) -> Self {
        if let Error::SqlInputError { msg, .. } = error {
            return Self::Invalid(msg);
        }
        match error.sqlite_error_code() {
            Some(
                ErrorCode::Unknown
                | ErrorCode::ConstraintViolation
                | ErrorCode::AuthorizationForStatementDenied
                | ErrorCode::OperationInterrupted
                | ErrorCode::OutOfMemory
                | ErrorCode::TooBig
                | ErrorCode::TypeMismatch
                | ErrorCode::ParameterOutOfRange,
            ) => Self::Invalid(error.to_string()),
            _ => Self::Storage(error),
        }
    }
}

impl Query {
    pub fn parse(input: &str) -> Result<Self, String> {
        let Input {
            database,
            sql,
            params,
            wait,
        } = serde_json::from_str(input).map_err(|error| error.to_string())?;
        let database = database
            .strip_prefix("fleet://db/")
            .filter(|id| {
                id.len() == 32
                    && id
                        .bytes()
                        .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
            })
            .and_then(|id| u128::from_str_radix(id, 16).ok())
            .ok_or("Expected a fleet://db/ URI.")?;
        if sql.contains('\0') || params.len() > 1024 {
            return Err("NUL in SQL or more than 1024 parameters.".into());
        }
        let params = params
            .into_iter()
            .map(|value| {
                Ok(match value {
                    Value::Null => Parameter::Null,
                    Value::Bool(value) => Parameter::Integer(i64::from(value)),
                    Value::String(value) => Parameter::Text(value),
                    Value::Number(value) => match value.as_i64() {
                        Some(value) => Parameter::Integer(value),
                        None if value.is_f64() => {
                            Parameter::Real(value.as_f64().expect("real number"))
                        }
                        None => return Err("Integer outside the signed 64-bit range."),
                    },
                    _ => return Err("Parameters must be JSON scalars."),
                })
            })
            .collect::<Result<_, _>>()?;
        Ok(Self {
            database,
            fingerprint: Sha256::digest(input).into(),
            sql,
            params,
            wait,
        })
    }
}

pub fn open(path: Option<&Path>, create: bool) -> Result<Connection, StoreError> {
    let mut flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    if create {
        flags |= OpenFlags::SQLITE_OPEN_CREATE;
    }
    let db = path.map_or_else(Connection::open_in_memory, |path| {
        Connection::open_with_flags(path.join("main"), flags)
    })?;
    db.busy_timeout(Duration::ZERO)?;
    db.set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)?;
    db.set_db_config(DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA, false)?;
    db.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_ATTACH_CREATE, create)?;
    db.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_FTS3_TOKENIZER, false)?;
    // SAFETY: This new connection has no outstanding statements. A null keep-list removes
    // all registered virtual table modules, including eponymous tables like dbstat.
    let handle = unsafe { db.handle() };
    // SAFETY: The connection owns the live handle for the entire call.
    let code = unsafe { ffi::sqlite3_drop_modules(handle, core::ptr::null_mut()) };
    if code != ffi::SQLITE_OK {
        return Err(Error::SqliteFailure(ffi::Error::new(code), None).into());
    }
    db.execute_batch(
        "PRAGMA hard_heap_limit=134217728; PRAGMA temp_store=MEMORY;
        PRAGMA foreign_keys=ON; PRAGMA main.journal_mode=DELETE; PRAGMA main.synchronous=EXTRA;
        PRAGMA main.max_page_count=32768; PRAGMA main.cache_size=-2048;",
    )?;
    let receipts = path.map_or_else(|| ":memory:".into(), |path| path.join("receipts"));
    db.execute(
        "ATTACH DATABASE ? AS private",
        [receipts
            .to_str()
            .ok_or(StoreError::Conflict("database paths must be UTF-8"))?],
    )?;
    db.execute_batch(
        "PRAGMA private.journal_mode=DELETE; PRAGMA private.synchronous=EXTRA;
        PRAGMA private.max_page_count=16384; PRAGMA private.cache_size=-512;",
    )?;
    if create {
        db.execute_batch("BEGIN IMMEDIATE; PRAGMA main.user_version=1;
            CREATE TABLE IF NOT EXISTS private.receipts(key BLOB PRIMARY KEY, result TEXT NOT NULL) WITHOUT ROWID;
            COMMIT;")?;
    }
    for (limit, value) in [
        (Limit::SQLITE_LIMIT_LENGTH, 1024 * 1024),
        (Limit::SQLITE_LIMIT_SQL_LENGTH, 64 * 1024),
        (Limit::SQLITE_LIMIT_COLUMN, 128),
        (Limit::SQLITE_LIMIT_EXPR_DEPTH, 40),
        (Limit::SQLITE_LIMIT_COMPOUND_SELECT, 16),
        (Limit::SQLITE_LIMIT_VDBE_OP, 50_000),
        (Limit::SQLITE_LIMIT_FUNCTION_ARG, 64),
        (Limit::SQLITE_LIMIT_ATTACHED, 1),
        (Limit::SQLITE_LIMIT_LIKE_PATTERN_LENGTH, 512),
        (Limit::SQLITE_LIMIT_VARIABLE_NUMBER, 1024),
        (Limit::SQLITE_LIMIT_TRIGGER_DEPTH, 8),
        (Limit::SQLITE_LIMIT_WORKER_THREADS, 0),
        (Limit::SQLITE_LIMIT_PARSER_DEPTH, 128),
        (Limit::SQLITE_LIMIT_SCHEMA, 512),
        (Limit::SQLITE_LIMIT_TRIGGER_STEPS, 32),
        (Limit::SQLITE_LIMIT_CTES, 16),
    ] {
        db.set_limit(limit, value)?;
    }
    Ok(db)
}

impl Access {
    pub fn affected(&self, changes: &Self) -> bool {
        changes.schema
            || changes.broad
            || self.broad
            || changes.writes.is_empty()
            || self.reads.is_empty()
            || !self.reads.is_disjoint(&changes.writes)
            || !self.writes.is_disjoint(&changes.writes)
            || self.reads.iter().any(|name| name.starts_with("sqlite_"))
    }

    fn authorize(&mut self, context: AuthContext<'_>) -> Authorization {
        use AuthAction as A;
        if context.database_name == Some("temp")
            && self.schema
            && matches!(
                context.action,
                A::Read {
                    table_name: "sqlite_temp_master",
                    ..
                } | A::Update {
                    table_name: "sqlite_temp_master",
                    ..
                }
            )
        {
            return Authorization::Allow;
        }
        if context.database_name.is_some_and(|name| name != "main") {
            return Authorization::Deny;
        }
        match context.action {
            A::Select | A::Recursive => (),
            A::Function { function_name } if safe_function(function_name) => (),
            A::Read { table_name, .. } if !table_name.eq_ignore_ascii_case("receipts") => {
                self.broad |= !track(&mut self.reads, table_name);
            }
            A::Insert { table_name } | A::Delete { table_name } | A::Update { table_name, .. }
                if !table_name.eq_ignore_ascii_case("receipts") =>
            {
                self.broad |= !track(&mut self.writes, table_name);
            }
            A::CreateTable { table_name }
            | A::DropTable { table_name }
            | A::CreateIndex { table_name, .. }
            | A::DropIndex { table_name, .. }
            | A::CreateTrigger { table_name, .. }
            | A::DropTrigger { table_name, .. }
            | A::AlterTable {
                database_name: "main",
                table_name,
            } if !table_name.eq_ignore_ascii_case("receipts") => self.schema = true,
            A::CreateView { .. } | A::DropView { .. } | A::Reindex { .. } => self.schema = true,
            _ => return Authorization::Deny,
        }
        Authorization::Allow
    }
}

/// Fall back to database-wide invalidation rather than retain unbounded schema names.
fn track(tables: &mut BTreeSet<String>, name: &str) -> bool {
    if tables.len() >= 64 || name.len() > 128 {
        return false;
    }
    tables.insert(name.to_ascii_lowercase());
    true
}

fn safe_function(name: &str) -> bool {
    const FUNCTIONS: &str = "
        abs char coalesce concat concat_ws format glob hex if ifnull iif instr length like
        likelihood likely lower ltrim max min nullif octet_length printf quote random
        randomblob replace round rtrim sign substr substring trim typeof unhex unicode unistr
        unistr_quote unlikely upper zeroblob avg count group_concat string_agg sum total
        row_number rank dense_rank percent_rank cume_dist ntile lag lead first_value
        last_value nth_value current_time current_date current_timestamp date time datetime
        julianday unixepoch strftime timediff -> ->> json json_array json_array_length
        json_error_position json_extract json_group_array json_group_object json_insert
        json_object json_patch json_pretty json_quote json_remove json_replace json_set
        json_type json_valid jsonb jsonb_array jsonb_extract jsonb_group_array
        jsonb_group_object jsonb_insert jsonb_object jsonb_patch jsonb_remove jsonb_replace
        jsonb_set sqlite_rename_column sqlite_rename_table sqlite_rename_test
        sqlite_rename_quotefix sqlite_drop_column";
    FUNCTIONS
        .split_ascii_whitespace()
        .any(|function| function.eq_ignore_ascii_case(name))
}

pub fn execute(db: &mut Connection, key: &[u8; 32], query: &Query) -> Result<Outcome, StoreError> {
    db.execute_batch("BEGIN IMMEDIATE")?;
    let outcome = transaction(db, key, query);
    if !db.is_autocommit() {
        db.execute_batch("ROLLBACK")?;
    }
    outcome
}

fn transaction(db: &mut Connection, key: &[u8; 32], query: &Query) -> Result<Outcome, StoreError> {
    let receipt = db
        .query_row(
            "SELECT result FROM private.receipts WHERE key=?",
            [key.as_slice()],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(result) = receipt {
        return Ok(Outcome::Complete(DatabaseResult::Rows(result), None));
    }
    let before = db.total_changes();
    let access = Arc::new(Mutex::new(Access::default()));
    let capture = access.clone();
    db.authorizer(Some(move |context: AuthContext<'_>| {
        capture.lock().expect("authorizer").authorize(context)
    }))?;
    let start = Instant::now();
    let mut budget = 5000_u32;
    db.progress_handler(
        1000,
        Some(move || {
            budget = budget.saturating_sub(1);
            budget == 0 || start.elapsed() > Duration::from_millis(250)
        }),
    )?;
    let result = run(db, query);
    db.progress_handler(0, None::<fn() -> bool>)?;
    db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>)?;
    let access = Arc::into_inner(access)
        .expect("authorizer removed")
        .into_inner()
        .expect("authorizer");
    let outcome = match result {
        Err(Failure::Storage(error)) => return Err(error.into()),
        Err(Failure::Invalid(message)) => {
            Outcome::Complete(DatabaseResult::Rejected(message), None)
        }
        Ok(None) => Outcome::Wait(access),
        Ok(Some(result)) => {
            let changed =
                access.schema || !access.writes.is_empty() || before != db.total_changes();
            if db.is_autocommit() {
                return Err(StoreError::Conflict("SQL transaction ended unexpectedly"));
            }
            db.execute(
                "INSERT INTO private.receipts VALUES(?,?)",
                (key.as_slice(), &result),
            )?;
            match db.execute_batch("COMMIT") {
                Ok(()) => {
                    return Ok(Outcome::Complete(
                        DatabaseResult::Rows(result),
                        changed.then_some(access),
                    ));
                }
                Err(error) if error.sqlite_error_code() == Some(ErrorCode::ConstraintViolation) => {
                    Outcome::Complete(DatabaseResult::Rejected(error.to_string()), None)
                }
                Err(error) => return Err(error.into()),
            }
        }
    };
    Ok(outcome)
}

fn run(db: &Connection, query: &Query) -> Result<Option<String>, Failure> {
    let mut params = query.params.iter();
    let mut batch = Batch::new(db, &query.sql);
    let mut result = None;
    let mut count = 0_u32;
    let mut remaining = MAX_RESULT;
    while let Some(mut statement) = batch.next()? {
        count = count.saturating_add(1);
        if count > 64 {
            return Err(Failure::Invalid("At most 64 SQL statements.".into()));
        }
        if query.wait && (count != 1 || statement.column_count() == 0) {
            return Err(Failure::Invalid(
                "wait needs one statement that returns rows.".into(),
            ));
        }
        for index in 1..=statement.parameter_count() {
            let value = params
                .next()
                .ok_or_else(|| Failure::Invalid("Missing SQL parameter.".into()))?;
            statement.raw_bind_parameter(index, value)?;
        }
        result = rows(&mut statement, &mut remaining, query.wait)?;
    }
    if count == 0 || params.next().is_some() {
        return Err(Failure::Invalid("Empty SQL or extra parameters.".into()));
    }
    Ok(result)
}

fn rows(
    statement: &mut Statement<'_>,
    remaining: &mut usize,
    wait: bool,
) -> Result<Option<String>, Failure> {
    let columns = statement
        .column_names()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let mut cursor = statement.raw_query();
    let mut rows = Vec::new();
    let too_large = || Failure::Invalid("SQL result exceeds 1000 rows or 96 KiB.".into());
    while let Some(row) = cursor.next()? {
        if rows.len() >= 1000 {
            return Err(too_large());
        }
        let mut values = Vec::new();
        for index in 0..columns.len() {
            let value = match row.get_ref(index)? {
                ValueRef::Null => Value::Null,
                ValueRef::Integer(n) => n.into(),
                ValueRef::Real(n) if n.is_finite() => n.into(),
                ValueRef::Real(_) => return Err(Failure::Invalid("Non-finite number.".into())),
                ValueRef::Text(bytes) => core::str::from_utf8(bytes)
                    .map_err(|_| Failure::Invalid("Invalid UTF-8 text.".into()))?
                    .into(),
                ValueRef::Blob(bytes) => {
                    if bytes.len().saturating_mul(2) > *remaining {
                        return Err(too_large());
                    }
                    let mut hex = String::new();
                    for byte in bytes {
                        write!(hex, "{byte:02x}").expect("string write");
                    }
                    json!({"hex": hex})
                }
            };
            *remaining = remaining
                .checked_sub(value.to_string().len())
                .ok_or_else(too_large)?;
            values.push(value);
        }
        rows.push(values);
    }
    if wait && rows.is_empty() {
        return Ok(None);
    }
    let result = json!({"columns":columns,"rows":rows}).to_string();
    if result.len() > MAX_RESULT {
        return Err(too_large());
    }
    Ok(Some(result))
}
