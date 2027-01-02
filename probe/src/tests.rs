use super::*;
use Field::{Caller, Fixed, Text, Tuple};
use fleet_js::{Call, Host as JsHost, Machine, Program, Status};
use futures_executor::block_on;

#[test]
fn scoped_sql_replays_across_restart_even_without_a_grant() {
    block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store");
        let store = Store::open(&path).unwrap();
        setup(&store).await;
        let child = spawn(&store, "a").await;
        let other = spawn(&store, "b").await;
        let DatabaseResult::Created(uri) = store
            .database(1.into(), "drive".into(), &[], DatabaseRequest::Create)
            .await
            .unwrap()
        else {
            panic!()
        };
        let host = Host::new(&store);
        host.grant(child,"v1",Binding{target:"sql",fields:vec![
            ("database",Fixed(uri)),
            ("sql",Fixed("CREATE TABLE IF NOT EXISTS reports(author,body); INSERT INTO reports VALUES(?,?) RETURNING rowid,author,body".into())),
            ("params",Tuple(vec![Caller,Text("body")]))
        ]});
        let api = host.access(child);
        let publish = key("publish");
        let input = object(json!({"body":"hello"}));
        assert!(
            host.access(other)
                .call("copy", &publish, &input)
                .await
                .unwrap()
                .is_error
        );
        assert!(matches!(
            api.call("raw", &key("sql"), &input).await,
            Err(PluginToolAccessError::ToolNotFound(_))
        ));
        let extra = object(json!({"body":"hello","author":"parent"}));
        assert!(api.call("extra", &publish, &extra).await.unwrap().is_error);
        let first = api.call("post", &publish, &input).await.unwrap();
        assert_eq!(
            first.structured_content.as_ref().unwrap()["rows"],
            json!([[1, u128::from(child).to_string(), "hello"]])
        );
        drop((api, host, store));
        let store = Store::open(&path).unwrap();
        let host = Host::new(&store);
        let api = host.access(child);
        assert_eq!(api.call("post", &publish, &input).await.unwrap(), first);
        assert!(matches!(
            api.call("post", &publish, &extra).await,
            Err(PluginToolAccessError::Store(
                StoreError::IdempotencyConflict
            ))
        ));
        assert!(api.call("new", &publish, &input).await.unwrap().is_error);
    });
}

struct Script;
impl JsHost for Script {
    fn call(&mut self, name: &str, args: Vec<Option<String>>) -> Call {
        match name {
            "draft" => Call::Return(Some(json!("  revised  ").to_string())),
            "publish" => Call::Pending(args[0].clone().unwrap()),
            _ => unreachable!(),
        }
    }
}

#[test]
fn a_program_can_adapt_data_but_only_gets_the_bound_operation() {
    block_on(async {
        let store = Store::memory().unwrap();
        setup(&store).await;
        let child = spawn(&store, "author").await;
        let host = Host::new(&store);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("report");
        host.grant(
            child,
            "v1",
            Binding {
                target: "write",
                fields: vec![
                    ("path", Fixed(path.display().to_string())),
                    ("content", Text("body")),
                ],
            },
        );
        let api = host.access(child);
        let publish = key("publish");
        let bad = object(json!({"body":"ignored","blob":"other"}));
        assert!(api.call("extra", &publish, &bad).await.unwrap().is_error);
        assert!(!path.exists());
        let program = Program::compile(
            "const body = draft().trim().toUpperCase(); await publish({body}); return body.length",
        )
        .unwrap();
        let mut vm = Machine::new(&program);
        for name in ["draft", "publish"] {
            vm.bind(&[name], name).unwrap();
        }
        assert_eq!(vm.run(10000, &mut Script), Status::Waiting);
        let snapshot = vm.snapshot().unwrap();
        let mut vm = Machine::restore(&program, &snapshot).unwrap();
        let op = vm.pending().next().unwrap();
        let id = op.id;
        let input = serde_json::from_str(&op.input).unwrap();
        let result = api.call(&id.to_string(), &publish, &input).await.unwrap();
        assert!(!result.is_error);
        assert!(
            result
                .structured_content
                .unwrap()
                .as_str()
                .unwrap()
                .contains(path.to_str().unwrap())
        );
        vm.resolve(id, Ok(None)).unwrap();
        assert_eq!(
            vm.run(10000, &mut Script),
            Status::Complete(Some("7".into()))
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "REVISED");
        host.grants.lock().unwrap().clear();
        assert!(api.call("after", &publish, &input).await.unwrap().is_error);
    });
}

#[test]
fn started_is_not_pinned_to_the_original_configuration() {
    block_on(async {
        let store = Store::memory().unwrap();
        setup(&store).await;
        let child = spawn(&store, "reader").await;
        let host = Host::new(&store);
        let dir = tempfile::tempdir().unwrap();
        for version in ["v1", "v2"] {
            let path = dir.path().join(version);
            std::fs::write(&path, version).unwrap();
            host.grant(
                child,
                version,
                Binding {
                    target: "read",
                    fields: vec![("path", Fixed(path.display().to_string()))],
                },
            );
        }
        let api = host.access(child);
        let publish = key("publish");
        let input = JsonObject::new();
        let old = api.call("completed", &publish, &input).await.unwrap();
        assert_eq!(old.structured_content, Some(json!("v1")));
        store
            .tool_access_scope(child, "drive".into())
            .start("pending", &publish, &input, 65536)
            .await
            .unwrap();
        let mut stored = store.role(&"writer".into()).await.unwrap().unwrap();
        stored.role.parameters.clear();
        stored.role.tools.values_mut().next().unwrap().tool.config = object(json!({"slot":"v2"}));
        store
            .put_role("retarget", &stored.role, Some(stored.version))
            .await
            .unwrap();
        assert_eq!(api.call("completed", &publish, &input).await.unwrap(), old);
        let retry = api.call("pending", &publish, &input).await.unwrap();
        assert_eq!(retry.structured_content, Some(json!("v2")));
        store
            .append_tool_result(
                1.into(),
                &ToolResult {
                    call_id: "drive".into(),
                    output: output(Value::Null, false),
                },
            )
            .await
            .unwrap();
        let gap = api
            .call("before-reconcile", &publish, &input)
            .await
            .unwrap();
        assert_eq!(gap.structured_content, Some(json!("v2")));
        store.reconcile_agent_scopes().await.unwrap();
        assert!(matches!(
            api.call("completed", &publish, &input).await,
            Err(PluginToolAccessError::Store(StoreError::ScopeClosed))
        ));
    });
}
