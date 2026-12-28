use super::*;
use fleet_core::ToolCallId;

async fn providers_for_probe(fleet: &Fleet, grant: bool) {
    let code = json!({ "plugin": "codemode", "capabilities": {"blobs": true,"tool_access": true} });
    let fixture = json!({
        "plugin": "fixture",
        "config": { "tools": ["probe", "compose"] },
        "capabilities": { "workers": true, "tool_calls": grant, "tool_access": true },
    });
    for (name, config) in [("fixture", fixture), ("codemode", code)] {
        let (status, _) = put_provider(fleet, name, None, &config).await;
        assert_eq!(status, StatusCode::CREATED);
    }
}

async fn setup(fleet: &Fleet) {
    providers_for_probe(fleet, true).await;
    let role = json!({
        "model": { "name": "sandbox:scripted" },
        "tools": {
            "execute": { "name": "codemode:execute" },
            "publish": { "name": "fixture:probe" },
            "hidden": { "name": "fixture:probe", "hidden": true },
            "wrap": { "name": "fixture:compose", "hidden": true },
        },
    });
    let (status, _) = put(fleet, "/roles/prober", None, &role).await;
    assert_eq!(status, StatusCode::CREATED);
}

async fn sample(fleet: &Fleet, id: &Value) -> (usize, bool) {
    let call = ToolCallId::from(id.as_str().unwrap());
    fleet
        .blob_store()
        .tool_call_access(1.into(), call)
        .turn_end_probe()
        .await
        .unwrap()
}

async fn requested(fleet: &Fleet, id: &Value) -> bool {
    sample(fleet, id).await.0 != 0
}

fn execute(code: &str) -> Value {
    json!({ "tool": "execute", "input": { "code": code } })
}

#[test]
fn direct_nested_and_caught_failures() {
    run_config(codemode_config(), async |fleet, _| {
        setup(fleet).await;
        let cases = [
            (json!({ "tool": "publish" }), true, false),
            (
                json!({ "tool": "publish", "input": { "via": "result" } }),
                true,
                false,
            ),
            (execute("await tools.hidden({}); return 42"), true, false),
            (
                execute(
                    "await tools.execute({code: `await tools.hidden({via:'result'})`}); return 42",
                ),
                true,
                false,
            ),
            (
                execute("return await tools.hidden({ fail: true }).catch(() => 'caught')"),
                true,
                false,
            ),
            (
                execute(
                    "return await tools.hidden({via:'result',fail:true}).catch(() => 'caught')",
                ),
                false,
                false,
            ),
            (
                execute("await tools.hidden({via:'result'}); throw 'later'"),
                true,
                true,
            ),
            (
                execute(
                    "return await tools.execute({code: `await tools.hidden({via:'result'}); throw 'later'`}).catch(() => 'caught')",
                ),
                true,
                false,
            ),
            (execute("await tools.hidden({ fail: true })"), true, true),
            (execute("return { finish: true }"), false, false),
        ];
        let steps: Vec<_> = cases
            .iter()
            .map(|(call, _, _)| json!({ "tool_calls": [call] }))
            .collect();
        start(fleet, "prober", &json!({ "steps": steps })).await;
        let history = events(fleet, "1").await;
        let results: Vec<_> = history
            .iter()
            .filter(|e| e["type"] == "tool_result")
            .collect();
        assert_eq!(results.len(), cases.len());
        assert_eq!(results[7]["output"]["content"][0]["text"], "caught");
        for (result, (call, signal, failed)) in results.into_iter().zip(cases) {
            assert_eq!(
                sample(fleet, &result["call_id"]).await,
                (usize::from(signal), signal && !failed),
                "{call}: {result}"
            );
            assert_eq!(result["output"]["is_error"], failed, "{call}: {result}");
        }
    });
}

#[test]
fn denied_capability_can_be_handled_but_denied_promotion_fails_execution() {
    run_config(codemode_config(), async |fleet, registry| {
        providers_for_probe(fleet, false).await;
        let handled = super::execute(registry, "fixture:probe", false, json!({}))
            .await
            .unwrap();
        let failed = super::execute(registry, "fixture:probe", false, json!({"via":"result"}))
            .await
            .unwrap_err();
        assert!(handled.is_error);
        assert_eq!(failed.to_string(), "finish requires tool calls access");
    });
}

