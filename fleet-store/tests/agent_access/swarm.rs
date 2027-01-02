//! Scratch: parent-defined SQL templates, not a plugin or a security boundary.
//! Run `cargo test --locked -p fleet-store --features databases --test agent_access swarm`.

use super::*;
use fleet_store::{DatabaseRequest, DatabaseResult};
use serde_json::{Value, json};

async fn spawn(store: &Store, key: &str, name: &str) -> AgentId {
    let owner = store
        .agent_task_access(1.into(), "drive".into())
        .nested(vec![(0, "script".into())]);
    let (_, id) = owner
        .spawn_task(key, name, &role(), &JsonObject::new(), Some("work"))
        .await
        .unwrap();
    answer(store, id, vec![call("worker")]).await;
    id
}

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

// Keys here stand in for nested tool paths under a live driver.
async fn sql(
    store: &Store,
    uri: &str,
    agent: AgentId,
    key: &str,
    text: &str,
    params: Value,
) -> Value {
    let driver = if agent == 1.into() { "drive" } else { "worker" };
    let request = json!({"database": uri, "sql": text, "params": params});
    let result = store
        .database(
            agent,
            driver.into(),
            &[(0, key.into())],
            DatabaseRequest::Sql(request.to_string()),
        )
        .await
        .unwrap();
    let DatabaseResult::Rows(rows) = result else {
        panic!("{result:?}")
    };
    serde_json::from_str::<Value>(&rows).unwrap()["rows"].take()
}

mod work {
    use super::*;

    // Parent program. Only the trusted adapter supplies the URI, operation key and caller ID.
    const CLAIM: &str = "
        UPDATE jobs SET owner=?, epoch=epoch+1
        WHERE id=(SELECT min(id) FROM jobs WHERE owner IS NULL)
          AND EXISTS(SELECT 1 FROM grants WHERE agent=?)
          AND NOT EXISTS(SELECT 1 FROM jobs WHERE owner=? AND answer IS NULL);
        SELECT id, epoch FROM jobs WHERE owner=? AND answer IS NULL";
    const SUBMIT: &str = "
        UPDATE jobs SET answer=? WHERE id=? AND epoch=? AND owner=? AND answer IS NULL;
        SELECT id FROM jobs WHERE id=? AND epoch=? AND owner=? AND answer=?";

    pub(super) struct Tools<'a> {
        store: &'a Store,
        uri: &'a str,
        agent: AgentId,
    }

    impl<'a> Tools<'a> {
        pub(super) fn bind(store: &'a Store, uri: &'a str, agent: AgentId) -> Self {
            Self { store, uri, agent }
        }

        pub(super) async fn claim(&self, key: &str) -> Value {
            let who = u128::from(self.agent).to_string();
            sql(
                self.store,
                self.uri,
                self.agent,
                key,
                CLAIM,
                json!([who, who, who, who]),
            )
            .await
        }

        pub(super) async fn submit(&self, key: &str, job: &Value, answer: &str) -> Value {
            let who = u128::from(self.agent).to_string();
            let (id, epoch) = (&job[0], &job[1]);
            sql(
                self.store,
                self.uri,
                self.agent,
                key,
                SUBMIT,
                json!([answer, id, epoch, who, id, epoch, who, answer]),
            )
            .await
        }
    }
}

