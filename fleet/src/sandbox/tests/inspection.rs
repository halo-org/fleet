use super::*;

pub(super) fn inspection_config() -> Config {
    let mut config = codemode_config();
    config.plugins.insert(
        "inspect".parse().unwrap(),
        crate::PluginConfig::Local {
            path: plugins().join("fleet_plugin_inspect.wasm"),
        },
    );
    config
}

pub(super) async fn grant(fleet: &Fleet, name: &str, capabilities: Value) {
    let provider = json!({"plugin":"inspect","capabilities":capabilities});
    let (status, _) = put_provider(fleet, name, None, &provider).await;
    assert_eq!(status, StatusCode::CREATED);
}

async fn inspect(registry: &WasmRegistry, tool: &str, input: Value) -> Value {
    let output = execute(registry, &format!("inspect:{tool}"), false, input)
        .await
        .unwrap();
    let value = json_text(&output);
    assert_eq!(output.structured_content.as_ref(), Some(&value));
    value
}

#[test]
fn inspection_grants_are_independent_and_scan_only_visible_roots() {
    run_config(inspection_config(), async |fleet, registry| {
        grant(fleet, "inspect", json!({"inspection":"all"})).await;
        grant(fleet, "own", json!({"inspection":"self"})).await;
        grant(fleet, "legacy", json!({"agents":true})).await;
        start(fleet, "assistant", &json!({"refusal":"No thanks."})).await;
        let agent = json!({"id":"2","role":"helper"});
        let (status, _) = call(fleet, "POST", "/agents", Some(&agent)).await;
        assert_eq!(status, StatusCode::CREATED);
        let denied = execute(registry, "legacy:inspect_agent", false, json!({}))
            .await
            .unwrap();
        assert!(denied.is_error);
        let denied = execute(registry, "own:read_agent", false, json!({"agent":"2"}))
            .await
            .unwrap();
        assert!(denied.is_error);
        let own = execute(registry, "own:list_agents", false, json!({}))
            .await
            .unwrap();
        assert_eq!(json_text(&own)["agents"].as_array().unwrap().len(), 1);
        let first = inspect(registry, "list_agents", json!({"limit":1})).await;
        let second = inspect(registry, "list_agents", json!({"position":first["next"]})).await;
        assert_ne!(first["agents"][0]["id"], second["agents"][0]["id"]);
        assert_eq!(second["next"], Value::Null);
        let helpers = inspect(
            registry,
            "list_agents",
            json!({"role":"helper","state":"pending"}),
        )
        .await;
        assert_eq!(helpers["agents"][0]["id"], "2");
        let snapshot = inspect(registry, "inspect_agent", json!({})).await;
        assert_eq!(snapshot["model"], "sandbox:scripted");
        assert_eq!(snapshot["last_turn"]["reason"], "refused");
        assert_eq!(snapshot["last_turn"]["refusal"]["text"], "No thanks.");
        assert_eq!(snapshot["latest"], "1");
        assert!(snapshot.get("events").is_none());
    });
}

#[test]
fn full_history_preserves_numbers_within_the_page_budget() {
    run_config(inspection_config(), async |fleet, registry| {
        grant(fleet, "inspect", json!({"inspection":"self"})).await;
        let numbers = vec![3e-47_f64; 25];
        let script = json!({
            "tool_calls": [{"tool":"read", "input":{"path":"missing", "numbers":numbers}}]
        });
        start(fleet, "assistant", &script).await;
        let output = execute(
            registry,
            "inspect:read_agent",
            false,
            json!({"after":"0", "types":["model_response"], "detail":"full", "max_bytes":512}),
        )
        .await
        .unwrap();
        let page = output.structured_content.as_ref().unwrap();
        assert_eq!(
            page["events"][0]["output"][0]["arguments"]["numbers"],
            json!(numbers)
        );
        assert!(page.to_string().len() <= 512);
        assert!(text(&output).len() <= 512);
        assert_eq!(json_text(&output), *page);
    });
}