#[test]
fn parallel_calls_are_scoped_and_inner_detach_is_ignored() {
    run_config(codemode_config(), async |fleet, _| {
        setup(fleet).await;
        let parallel = execute(
            "await Promise.all([tools.hidden({}),tools.hidden({via:'result'})]); return 'both'",
        );
        let nested = execute(
            "await tools.execute({task:'inner',background_after_ms:0,code:'await tools.hidden({})'}); return 'nested'",
        );
        let background = json!({ "tool": "execute", "input": {
            "task": "outer", "background_after_ms": 0, "code": "await tools.hidden({request:'r'}); return 'late'",
        } });
        let script =
            json!({ "tool_calls": [parallel, execute("return 'none'"), nested, background] });
        start(fleet, "prober", &script).await;
        let results = code_results(fleet, 4).await;
        assert_eq!(results.len(), 4);
        let history = events(fleet, "1").await;
        let detaches: Vec<_> = history
            .iter()
            .filter(|e| e["type"] == "tool_call_detached")
            .collect();
        assert_eq!(detaches.len(), 1);
        for result in history.iter().filter(|e| e["type"] == "tool_result") {
            let text = result["output"]["content"][0]["text"].as_str().unwrap();
            assert!(
                matches!(text, "both" | "none" | "nested" | "late"),
                "{result}"
            );
            assert_eq!(
                sample(fleet, &result["call_id"]).await,
                (
                    usize::from(text != "none"),
                    matches!(text, "both" | "nested")
                )
            );
            assert_eq!(detaches[0]["call_id"] == result["call_id"], text == "late");
        }
    });
}

#[test]
fn replay_after_restart_does_not_run_the_requester_again() {
    runtime().block_on(async {
        let store = Store::memory().unwrap();
        for restart in [false, true] {
            let _permit = fleet_permit().await;
            let (fleet, providers) = open_store(codemode_config(), &directory(), store.clone())
                .await
                .unwrap();
            let guarded = if restart {
                json!({"plugin": "registry", "capabilities": {"registry": "read"}})
            } else {
                json!({"plugin": "registry"})
            };
            let (status, _) = put_provider(&fleet, "guarded", None, &guarded).await;
            assert_eq!(status, StatusCode::CREATED);
            providers_for_probe(&fleet, !restart).await;
            if !restart {
                let role = json!({
                    "model": { "name": "sandbox:scripted" },
                    "tools": {
                        "execute": { "name": "codemode:execute" },
                        "hidden": { "name": "fixture:probe", "hidden": true },
                        "guard": { "name": "guarded:list_providers", "hidden": true },
                    },
                });
                let (status, _) = put(&fleet, "/roles/replay", None, &role).await;
                assert_eq!(status, StatusCode::CREATED);
            }
            let registry = providers.registry();
            let run = fleet.run(registry, registry, registry);
            let test = async {
                if restart {
                    let (status, _) =
                        call(&fleet, "POST", "/agents/1/resumes", Some(&json!({}))).await;
                    assert_eq!(status, StatusCode::ACCEPTED);
                    fleet.wait_for_turn_end(1.into(), 1.into()).await.unwrap();
                    let result = &events(&fleet, "1").await[2];
                    assert_eq!(
                        result["output"]["content"][0]["text"],
                        "withdrawn/set/denied"
                    );
                    assert_eq!(sample(&fleet, &result["call_id"]).await, (1, true));
                } else {
                    let code = r"
                        await tools.hidden({request:'survivor'});
                        const token = await tools.hidden({request:'r'});
                        const a = await tools.hidden({withdraw:token});
                        await tools.hidden({set:['k','slot',true]});
                        const b = await tools.hidden({set:['k','slot',false]});
                        await sleep(1);
                        try { await tools.guard({}); } catch { return 'caught'; }
                        const c = await tools.hidden({request:'fresh'}).catch(() => 'denied');
                        return [a,b,c].join('/');
                    ";
                    let script = json!({ "tool_calls": [execute(code)] });
                    let agent =
                        json!({ "id": "1", "role": "replay", "message": message(1, &script) });
                    let (status, _) = call(&fleet, "POST", "/agents", Some(&agent)).await;
                    assert_eq!(status, StatusCode::CREATED);
                    loop {
                        let (_, activity) = call(&fleet, "GET", "/agents/1/activity", None).await;
                        if !activity["stalled"].is_null() {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    let history = events(&fleet, "1").await;
                    assert_eq!(history.len(), 2);
                    assert_eq!(
                        sample(&fleet, &history[1]["output"][0]["id"]).await,
                        (1, false)
                    );
                }
                fleet.shutdown();
            };
            tokio::time::timeout(Duration::from_secs(30), future::join(run, test))
                .await
                .unwrap();
            providers.shutdown().await;
        }
    });
}

mod withdraw;

#[test]
fn forgetting_a_receipt_does_not_revoke_a_request() {
    run_config(codemode_config(), async |fleet, _| {
        setup(fleet).await;
        let code = r"return await tools.wrap({steps:[
            {call:['k','hidden',{via:'result'}]},
            {checkpoint:['done',['k']]}, {state:true},
            {call:['k','hidden',{via:'result',fail:true}]}
        ]})";
        start(fleet, "prober", &json!({ "tool_calls": [execute(code)] })).await;
        let result = &events(fleet, "1").await[2];
        assert!(requested(fleet, &result["call_id"]).await);
        let steps: Value =
            serde_json::from_str(result["output"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(
            steps,
            json!([
                { "text": ["requested"], "is_error": false }, null, "done",
                { "text": ["requested"], "is_error": true },
            ])
        );
    });
}
