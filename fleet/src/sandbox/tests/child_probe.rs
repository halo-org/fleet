//! Compare ownership paths with the real Code Mode, agents and tasks components.

use super::*;
use fleet_core::RuntimeStore as _;

async fn setup(fleet: &Fleet) {
    let provider = json!({
        "plugin": "codemode",
        "capabilities": { "tool_access": true, "blobs": true },
    });
    let (status, _) = put_provider(fleet, "codemode", None, &provider).await;
    assert_eq!(status, StatusCode::CREATED);
    let role = json!({
        "model": { "name": "sandbox:scripted" },
        "tools": {
            "execute": { "name": "codemode:execute" },
            "spawn": { "name": "agents:spawn" },
            "scoped_spawn": { "name": "agents:scoped_spawn", "hidden": true },
            "message": { "name": "agents:message", "hidden": true },
            "cancel": { "name": "tasks:cancel" },
        },
        "workspace": { "name": "sandbox:default" },
    });
    let (status, _) = put(fleet, "/roles/coder", None, &role).await;
    assert_eq!(status, StatusCode::CREATED);
}

fn execute(code: &str) -> Value {
    json!({ "tool_calls": [{ "tool": "execute", "input": { "code": code } }] })
}

async fn child_in(fleet: &Fleet, state: &str) -> String {
    let path = format!("/agents?parent=1&state={state}");
    loop {
        let (status, page) = call(fleet, "GET", &path, None).await;
        assert_eq!(status, StatusCode::OK);
        if let Some(child) = page["agents"][0]["id"].as_str() {
            return child.to_owned();
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn ask(fleet: &Fleet, id: u128, child: &str, prompt: &str) -> Value {
    let code = format!("return await tools.message({{child: '{child}', text: '{prompt}'}})");
    send(fleet, id, &execute(&code)).await;
    events(fleet, "1")
        .await
        .into_iter()
        .rfind(|event| event["type"] == "tool_result")
        .unwrap()["output"]
        .clone()
}

async fn trace(fleet: &Fleet, mode: &str, child: &str) {
    let parent = events(fleet, "1").await;
    let history = events(fleet, child).await;
    println!(
        "{mode}: parent {} ({} events), child {}",
        event_types(&parent).join(","),
        parent.len(),
        event_types(&history).join(",")
    );
    assert_eq!(
        event_types(&history),
        [
            "input",
            "model_response",
            "turn_end",
            "input",
            "model_response",
            "turn_end"
        ]
    );
}

#[test]
fn two_rounds_inside_execute_but_no_escape() {
    run_config(codemode_config(), async |fleet, _| {
        setup(fleet).await;
        let code = r"
            const child = await tools.scoped_spawn({role: 'helper'});
            const ask = text => tools.message({child, text});
            return [child, await ask('one'), await ask('two')];
        ";
        let outputs = run_code(fleet, &[code]).await;
        let child = child_in(fleet, "ended").await;
        let result: Value =
            serde_json::from_str(outputs[0]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(result, json!([child, "You said: one", "You said: two"]));
        trace(fleet, "scoped", &child).await;

        let late = ask(fleet, 2, &child, "late").await;
        assert_eq!(late["is_error"], true);
        assert!(
            late["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("Child unavailable")
        );
    });
}

async fn announced(fleet: &Fleet) -> String {
    loop {
        let history = events(fleet, "1").await;
        if let Some(input) = history
            .iter()
            .find(|event| event["origin"]["type"] == "tool_call")
        {
            let id = input["message_id"]
                .as_str()
                .unwrap()
                .parse::<u128>()
                .unwrap();
            fleet.wait_for_turn_end(1.into(), id.into()).await.unwrap();
            let ready: Value =
                serde_json::from_str(input["content"][0]["text"].as_str().unwrap()).unwrap();
            assert_eq!(ready["task"], "worker");
            return ready["child"].as_str().unwrap().to_owned();
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn spawn() -> Value {
    json!({ "tool_calls": [{ "tool": "spawn", "input": { "role": "helper", "task": "worker" } }] })
}

#[test]
fn two_scripts_borrow_a_child_until_its_driver_is_cancelled() {
    let background = json!({ "tool_calls": [{ "tool": "execute", "input": {
        "task": "worker", "background_after_ms": 0,
        "code": r"
            const child = await tools.scoped_spawn({role: 'helper', publish: true});
            await agent.send(JSON.stringify({task: 'worker', child}));
            await sleep(60000);
        ",
    } }] });
    let parked = json!({ "tool_calls": [{ "tool": "execute", "input": {
        "task": "worker", "park": true,
        "code": "return await tools.scoped_spawn({role: 'helper', publish: true})",
    } }] });
    for (mode, driver) in [
        ("async", spawn()),
        ("background", background),
        ("parked", parked),
    ] {
        run_config(codemode_config(), async |fleet, _| {
            setup(fleet).await;
            if mode == "background" {
                enable_code_messages(fleet).await;
            }
            start(fleet, "coder", &driver).await;
            let child = if mode == "parked" {
                let history = events(fleet, "1").await;
                assert_eq!(history[2]["type"], "tool_call_detached");
                history[2]["output"]["content"][0]["text"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            } else {
                announced(fleet).await
            };
            assert_eq!(child_in(fleet, "idle").await, child);
            for (id, prompt) in [(2, "one"), (3, "two")] {
                let output = ask(fleet, id, &child, prompt).await;
                assert_eq!(output["content"][0]["text"], format!("You said: {prompt}"));
                assert_eq!(child_in(fleet, "idle").await, child);
            }
            let calls = fleet.tool_calls(1.into(), None).await.unwrap().value;
            let [
                fleet_kit::ToolCallRecord::Pending {
                    id,
                    is_async: true,
                    subagents: 1,
                    ..
                },
            ] = calls.as_slice()
            else {
                panic!("expected one pending driver with one child");
            };
            let store = fleet.blob_store();
            let state = store.agent_state(1.into()).await.unwrap().unwrap();
            let suspended = state.suspended_tool_calls.contains(id);
            assert_eq!(suspended, mode != "background");
            let checkpoint = store
                .tool_access_scope(1.into(), id.clone())
                .state()
                .await
                .unwrap()
                .unwrap_or_default();
            println!(
                "{mode}: suspended={suspended}, driver checkpoint={} bytes",
                checkpoint.len()
            );
            let cancel =
                json!({ "tool_calls": [{ "tool": "cancel", "input": { "tasks": ["worker"] } }] });
            send(fleet, 4, &cancel).await;
            assert_eq!(child_in(fleet, "ended").await, child);
            trace(fleet, mode, &child).await;
            assert_eq!(ask(fleet, 5, &child, "late").await["is_error"], true);
        });
    }
}

#[test]
fn cancelling_spawn_releases_both_busy_and_queued_waiters() {
    run_config(codemode_config(), async |fleet, _| {
        setup(fleet).await;
        start(fleet, "coder", &spawn()).await;
        let child = announced(fleet).await;
        let calls = fleet.tool_calls(1.into(), None).await.unwrap().value;
        let [fleet_kit::ToolCallRecord::Pending { id, .. }] = calls.as_slice() else {
            panic!("expected the spawn call");
        };
        let code = r"
            const text = JSON.stringify({text: 'slow', delay_ms: 30000});
            const ask = () => tools.message({child: 'CHILD', text});
            const results = await Promise.allSettled([ask(), ask()]);
            return results.map(r => r.reason.message).sort();
        "
        .replace("CHILD", &child);
        let script = execute(&code);
        let cancel = async {
            let agent = child.parse::<u128>().unwrap().into();
            loop {
                if !events(fleet, &child).await.is_empty()
                    && fleet.messages(agent, None).await.unwrap().value.len() == 1
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            fleet
                .interrupt_tool_calls("stop".into(), 1.into(), vec![id.clone()])
                .await
                .unwrap();
        };
        let (end, ()) = future::join(send(fleet, 2, &script), Box::pin(cancel)).await;
        assert_eq!(end.payload, TurnEnd::Completed);
        assert_eq!(child_in(fleet, "ended").await, child);
        let results = code_results(fleet, 2).await;
        let output = results.iter().find(|result| !result.is_error).unwrap();
        assert_eq!(
            json_text(output),
            json!([
                "Child input withdrawn.",
                "The agent was interrupted before finishing."
            ])
        );
    });
}

#[test]
fn awaiting_async_spawn_inside_execute_stalls_instead_of_detaching() {
    run_config(codemode_config(), async |fleet, _| {
        setup(fleet).await;
        let script = execute("return await tools.spawn({role: 'helper', task: 'worker'})");
        let root = json!({ "id": "1", "role": "coder", "message": message(1, &script) });
        let (status, _) = call(fleet, "POST", "/agents", Some(&root)).await;
        assert_eq!(status, StatusCode::CREATED);
        let child = child_in(fleet, "idle").await;
        loop {
            let (_, activity) = call(fleet, "GET", "/agents/1/activity", None).await;
            if !activity["stalled"].is_null() {
                assert_eq!(
                    activity["stalled"],
                    json!({ "kind": "tool_error", "tool": "codemode:execute" })
                );
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let interrupt = json!({ "include_async_tool_calls": false });
        let (status, _) = call(fleet, "POST", "/agents/1/interrupts", Some(&interrupt)).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        assert_eq!(child_in(fleet, "ended").await, child);
    });
}