#[test]
fn history_filters_before_budgeting_and_chunks_escaped_utf8() {
    run_config(inspection_config(), async |fleet, registry| {
        grant(fleet, "inspect", json!({"inspection":"self"})).await;
        let script = json!({"refusal":"No.", "text":"é\"\\🌍".repeat(18000)});
        start(fleet, "assistant", &script).await;
        let read = async |input| inspect(registry, "read_agent", input).await;
        let page = read(json!({"reasons":["refused"],"detail":"full","max_bytes":512})).await;
        assert_eq!(page["events"][0]["cursor"], "1");
        assert_eq!(page["next"], "1");
        let before = read(json!({"before":"1"})).await;
        assert_eq!(before["events"][0]["cursor"], "0");
        assert!(before["events"][0]["content"][0]["preview"].is_string());
        let after = read(json!({"after":"1"})).await;
        assert_eq!(after["events"], json!([]));
        assert_eq!(after["more"], false);
        let mut page = read(json!({"detail":"conversation","max_bytes":512})).await;
        assert!(page.to_string().len() <= 512);
        let mut data = String::new();
        loop {
            let chunk = &page["chunk"];
            assert_eq!(chunk["offset"], data.len());
            data.push_str(chunk["data"].as_str().unwrap());
            if chunk["next_offset"].is_null() {
                break;
            }
            page = read(json!({
                "detail": "conversation",
                "event": chunk["cursor"],
                "offset": chunk["next_offset"],
                "max_bytes": 122_880
            }))
            .await;
            assert!(page.to_string().len() <= 122_880);
        }
        let event: Value = serde_json::from_str(&data).unwrap();
        assert_eq!(event["content"][0]["text"], script.to_string());
        for invalid in [
            json!({"after":"0","before":"1"}),
            json!({"max_bytes": 131_072}),
            json!({"event":"1","offset":99999}),
            json!({"types":["unknown"]}),
        ] {
            let output = execute(registry, "inspect:read_agent", false, invalid)
                .await
                .unwrap();
            assert!(output.is_error);
        }
    });
}

#[test]
fn scripts_read_calls_and_outcomes_without_arguments_until_full_detail() {
    run_config(inspection_config(), async |fleet, registry| {
        grant(fleet, "inspect", json!({"inspection":"subtree"})).await;
        put_coder(fleet, &[("inspect_agent", "inspect:inspect_agent")]).await;
        let outputs = run_code(
            fleet,
            &["return (await tools.inspect_agent({})).calls[0].tool;"],
        )
        .await;
        assert_eq!(outputs[0]["content"][0]["text"], "execute");
        let conversation = inspect(
            registry,
            "read_agent",
            json!({"detail":"conversation","after":"0"}),
        )
        .await;
        let events = &conversation["events"];
        assert_eq!(events[0]["output"][0]["tool"], "execute");
        assert!(events[0]["output"][0].get("arguments").is_none());
        assert_eq!(events[1]["is_error"], false);
        assert!(events[1].get("content").is_none());
        let full = inspect(registry, "read_agent", json!({"detail":"full","after":"0"})).await;
        assert!(full["events"][0]["output"][0]["arguments"]["code"].is_string());
        assert_eq!(full["events"][1]["content"][0]["text"], "execute");
    });
}

