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
