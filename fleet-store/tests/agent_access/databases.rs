use super::*;
use fleet_store::{DatabaseRequest, DatabaseResult};
use serde_json::{Value, json};

async fn create(store: &Store) -> String {
    let result = store
        .database(1.into(), "drive".into(), &[], DatabaseRequest::Create)
        .await
        .unwrap();
    let DatabaseResult::Created(uri) = result else {
        panic!("{result:?}")
    };
    uri
}

async fn sql(store: &Store, key: &str, input: Value) -> Value {
    let request = DatabaseRequest::Sql(input.to_string());
    let result = store
        .database(1.into(), "other".into(), &[(0, key.into())], request)
        .await
        .unwrap();
    let DatabaseResult::Rows(rows) = result else {
        panic!("{result:?}")
    };
    serde_json::from_str(&rows).unwrap()
}

#[test]
fn claims_replay_after_restart_and_receipts_expire_only_with_the_driver() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    futures_executor::block_on(async {
        let store = Store::open(&path).unwrap();
        root(&store).await;
        let database = create(&store).await;
        assert_eq!(database.len(), "fleet://db/".len() + 32);
        let setup = json!({
            "database":database,
            "sql":"CREATE TABLE jobs(id INTEGER PRIMARY KEY); INSERT INTO jobs VALUES(?), (?)",
            "params":[1, 2]
        });
        sql(&store, "setup", setup).await;
        let claim = json!({
            "database":database,
            "sql":"DELETE FROM jobs WHERE id=(SELECT min(id) FROM jobs) RETURNING id",
            "wait":true
        });
        let first = sql(&store, "claim", claim.clone()).await;
        drop(store);

        let store = Store::open(&path).unwrap();
        assert_eq!(create(&store).await, database);
        store
            .append_tool_result(1.into(), &result("drive"))
            .await
            .unwrap();
        let owned = store
            .list_databases(1.into(), "other".into())
            .await
            .unwrap();
        let closed = store
            .list_databases(1.into(), "drive".into())
            .await
            .unwrap_err();
        assert_eq!(owned, [database.as_str()]);
        assert_matches!(closed, StoreError::ScopeClosed);
        let replay = sql(&store, "claim", claim.clone()).await;
        let second = sql(&store, "next", claim).await;
        assert_eq!(first["rows"], json!([[1]]));
        assert_eq!(replay, first);
        assert_eq!(second["rows"], json!([[2]]));
        store
            .append_tool_result(1.into(), &result("other"))
            .await
            .unwrap();
        drop(store);
        let id = database.strip_prefix("fleet://db/").unwrap();
        let receipts = rusqlite::Connection::open(
            path.with_added_extension("databases")
                .join(id)
                .join("receipts"),
        )
        .unwrap();
        let count: i64 = receipts
            .query_row("SELECT count(*) FROM receipts", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 0);
    });
}

#[test]
fn a_reserved_database_is_not_listed_until_creation_succeeds() {
    futures_executor::block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store");
        let store = Store::open(&path).unwrap();
        root(&store).await;
        let databases = path.with_added_extension("databases");
        std::fs::write(&databases, []).unwrap();
        let error = store
            .database(1.into(), "drive".into(), &[], DatabaseRequest::Create)
            .await
            .unwrap_err();
        let before = store
            .list_databases(1.into(), "other".into())
            .await
            .unwrap();

        std::fs::remove_file(databases).unwrap();
        let database = create(&store).await;
        let after = store
            .list_databases(1.into(), "other".into())
            .await
            .unwrap();

        assert_matches!(error, StoreError::Io(_));
        assert_eq!(before, [] as [String; 0]);
        assert_eq!(after, [database]);
    });
}

#[test]
fn competing_claims_reevaluate_after_each_commit() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        root(&store).await;
        let database = create(&store).await;
        sql(
            &store,
            "setup",
            json!({
                "database": database,
                "sql": "CREATE TABLE jobs(id INTEGER PRIMARY KEY)"
            }),
        )
        .await;
        let claim = json!({
            "database": database,
            "sql": "DELETE FROM jobs WHERE id=(SELECT min(id) FROM jobs) RETURNING id",
            "wait": true
        });
        let mut a = pin!(sql(&store, "a", claim.clone()));
        let mut b = pin!(sql(&store, "b", claim.clone()));
        assert!(a.as_mut().now_or_never().is_none());
        assert!(b.as_mut().now_or_never().is_none());
        sql(
            &store,
            "insert",
            json!({
                "database": database,
                "sql": "INSERT INTO jobs VALUES (1), (2)"
            }),
        )
        .await;
        let a = a.await;
        let b = b.await;
        let replay = sql(&store, "b", claim).await;
        let mut ids = [
            a["rows"][0][0].as_u64().unwrap(),
            b["rows"][0][0].as_u64().unwrap(),
        ];
        ids.sort_unstable();
        assert_eq!(ids, [1, 2]);
        assert_eq!(b, replay);
    });
}

