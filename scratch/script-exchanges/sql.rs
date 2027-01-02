use super::*;
use fleet_store::{DatabaseRequest, DatabaseResult};
use serde_json::{Value, json};

#[test]
fn sql_correlates_script_replies_but_does_not_follow_the_task_lifetime() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        root(&store).await;
        let owner = store.tool_call_access(1.into(), "drive".into());
        owner.bind("browser").await.unwrap();
        let created = store
            .database(1.into(), "drive".into(), &[], DatabaseRequest::Create)
            .await
            .unwrap();
        let DatabaseResult::Created(database) = created else {
            panic!("{created:?}")
        };
        let sql = async |driver: &str, key: &str, statement: &str, wait: bool| {
            let input = json!({"database": database, "sql": statement, "wait": wait});
            let result = store
                .database(
                    1.into(),
                    driver.into(),
                    &[(0, key.into())],
                    DatabaseRequest::Sql(input.to_string()),
                )
                .await
                .unwrap();
            let DatabaseResult::Rows(rows) = result else {
                panic!("{result:?}")
            };
            serde_json::from_str::<Value>(&rows).unwrap()["rows"].clone()
        };
        sql(
            "drive",
            "init",
            "CREATE TABLE inbox(id INTEGER PRIMARY KEY, op TEXT);
             CREATE TABLE replies(id INTEGER PRIMARY KEY, answer TEXT)",
            false,
        )
        .await;
        let take = "DELETE FROM inbox WHERE id=(SELECT min(id) FROM inbox) RETURNING id, op";
        let mut first = pin!(sql("drive", "claim", take, true));
        assert!(first.as_mut().now_or_never().is_none());
        sql(
            "other",
            "submit",
            "INSERT INTO inbox VALUES (1,'open'),(2,'title'),(3,'back')",
            false,
        )
        .await;
        assert_eq!(first.await, json!([[1, "open"]]));
        assert_eq!(
            sql("drive", "claim", take, true).await,
            json!([[1, "open"]])
        );
        assert_eq!(
            sql("drive", "next", take, true).await,
            json!([[2, "title"]])
        );

        let reply = "SELECT answer FROM replies WHERE id=1";
        let mut waiting = pin!(sql("other", "wait", reply, true));
        assert!(waiting.as_mut().now_or_never().is_none());
        sql("drive", "b", "INSERT INTO replies VALUES (2,'Docs')", false).await;
        assert!(waiting.as_mut().now_or_never().is_none());
        sql("drive", "a", "INSERT INTO replies VALUES (1,'ok')", false).await;
        assert_eq!(waiting.await, json!([["ok"]]));

        let last = "SELECT answer FROM replies WHERE id=3";
        let mut orphan = pin!(sql("other", "orphan", last, true));
        assert!(orphan.as_mut().now_or_never().is_none());
        store
            .append_tool_result(1.into(), &result("drive"))
            .await
            .unwrap();
        let row = sql("other", "check", "SELECT op FROM inbox", false).await;
        assert_eq!(row, json!([["back"]]));
        assert!(orphan.as_mut().now_or_never().is_none());
        sql(
            "other",
            "rescue",
            "INSERT INTO replies VALUES (3,'closed')",
            false,
        )
        .await;
        assert_eq!(orphan.await, json!([["closed"]]));
    });
}
