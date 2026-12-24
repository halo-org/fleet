use super::*;
use core::assert_matches;

fn run(sql: &str, wait: bool) -> Result<Outcome, StoreError> {
    let directory = tempfile::tempdir().unwrap();
    let mut db = open(Some(directory.path()), true)?;
    apply(&mut db, sql, wait)
}

fn apply(db: &mut Connection, sql: &str, wait: bool) -> Result<Outcome, StoreError> {
    let input = json!({
        "database": "fleet://db/0123456789abcdef0123456789abcdef",
        "sql": sql,
        "wait": wait
    });
    let query = Query::parse(&input.to_string()).unwrap();
    execute(db, &query.fingerprint, &query)
}

fn rejected(outcome: &Outcome, sql: &str) {
    assert_matches!(
        outcome,
        Outcome::Complete(DatabaseResult::Rejected(_), None),
        "{sql}"
    );
}

#[test]
fn no_filesystem_configuration_or_receipt_access() {
    let directory = tempfile::tempdir().unwrap();
    let mut db = open(Some(directory.path()), true).unwrap();
    apply(&mut db, "SELECT 1", false).unwrap();
    let file = directory.path().join("external");
    for sql in [
        &format!("ATTACH '{}' AS aux", file.display()),
        &format!("VACUUM INTO '{}'", file.display()),
        "DETACH private",
        "SELECT load_extension('oops')",
        "SELECT * FROM pragma_database_list",
        "SELECT * FROM dbstat('private')",
        "CREATE VIRTUAL TABLE f USING fts5(t)",
        "PRAGMA writable_schema = 1",
        "PRAGMA main.journal_mode=off",
        "SELECT * FROM PRIVATE.sqlite_master",
        "SELECT count(*) FROM ReCeIpTs",
        "SELECT EXISTS(SELECT 1 FROM private.receipts)",
        "DELETE FROM private.receipts",
        "UPDATE receipts SET result = 'oops'",
        "ALTER TABLE private.receipts RENAME TO visible",
        "DROP TABLE receipts",
        "CREATE TEMP TABLE receipts(x)",
        "CREATE TEMP TRIGGER t AFTER INSERT ON private.receipts BEGIN SELECT 1; END",
        "CREATE TRIGGER t AFTER INSERT ON receipts BEGIN SELECT 1; END",
        "CREATE VIEW v AS SELECT * FROM private.receipts",
        "SELECT 1; BEGIN",
        "COMMIT",
        "END",
        "SAVEPOINT nested",
        "ROLLBACK",
    ] {
        let outcome = apply(&mut db, sql, false).unwrap();
        rejected(&outcome, sql);
    }
    assert!(!file.exists());
    let receipts: i64 = db
        .query_row("SELECT count(*) FROM private.receipts", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(receipts, 1);
}

#[test]
fn zero_rows_roll_back_trigger_effects_and_track_dependencies() {
    let directory = tempfile::tempdir().unwrap();
    let mut db = open(Some(directory.path()), true).unwrap();
    let setup =
        "CREATE TABLE jobs(id INTEGER PRIMARY KEY); CREATE TABLE log(id); CREATE TABLE other(id);
        CREATE TRIGGER skip BEFORE INSERT ON jobs BEGIN
        INSERT INTO log VALUES(new.id); SELECT RAISE(IGNORE); END;";
    let result = apply(&mut db, setup, false).unwrap();
    assert_matches!(result, Outcome::Complete(DatabaseResult::Rows(_), _));
    let result = apply(&mut db, "INSERT INTO jobs VALUES(1) RETURNING id", true).unwrap();
    assert_matches!(result, Outcome::Wait(_));
    let count: i64 = db
        .query_row("SELECT count(*) FROM log", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 0);
    let Outcome::Wait(access) = apply(&mut db, "SELECT 1 FROM log LIMIT 1", true).unwrap() else {
        panic!()
    };
    for (sql, relevant) in [
        ("INSERT INTO other VALUES(1)", false),
        ("INSERT INTO jobs VALUES(1)", true),
        ("DROP TABLE other", true),
    ] {
        let Outcome::Complete(_, Some(changes)) = apply(&mut db, sql, false).unwrap() else {
            panic!("{sql}")
        };
        assert_eq!(access.affected(&changes), relevant, "{sql}");
    }
}

#[test]
fn schema_changes_views_and_foreign_keys() {
    let directory = tempfile::tempdir().unwrap();
    let mut db = open(Some(directory.path()), true).unwrap();
    let setup = "CREATE TABLE queues(id INTEGER PRIMARY KEY);
        CREATE TABLE jobs(queue REFERENCES queues(id) ON DELETE CASCADE);
        CREATE INDEX by_queue ON jobs(queue);
        ALTER TABLE jobs ADD COLUMN priority INTEGER DEFAULT 0;
        ALTER TABLE jobs RENAME COLUMN priority TO importance;
        CREATE VIEW backlog AS SELECT * FROM jobs;
        INSERT INTO queues VALUES (1);
        INSERT INTO jobs(queue) VALUES (1)";
    let result = apply(&mut db, setup, false).unwrap();
    assert_matches!(result, Outcome::Complete(DatabaseResult::Rows(_), _));
    let Outcome::Wait(wait) = apply(
        &mut db,
        "SELECT 1 WHERE NOT EXISTS(SELECT * FROM backlog)",
        true,
    )
    .unwrap() else {
        panic!()
    };
    let Outcome::Complete(_, Some(changes)) =
        apply(&mut db, "DELETE FROM queues WHERE id=1", false).unwrap()
    else {
        panic!()
    };
    assert!(wait.affected(&changes));
}

#[test]
fn a_failed_receipt_write_cannot_commit_a_claim() {
    let directory = tempfile::tempdir().unwrap();
    let mut db = open(Some(directory.path()), true).unwrap();
    let setup = "CREATE TABLE jobs(id INTEGER PRIMARY KEY); INSERT INTO jobs VALUES (1)";
    apply(&mut db, setup, false).unwrap();
    db.execute_batch("PRAGMA private.max_page_count=2").unwrap();
    let claim = "DELETE FROM jobs RETURNING id, hex(zeroblob(10000))";
    let result = apply(&mut db, claim, true);
    assert_matches!(result, Err(StoreError::Sqlite(_)));
    drop(db);

    let db = open(Some(directory.path()), false).unwrap();
    let id: i64 = db
        .query_row("SELECT id FROM jobs", [], |row| row.get(0))
        .unwrap();
    assert_eq!(id, 1);
}

#[test]
fn invalid_waits_and_expensive_queries_fail() {
    for sql in [
        "",
        "CREATE TABLE t(x)",
        "SELECT 1; SELECT 2",
        "SELECT 1 WHERE 0; SELECT 2",
    ] {
        rejected(&run(sql, true).unwrap(), sql);
    }
    for sql in [
        "SELECT randomblob(2000000)",
        "SELECT hex(zeroblob(50000))",
        "WITH RECURSIVE t(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM t) SELECT sum(x) FROM t",
        "WITH RECURSIVE t(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM t) SELECT * FROM t",
    ] {
        rejected(&run(sql, false).unwrap(), sql);
    }
}

#[test]
fn failures_roll_back_the_whole_batch_including_returning() {
    let directory = tempfile::tempdir().unwrap();
    let mut db = open(Some(directory.path()), true).unwrap();
    apply(&mut db, "CREATE TABLE jobs(id INTEGER PRIMARY KEY)", false).unwrap();
    for sql in [
        "INSERT INTO jobs VALUES (1); INSERT INTO jobs VALUES (1)",
        "INSERT INTO jobs VALUES (1); SELECT * FROM missing",
        "INSERT INTO jobs VALUES (1); COMMIT; SELECT 1",
        "INSERT INTO jobs VALUES (1) RETURNING zeroblob(100000)",
    ] {
        rejected(&apply(&mut db, sql, false).unwrap(), sql);
        let count: i64 = db
            .query_row("SELECT count(*) FROM jobs", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 0);
    }
}