#[test]
fn dropping_a_wait_unregisters_it_and_restart_rechecks_pending_input() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    futures_executor::block_on(async {
        let store = Store::open(&path).unwrap();
        root(&store).await;
        let database = create(&store).await;
        sql(
            &store,
            "setup",
            json!({"database":database,"sql":"CREATE TABLE jobs(id)"}),
        )
        .await;
        let claim = json!({"database":database,"sql":"DELETE FROM jobs RETURNING id","wait":true});
        let mut pending = Box::pin(sql(&store, "pending", claim.clone()));
        assert!(pending.as_mut().now_or_never().is_none());
        sql(
            &store,
            "barrier",
            json!({"database":database,"sql":"SELECT 1"}),
        )
        .await;
        drop(pending);
        drop(store);

        let store = Store::open(&path).unwrap();
        let mut cancelled = Box::pin(sql(&store, "cancelled", claim.clone()));
        let mut pending = Box::pin(sql(&store, "pending", claim));
        assert!(cancelled.as_mut().now_or_never().is_none());
        assert!(pending.as_mut().now_or_never().is_none());
        sql(
            &store,
            "barrier2",
            json!({"database":database,"sql":"SELECT 1"}),
        )
        .await;
        drop(cancelled);
        sql(
            &store,
            "insert",
            json!({"database":database,"sql":"INSERT INTO jobs VALUES(7)"}),
        )
        .await;
        let claimed = pending.await;
        assert_eq!(claimed["rows"], json!([[7]]));
    });
}

#[test]
fn deletion_revokes_a_bearer_in_an_unrelated_tree_and_ends_its_wait() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    futures_executor::block_on(async {
        let store = Store::open(&path).unwrap();
        root(&store).await;
        let other = Agent {
            id: 2.into(),
            role: role(),
            extensions: JsonObject::new(),
        };
        store
            .create_agent("other", &other, Some(&person(2)))
            .await
            .unwrap();
        store.consume_messages(other.id, None, true).await.unwrap();
        store
            .append_model_response(other.id, 0.into(), true, &response(vec![call("worker")]))
            .await
            .unwrap();
        let database = create(&store).await;
        sql(
            &store,
            "setup",
            json!({"database":database,"sql":"CREATE TABLE jobs(id)"}),
        )
        .await;
        let input = json!({"database":database,"sql":"SELECT * FROM jobs","wait":true});
        let request = || DatabaseRequest::Sql(input.to_string());
        let mut wait = pin!(store.database(other.id, "worker".into(), &[], request()));
        assert!(wait.as_mut().now_or_never().is_none());
        sql(
            &store,
            "barrier",
            json!({"database":database,"sql":"SELECT 1"}),
        )
        .await;
        assert!(wait.as_mut().now_or_never().is_none());
        let owned = store
            .list_databases(other.id, "worker".into())
            .await
            .unwrap();
        assert_eq!(owned, [] as [String; 0]);
        store.delete_agent(1.into()).await.unwrap();
        let deleted = store
            .list_databases(1.into(), "drive".into())
            .await
            .unwrap_err();
        assert_matches!(deleted, StoreError::AgentNotFound);
        let result = wait.await.unwrap();
        assert_matches!(result, DatabaseResult::Rejected(_));
        let retry = store
            .database(other.id, "worker".into(), &[], request())
            .await
            .unwrap();
        assert_eq!(retry, result);
        assert_eq!(
            std::fs::read_dir(path.with_added_extension("databases"))
                .unwrap()
                .count(),
            0
        );
    });
}

#[test]
#[ignore = "indexed waiter benchmark; run with --ignored --nocapture"]
fn thousand_indexed_waits() {
    use std::time::Instant;
    futures_executor::block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("store")).unwrap();
        root(&store).await;
        let database = create(&store).await;
        sql(
            &store,
            "setup",
            json!({"database":database,"sql":"CREATE TABLE jobs(id INTEGER PRIMARY KEY)"}),
        )
        .await;
        let start = Instant::now();
        let job = async |id: u32| {
            let input = json!({"database":database,"sql":"SELECT id FROM jobs WHERE id=?","params":[id],"wait":true});
            sql(&store, &id.to_string(), input).await
        };
        let mut waits = (0..1000).map(|id| Box::pin(job(id))).collect::<Vec<_>>();
        for wait in &mut waits {
            assert!(wait.as_mut().now_or_never().is_none());
        }
        sql(
            &store,
            "barrier",
            json!({"database":database,"sql":"SELECT 1"}),
        )
        .await;
        eprintln!("register: {} us", start.elapsed().as_micros());
        let start = Instant::now();
        sql(
            &store,
            "insert",
            json!({"database":database,"sql":"INSERT INTO jobs VALUES(999)"}),
        )
        .await;
        let last = waits.pop().unwrap().await;
        eprintln!("insert to last match: {} us", start.elapsed().as_micros());
        assert_eq!(last["rows"], json!([[999]]));
        for wait in &mut waits {
            assert!(wait.as_mut().now_or_never().is_none());
        }
    });
}