#[test]
fn scripts_wait_for_scoped_changes_and_matching_history() {
    run_config(inspection_config(), async |fleet, registry| {
        grant(fleet, "inspect", json!({"inspection":"subtree"})).await;
        put_coder(
            fleet,
            &[
                ("spawn_agent", "agents:spawn_agent"),
                ("list_agents", "inspect:list_agents"),
                ("read_agent", "inspect:read_agent"),
            ],
        )
        .await;
        let code = r"
            const {revision}=await tools.list_agents({parent:'1'});
            const changes=tools.list_agents({parent:'1',revision,wait:true});
            const spawn=tools.spawn_agent({task:'a',role:'helper',prompt:JSON.stringify({refusal:'No.'})});
            const {agents:[{id}]}=await changes;
            await spawn;
            const page=await tools.read_agent({agent:id,types:['turn_end'],reasons:['refused'],wait:true});
            return [id,page.events[0].reason,page.next];
        ";
        let outputs = run_code(fleet, &[code]).await;
        let result: Value =
            serde_json::from_str(outputs[0]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(result[1], "refused");
        assert_eq!(result[2], "1");
        let end = inspect(
            registry,
            "read_agent",
            json!({"agent":result[0],"after":result[2],"wait":true}),
        )
        .await;
        assert_eq!(end["ended"], true);
        assert_eq!(end["events"], json!([]));
        for (tool, input) in [
            ("inspect:read_agent", json!({"wait":true,"before":"1"})),
            (
                "inspect:list_agents",
                json!({"wait":true,"state":"pending","revision":"0"}),
            ),
            (
                "inspect:list_agents",
                json!({"wait":true,"revision":"99999"}),
            ),
        ] {
            assert!(
                execute(registry, tool, false, input)
                    .await
                    .unwrap()
                    .is_error
            );
        }
    });
}

#[test]
fn now_uses_the_saved_boundary_after_restart() {
    use fleet_core::{ModelProvenance, ModelRefusal, RuntimeStore as _};
    runtime().block_on(async {
        let dir = temporary_directory();
        for restarted in [false, true] {
            let _permit = fleet_permit().await;
            let store = Store::open(dir.join("fleet.db")).unwrap();
            let (fleet, providers) = open_store(inspection_config(), &directory(), store.clone())
                .await
                .unwrap();
            grant(&fleet, "inspect", json!({"inspection": "all"})).await;
            if restarted {
                let msg = message(2, &json!({"refusal": "Later"}));
                let (status, _) = call(&fleet, "POST", "/agents/2/messages", Some(&msg)).await;
                assert_eq!(status, StatusCode::CREATED);
                store
                    .consume_messages(2.into(), Some(1.into()), true)
                    .await
                    .unwrap();
                let refusal = ModelRefusal {
                    message: "Later".into(),
                    provenance: ModelProvenance {
                        provider_id: "test".into(),
                        model_id: "test".into(),
                    },
                    usage: None,
                };
                store
                    .append_model_refusal(2.into(), 2.into(), &refusal)
                    .await
                    .unwrap();
            }
            let registry = providers.registry();
            let test = async {
                if restarted {
                    fleet.wait_for_turn_end(1.into(), 1.into()).await.unwrap();
                    let history = events(&fleet, "1").await;
                    let output = &history[2]["output"]["content"][0]["text"];
                    let page: Value = serde_json::from_str(output.as_str().unwrap()).unwrap();
                    assert_eq!(page["events"][0]["refusal"]["text"], "Later");
                    assert_eq!(page["next"], "3");
                } else {
                    start_future_wait(&fleet, &store).await;
                }
                fleet.shutdown();
            };
            let run = fleet.run(registry, registry, registry);
            tokio::time::timeout(Duration::from_secs(60), future::join(run, test))
                .await
                .unwrap();
            providers.shutdown().await;
        }
        fs::remove_dir_all(dir).unwrap();
    });
}

async fn start_future_wait(fleet: &Fleet, store: &Store) {
    let role = json!({
        "model": {"name": "sandbox:scripted"},
        "tools": {"read_agent": {"name": "inspect:read_agent"}}
    });
    let (status, _) = put(fleet, "/roles/reader", None, &role).await;
    assert_eq!(status, StatusCode::CREATED);
    let worker = json!({
        "id": "2", "role": "assistant", "message": message(1,&json!({"refusal":"Earlier"}))
    });
    let (status, _) = call(fleet, "POST", "/agents", Some(&worker)).await;
    assert_eq!(status, StatusCode::CREATED);
    fleet.wait_for_turn_end(2.into(), 1.into()).await.unwrap();
    let script = json!({"tool_calls":[{
        "tool": "read_agent",
        "input": {"agent": "2", "wait": true, "after": "now", "reasons": ["refused"]}
    }]});
    let reader = json!({"id": "1", "role": "reader", "message": message(1,&script)});
    let (status, _) = call(fleet, "POST", "/agents", Some(&reader)).await;
    assert_eq!(status, StatusCode::CREATED);
    loop {
        let history = events(fleet, "1").await;
        if let Some(id) = history
            .get(1)
            .and_then(|event| event["output"][0]["id"].as_str())
            && store
                .tool_checkpoint(1.into(), &id.into())
                .await
                .unwrap()
                .is_some()
        {
            break;
        }
        tokio::task::yield_now().await;
    }
}