async fn stop_child(store: &Store, id: AgentId) {
    let owner = store
        .agent_task_access(1.into(), "drive".into())
        .nested(vec![(0, "script".into())]);
    let mut stop = pin!(owner.stop_task(id));
    assert!(stop.as_mut().now_or_never().is_none());
    store.reconcile_agent_scopes().await.unwrap();
    let latest = store.agent_state(id).await.unwrap().unwrap().latest_event;
    store
        .settle_interrupt(id, latest, &[result("worker")])
        .await
        .unwrap();
    store.reconcile_agent_scopes().await.unwrap();
    ready(stop);
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one scratch scenario across two restarts"
)]
fn scoped_workers() {
    futures_executor::block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store");
        let store = Store::open(&path).unwrap();
        root(&store).await;
        let uri = create(&store).await;
        let a = spawn(&store, "a", "first").await;
        let b = spawn(&store, "b", "second").await;
        let c = spawn(&store, "c", "reserve").await;
        let parent = 1.into();
        let name = |agent: AgentId| u128::from(agent).to_string();
        sql(&store, &uri, parent, "setup", "
            CREATE TABLE grants(agent TEXT PRIMARY KEY);
            INSERT INTO grants VALUES(?),(?);
            CREATE TABLE jobs(id INTEGER PRIMARY KEY, owner TEXT, epoch INTEGER DEFAULT 0, answer TEXT);
            INSERT INTO jobs(id) VALUES(1),(2)", json!([name(a), name(b)])).await;
        let tools = |id| work::Tools::bind(&store, &uri, id);
        assert_eq!(tools(c).claim("denied").await, json!([]));
        let (first, second) =
            futures_util::future::join(tools(a).claim("claim"), tools(b).claim("claim")).await;
        let mut ids = [
            first[0][0].as_u64().unwrap(),
            second[0][0].as_u64().unwrap(),
        ];
        ids.sort_unstable();
        assert_eq!(ids, [1, 2]);
        assert_eq!(
            tools(b).submit("foreign", &first[0], "bad").await,
            json!([])
        );
        drop(store);

        let store = Store::open(&path).unwrap();
        assert_eq!(create(&store).await, uri);
        let tools = |id| work::Tools::bind(&store, &uri, id);
        assert_eq!(tools(a).claim("claim").await, first);
        stop_child(&store, a).await;
        let d = spawn(&store, "d", "first").await;
        assert_ne!(a, d);
        sql(
            &store,
            &uri,
            parent,
            "grant",
            "INSERT INTO grants VALUES(?),(?)",
            json!([name(c), name(d)]),
        )
        .await;
        assert_eq!(tools(d).claim("still_owned").await, json!([]));
        let revoke = "DELETE FROM grants WHERE agent=?;
            UPDATE jobs SET owner=NULL WHERE owner=? AND answer IS NULL RETURNING id";
        for (old, new, claimed) in [(a, d, &first), (b, c, &second)] {
            let freed = sql(
                &store,
                &uri,
                parent,
                &name(old),
                revoke,
                json!([name(old), name(old)]),
            )
            .await;
            assert_eq!(freed, json!([[claimed[0][0]]]));
            if old == b {
                assert_eq!(tools(b).claim("revoked").await, json!([]));
                assert_eq!(tools(d).claim("fresh").await, json!([[first[0][0], 2]]));
            }
            let next = tools(new).claim("take").await;
            assert_eq!(next, json!([[claimed[0][0], 2]]));
            assert_eq!(
                tools(new).submit("wrong_epoch", &claimed[0], "bad").await,
                json!([])
            );
        }
        assert_eq!(tools(b).claim("claim").await, second);
        assert_eq!(tools(b).submit("late", &second[0], "late").await, json!([]));
        let job = json!([second[0][0], 2]);
        let other = json!([first[0][0], 2]);
        assert_eq!(
            tools(d).submit("finish", &other, "done").await,
            json!([[other[0]]])
        );
        // Discard the acknowledgment after commit. No tool result or final turn is recorded.
        drop(tools(c).submit("finish", &job, "done").await);
        drop(store);

        let store = Store::open(&path).unwrap();
        let results = sql(
            &store,
            &uri,
            parent,
            "collect",
            "SELECT id,answer FROM jobs ORDER BY id",
            json!([]),
        )
        .await;
        assert_eq!(results, json!([[1, "done"], [2, "done"]]));
        let worker = work::Tools::bind(&store, &uri, c);
        assert_eq!(
            worker.submit("finish", &job, "done").await,
            json!([[job[0]]])
        );
        assert_eq!(
            worker.submit("fresh", &job, "done").await,
            json!([[job[0]]])
        );
        assert_eq!(worker.submit("change", &job, "oops").await, json!([]));
    });
}

#[test]
fn direct_bearer() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        root(&store).await;
        let uri = create(&store).await;
        let a = spawn(&store, "a", "first").await;
        let b = spawn(&store, "b", "second").await;
        sql(&store, &uri, 1.into(), "setup", "CREATE TABLE jobs(id INTEGER PRIMARY KEY, owner TEXT, answer TEXT); INSERT INTO jobs(id) VALUES(1),(2)", json!([])).await;
        let claim = "UPDATE jobs SET owner=? WHERE id=(SELECT min(id) FROM jobs WHERE owner IS NULL) RETURNING id";
        for (key, id) in [("claim", 1), ("claim", 1), ("fresh", 2)] {
            assert_eq!(
                sql(&store, &uri, a, key, claim, json!(["first"])).await,
                json!([[id]])
            );
        }
        let forged = sql(
            &store,
            &uri,
            b,
            "forge",
            "UPDATE jobs SET answer='not mine' WHERE owner='first' RETURNING id",
            json!([]),
        )
        .await;
        assert_eq!(forged.as_array().unwrap().len(), 2);
        let remaining = sql(
            &store,
            &uri,
            b,
            "erase",
            "DELETE FROM jobs; SELECT count(*) FROM jobs",
            json!([]),
        )
        .await;
        assert_eq!(remaining, json!([[0]]));
    });
}
