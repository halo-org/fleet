use super::*;
use fleet_core::RuntimeStore as _;

async fn enable_scripts(fleet: &Fleet) {
    let provider = json!({
        "plugin": "codemode",
        "capabilities": { "tool_access": true, "blobs": true },
    });
    let (status, _) = put_provider(fleet, "codemode", None, &provider).await;
    assert_eq!(status, StatusCode::CREATED);
}

async fn setup(fleet: &Fleet) {
    enable_scripts(fleet).await;
    let role = json!({
        "model": { "name": "sandbox:scripted" },
        "tools": {
            "execute": { "name": "codemode:execute" },
            "spawn_agent": { "name": "agents:spawn_agent" },
            "stop_agent": { "name": "agents:stop_agent" },
            "message_agent": { "name": "agents:message_agent" },
            "restricted": { "name": "agents:message_agent", "config": { "roles": ["other"] } },
            "cancel": { "name": "tasks:cancel" },
            "wait": { "name": "tasks:wait" },
        },
    });
    let (status, _) = put(fleet, "/roles/coder", None, &role).await;
    assert_eq!(status, StatusCode::CREATED);
}

fn spawn() -> Value {
    json!({ "tool": "spawn_agent", "input": { "role": "helper", "task": "editor" } })
}

fn ask(prompt: &str) -> Value {
    json!({ "tool": "message_agent", "input": { "agent": "editor", "prompt": prompt } })
}

async fn children(fleet: &Fleet, state: &str, count: usize) -> Vec<Value> {
    let path = format!("/agents?parent=1&state={state}");
    loop {
        let (status, page) = call(fleet, "GET", &path, None).await;
        assert_eq!(status, StatusCode::OK);
        let children = page["agents"].as_array().unwrap();
        if children.len() == count {
            return children.clone();
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[test]
fn a_tool_ended_child_completes_without_text() {
    run_config(codemode_config(), async |fleet, _| {
        setup(fleet).await;
        let prompt = json!({ "tool_calls": [{ "tool": "yield" }] }).to_string();
        let script = json!({ "tool_calls": [spawn(), ask(&prompt)] });
        let end = start(fleet, "coder", &script).await;
        assert_eq!(end.payload, TurnEnd::Completed);
        let parent = events(fleet, "1").await;
        let result = parent
            .iter()
            .find(|event| event["type"] == "tool_result")
            .unwrap();
        assert_eq!(result["output"]["is_error"], false);
        assert_eq!(
            result["output"]["content"][0]["text"],
            "The agent finished without a text response."
        );
        let child = &children(fleet, "idle", 1).await[0];
        let history = events(fleet, child["id"].as_str().unwrap()).await;
        assert_eq!(history.last().unwrap()["reason"], "tool_requested");
    });
}

#[test]
fn a_refusal_fails_the_message_but_keeps_the_child_available() {
    run_config(codemode_config(), async |fleet, _| {
        setup(fleet).await;
        let prompt = json!({ "refusal": "Request declined." }).to_string();
        let script = json!({ "tool_calls": [spawn(), ask(&prompt)] });
        let end = start(fleet, "coder", &script).await;
        assert_eq!(end.payload, TurnEnd::Completed);
        let parent = events(fleet, "1").await;
        let result = parent
            .iter()
            .find(|event| event["type"] == "tool_result")
            .unwrap();
        assert_eq!(result["output"]["is_error"], true);
        assert_eq!(result["output"]["content"][0]["text"], "Request declined.");

        let child = &children(fleet, "idle", 1).await[0];
        let id = child["id"].as_str().unwrap();
        send(fleet, 2, &json!({ "tool_calls": [ask("next")] })).await;
        let history = events(fleet, id).await;
        assert_eq!(
            event_types(&history),
            ["input", "turn_end", "input", "model_response", "turn_end"]
        );
        assert_eq!(
            history[1],
            json!({
                "type": "turn_end",
                "reason": "refused",
                "message": "Request declined.",
                "provenance": { "provider_id": "sandbox", "model_id": "scripted" },
                "usage": null,
            })
        );
        assert_eq!(history[4]["reason"], "completed");
    });
}

#[test]
fn a_direct_spawn_can_queue_the_first_prompt() {
    run_config(codemode_config(), async |fleet, _| {
        setup(fleet).await;
        let mut call = spawn();
        call["input"]["prompt"] = "begin".into();
        start(fleet, "coder", &json!({ "tool_calls": [call] })).await;
        let child = &children(fleet, "idle", 1).await[0];
        let history = events(fleet, child["id"].as_str().unwrap()).await;
        assert_eq!(
            event_types(&history),
            ["input", "model_response", "turn_end"]
        );
        assert_eq!(history[0]["content"][0]["text"], "begin");
    });
}

#[test]
fn scripts_message_a_detached_child_until_cancellation() {
    run_config(codemode_config(), async |fleet, _| {
        setup(fleet).await;
        start(fleet, "coder", &json!({ "tool_calls": [spawn()] })).await;
        let history = events(fleet, "1").await;
        assert_eq!(history[2]["type"], "tool_call_detached");
        let child = &children(fleet, "idle", 1).await[0];
        let id = child["id"].as_str().unwrap();
        assert_eq!(
            history[2]["output"]["content"][0]["text"],
            format!("Agent editor is ready. ID: {id}")
        );
        assert_eq!(
            history[2]["output"]["structured_content"],
            json!({"id":id,"task":"editor"})
        );
        assert_eq!(events(fleet, id).await, [] as [Value; 0]);
        let store = fleet.blob_store();
        let state = store.agent_state(1.into()).await.unwrap().unwrap();
        assert_eq!(state.suspended_tool_calls.len(), 1);
        assert_eq!(store.next_tool_call_wake().await.unwrap(), None);

        for (message, prompt) in [(2, "one"), (3, "two")] {
            let code =
                format!("return await tools.message_agent({{agent:'editor', prompt:'{prompt}'}})");
            let script =
                json!({ "tool_calls": [{ "tool": "execute", "input": { "code": code } }] });
            send(fleet, message, &script).await;
            let history = events(fleet, "1").await;
            let result = history
                .iter()
                .rfind(|event| event["type"] == "tool_result")
                .unwrap();
            assert_eq!(
                result["output"]["content"][0]["text"],
                format!("You said: {prompt}")
            );
        }
        let cancel =
            json!({ "tool_calls": [{ "tool": "cancel", "input": { "tasks": ["editor"] } }] });
        send(fleet, 4, &cancel).await;
        assert_eq!(children(fleet, "ended", 1).await[0]["id"], id);
        assert_eq!(
            event_types(&events(fleet, id).await),
            [
                "input",
                "model_response",
                "turn_end",
                "input",
                "model_response",
                "turn_end"
            ]
        );
        send(fleet, 5, &json!({ "tool_calls": [ask("late")] })).await;
        let parent = events(fleet, "1").await;
        let outputs = parent
            .iter()
            .filter(|event| event["type"] == "tool_result")
            .map(|event| &event["output"])
            .collect::<Vec<_>>();
        assert_eq!(outputs[2]["content"], json!([]));
        assert_eq!(outputs[3]["content"][0]["text"], "Stopped: editor.");
        assert_eq!(outputs[4]["is_error"], true);
    });
}

#[test]
fn a_spawn_that_cannot_return_its_id_does_not_create_a_child() {
    run_config(codemode_config(), async |fleet, _| {
        setup(fleet).await;
        let code = r#"
            for (const task of ['t'.repeat(131072), '"'.repeat(66000)]) {
                try {
                    await tools.spawn_agent({task, role:'helper'});
                    return 'unexpected success';
                } catch (error) {
                    if (!String(error).includes('shorter task name')) throw error;
                }
            }
            return 'rejected';
        "#;
        let outputs = run_code(fleet, &[code]).await;
        assert_eq!(outputs[0]["content"][0]["text"], "rejected");
        let (status, page) = call(fleet, "GET", "/agents?parent=1", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(page["agents"], json!([]));
    });
}

#[test]
fn nested_spawns_are_local_to_one_execute_and_bind_no_tasks() {
    run_config(codemode_config(), async |fleet, _| {
        setup(fleet).await;
        let code = r"
            const start = task => tools.spawn_agent({task, role:'helper'});
            const ask = (agent, prompt) => tools.message_agent({agent, prompt});
            await Promise.all([start('a'), start('b')]);
            return await Promise.all([ask('a','one'), ask('b','two'), ask('a','three')]);
        ";
        let late = "return await tools.message_agent({agent:'a', prompt:'late'})";
        let outputs = run_code(fleet, &[code, late]).await;
        assert_eq!(
            outputs[0]["content"][0]["text"],
            r#"["You said: one","You said: two","You said: three"]"#
        );
        assert_eq!(outputs[1]["is_error"], true);
        let children = children(fleet, "ended", 2).await;
        let owner = children[0]["parent"]["call"].as_str().unwrap();
        assert_eq!(children[1]["parent"]["call"], owner);
        let handles = fleet
            .blob_store()
            .task_handles(1.into(), [owner.into()].into())
            .await
            .unwrap();
        assert!(handles.values().all(std::collections::BTreeSet::is_empty));
    });
}

#[test]
fn an_agents_grant_alone_does_not_publish_or_message_children() {
    run_config(codemode_config(), async |fleet, _| {
        setup(fleet).await;
        start(fleet, "coder", &json!({ "tool_calls": [spawn()] })).await;
        let provider = json!({
            "plugin": "agents",
            "capabilities": { "agents": true, "blobs": true, "roles": "read" },
        });
        replace_provider(fleet, "agents", &provider).await;
        let code = r"
            const attempt = async action => action.then(() => 'accepted', e => e.message);
            return [await attempt(tools.spawn_agent({task:'local', role:'helper'})),
                    await attempt(tools.message_agent({agent:'editor', prompt:'no'}))];
        ";
        let script = json!({ "tool_calls": [{ "tool": "execute", "input": { "code": code } }] });
        send(fleet, 2, &script).await;
        let history = events(fleet, "1").await;
        let result = history
            .iter()
            .find(|event| event["type"] == "tool_result")
            .unwrap();
        assert_eq!(
            result["output"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .matches("agent_tasks")
                .count(),
            2
        );
        let (_, page) = call(fleet, "GET", "/agents?parent=1", None).await;
        assert_eq!(page["agents"].as_array().unwrap().len(), 1);
        let id = page["agents"][0]["id"].as_str().unwrap();
        assert_eq!(events(fleet, id).await, [] as [Value; 0]);
    });
}

#[test]
fn restarting_mid_turn_replays_nested_sends_without_duplicate_input() {
    runtime().block_on(async {
        let code = r"
            const ask = text => tools.message_agent({
                agent:'editor', prompt: JSON.stringify({text, delay_ms:500})
            });
            return await Promise.all([ask('one'), ask('two')]);
        ";
        let script = json!({ "tool_calls": [{ "tool": "execute", "input": { "code": code } }] });
        let store = Store::memory().unwrap();
        for restarted in [false, true] {
            let _permit = fleet_permit().await;
            let (fleet, providers) = open_store(codemode_config(), &directory(), store.clone())
                .await
                .unwrap();
            if restarted {
                enable_scripts(&fleet).await;
            } else {
                setup(&fleet).await;
            }
            let registry = providers.registry();
            let run = fleet.run(registry, registry, registry);
            let test = async {
                if restarted {
                    fleet.wait_for_turn_end(1.into(), 2.into()).await.unwrap();
                    let parent = events(&fleet, "1").await;
                    let output = parent
                        .iter()
                        .find(|event| event["type"] == "tool_result")
                        .unwrap();
                    assert_eq!(output["output"]["content"][0]["text"], r#"["one","two"]"#);
                    let page = children(&fleet, "idle", 1).await;
                    assert_eq!(
                        events(&fleet, page[0]["id"].as_str().unwrap()).await.len(),
                        6
                    );
                } else {
                    start(&fleet, "coder", &json!({ "tool_calls": [spawn()] })).await;
                    post_message(&fleet, &script).await;
                    wait_for_queue(&fleet).await;
                }
                fleet.shutdown();
            };
            tokio::time::timeout(Duration::from_secs(60), future::join(run, test))
                .await
                .unwrap();
            providers.shutdown().await;
        }
    });
}

#[test]
fn restarting_with_both_deadlines_due_keeps_the_race_winner_and_message() {
    runtime().block_on(async {
        let dir = temporary_directory();
        let mut id: Option<String> = None;
        for restarted in [false, true] {
            let _permit = fleet_permit().await;
            let store = Store::open(dir.join("fleet.db")).unwrap();
            let (fleet, providers) = open_store(codemode_config(), &directory(), store)
                .await
                .unwrap();
            if restarted {
                enable_scripts(&fleet).await;
            } else {
                setup(&fleet).await;
            }
            enable_code_messages(&fleet).await;
            let registry = providers.registry();
            let run = fleet.run(registry, registry, registry);
            let test = async {
                if restarted {
                    fleet.wait_for_turn_end(1.into(), 1.into()).await.unwrap();
                    let history = events(&fleet, "1").await;
                    let inputs = history
                        .iter()
                        .filter(|event| event["type"] == "input")
                        .collect::<Vec<_>>();
                    assert_eq!(inputs.len(), 2);
                    assert_eq!(inputs[1]["message_id"], id.as_ref().unwrap().as_str());
                    let output = history.iter().find(|e| e["type"] == "tool_result").unwrap();
                    assert_eq!(
                        output["output"]["content"][0]["text"],
                        format!("fast\n{}", id.as_ref().unwrap())
                    );
                } else {
                    let code = r"
                        const slow = sleep(1500).then(() => 'slow');
                        const winner = await Promise.race([slow, sleep(5).then(() => 'fast')]);
                        console.log(winner);
                        const id = await agent.send(winner);
                        await slow;
                        return id;
                    ";
                    let script = json!({"tool_calls":[{"tool":"execute","input":{"code":code}}]});
                    let agent = json!({"id":"1","role":"coder","message":message(1,&script)});
                    let (status, _) = call(&fleet, "POST", "/agents", Some(&agent)).await;
                    assert_eq!(status, StatusCode::CREATED);
                    let mut revision = fleet_kit::Revision::default();
                    loop {
                        let updates = fleet.updates(1.into(), revision).await.unwrap();
                        revision = updates.revision;
                        if let [fleet_kit::MessageRecord::Pending { message, .. }] =
                            updates.messages.as_slice()
                            && message.content == [ContentBlock::Text("fast".into())]
                        {
                            id = Some(message.id.to_string());
                            break;
                        }
                    }
                }
                fleet.shutdown();
            };
            tokio::time::timeout(Duration::from_secs(60), future::join(run, test))
                .await
                .unwrap();
            providers.shutdown().await;
            if !restarted {
                tokio::time::sleep(Duration::from_millis(1600)).await;
            }
        }
        fs::remove_dir_all(dir).unwrap();
    });
}

async fn post_message(fleet: &Fleet, script: &Value) {
    let (status, _) = call(
        fleet,
        "POST",
        "/agents/1/messages",
        Some(&message(2, script)),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
}

#[test]
fn interrupting_a_turn_spares_the_spawn_and_accepted_messages() {
    run_config(codemode_config(), async |fleet, _| {
        setup(fleet).await;
        start(fleet, "coder", &json!({ "tool_calls": [spawn()] })).await;
        let prompt = json!({ "text": "accepted", "delay_ms": 500 }).to_string();
        let script = json!({ "tool_calls": [ask(&prompt), ask(&prompt)] });
        post_message(fleet, &script).await;
        wait_for_queue(fleet).await;
        fleet
            .interrupt_agent("stop".into(), 1.into(), false, None)
            .await
            .unwrap();
        let turn = fleet.wait_for_turn_end(1.into(), 2.into()).await.unwrap();
        assert_eq!(turn.payload, TurnEnd::Interrupted);

        send(fleet, 3, &json!({ "tool_calls": [ask("again")] })).await;
        let page = children(fleet, "idle", 1).await;
        let history = events(fleet, page[0]["id"].as_str().unwrap()).await;
        let replies = history
            .iter()
            .filter_map(|event| event["output"][0]["text"].as_str())
            .collect::<Vec<_>>();
        assert_eq!(replies, ["accepted", "accepted", "You said: again"]);
    });
}

async fn wait_for_queue(fleet: &Fleet) {
    let page = children(fleet, "working", 1).await;
    let child = page[0]["id"].as_str().unwrap();
    let id = child.parse::<u128>().unwrap().into();
    loop {
        let state = fleet.blob_store().agent_state(id).await.unwrap().unwrap();
        if state.latest_event.is_some() && state.has_pending_messages {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[test]
fn cancelling_the_owner_releases_the_active_and_queued_waiters() {
    run_config(codemode_config(), async |fleet, _| {
        setup(fleet).await;
        let code = r"
            const prompt = JSON.stringify({text:'slow', delay_ms:60000});
            const ask = () => tools.message_agent({agent:'editor', prompt}).catch(e => e.message);
            return (await Promise.all([ask(), ask()])).sort();
        ";
        let script = json!({ "tool_calls": [spawn(), { "tool": "execute", "input": {
            "code": code, "task": "sender", "background_after_ms": 0,
        } }] });
        start(fleet, "coder", &script).await;
        wait_for_queue(fleet).await;
        let stop = json!({ "tool_calls": [
            { "tool": "cancel", "input": { "tasks": ["editor"] } },
            { "tool": "wait", "input": { "tasks": ["sender"] } },
        ] });
        send(fleet, 2, &stop).await;
        let history = events(fleet, "1").await;
        let replies = json!([
            "The agent stopped before taking the message.",
            "The agent was interrupted before finishing."
        ])
        .to_string();
        assert!(
            history
                .iter()
                .any(|event| event["output"]["content"][0]["text"] == replies)
        );
    });
}

#[test]
fn messages_in_the_spawning_response_wait_for_publication() {
    run_config(codemode_config(), async |fleet, _| {
        setup(fleet).await;
        let mut denied = ask("not allowed");
        denied["tool"] = "restricted".into();
        let script = json!({ "tool_calls": [ask("one"), denied, ask("two"), spawn()] });
        start(fleet, "coder", &script).await;
        let history = events(fleet, "1").await;
        let result = |index: usize| {
            let id = &history[1]["output"][index]["id"];
            &history
                .iter()
                .find(|event| event["type"] == "tool_result" && event["call_id"] == *id)
                .unwrap()["output"]
        };
        assert_eq!(result(0)["content"][0]["text"], "You said: one");
        assert_eq!(result(1)["is_error"], true);
        assert_eq!(result(2)["content"][0]["text"], "You said: two");
        let children = children(fleet, "idle", 1).await;
        assert_eq!(
            events(fleet, children[0]["id"].as_str().unwrap())
                .await
                .len(),
            6
        );
    });
}

#[test]
fn a_nested_script_stops_only_its_own_child_and_reuses_the_name() {
    run_config(inspection::inspection_config(), async |fleet, _| {
        inspection::grant(fleet, "inspect", json!({ "inspection": "subtree" })).await;
        put_coder(
            fleet,
            &[
                ("spawn_agent", "agents:spawn_agent"),
                ("message_agent", "agents:message_agent"),
                ("stop_agent", "agents:stop_agent"),
                ("read_agent", "inspect:read_agent"),
                ("inspect_agent", "inspect:inspect_agent"),
            ],
        )
        .await;
        let role = json!({
            "model": { "name": "sandbox:scripted" },
            "tools": { "read_agent": {"name": "inspect:read_agent"} }
        });
        let (status, _) = put(fleet, "/roles/watcher", None, &role).await;
        assert_eq!(status, StatusCode::CREATED);
        let code = r"
            const prompt = JSON.stringify({tool_calls:[{
                tool:'read_agent', input:{wait:true, reasons:['refused']}
            }]});
            const {id,task} = await tools.spawn_agent({task:'a',role:'watcher',prompt});
            const b = await tools.spawn_agent({task:'b',role:'helper'});
            await tools.read_agent({agent:id,types:['model_response'],wait:true});
            await tools.execute({code:`return await tools.stop_agent({agent:'${id}'})`});
            const old = await tools.inspect_agent({agent:id});
            const fresh = await tools.spawn_agent({task,role:'helper'});
            await tools.stop_agent({agent:id});
            const ask = agent => tools.message_agent({agent,prompt:'here'});
            return [typeof id,task,old.state,old.last_turn.reason,id!==fresh.id,
                    await ask(task), await ask(b.task)];
        ";
        let outputs = run_code(fleet, &[code]).await;
        assert_eq!(outputs[0]["is_error"], false, "{outputs:?}");
        let observed: Value =
            serde_json::from_str(outputs[0]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(
            observed,
            json!([
                "string",
                "a",
                "ended",
                "interrupted",
                true,
                "You said: here",
                "You said: here"
            ])
        );
        children(fleet, "ended", 3).await;
    });
}

#[test]
fn a_second_supervisor_handles_a_refusal_while_the_first_is_waiting() {
    run_config(inspection::inspection_config(), async |fleet, _| {
        inspection::grant(fleet, "inspect", json!({ "inspection": "subtree" })).await;
        put_coder(
            fleet,
            &[
                ("spawn_agent", "agents:spawn_agent"),
                ("stop_agent", "agents:stop_agent"),
                ("message_agent", "agents:message_agent"),
                ("read_agent", "inspect:read_agent"),
                ("inspect_agent", "inspect:inspect_agent"),
            ],
        )
        .await;
        let code = r"
            const spawn = task => tools.spawn_agent({task, role:'helper'});
            const a = await spawn('a'), b = await spawn('b');
            const supervise = async ({id,task}) => {
                const page = await tools.read_agent({
                    agent:id, types:['turn_end'], reasons:['refused'], wait:true
                });
                await tools.stop_agent({agent:id});
                return [task, page.events[0].reason];
            };
            const first = Promise.race([supervise(a),supervise(b)]);
            const prompt = JSON.stringify({refusal:'No.'});
            await tools.message_agent({agent:b.task, prompt}).catch(() => null);
            const result = await first;
            const state = async ({id}) => (await tools.inspect_agent({agent:id})).state;
            return [result,await state(a),await state(b)];
        ";
        let outputs = run_code(fleet, &[code]).await;
        assert_eq!(outputs[0]["is_error"], false, "{outputs:?}");
        assert_eq!(
            outputs[0]["content"][0]["text"],
            r#"[["b","refused"],"idle","ended"]"#
        );
        children(fleet, "ended", 2).await;
    });
}

#[test]
fn scripts_cannot_stop_task_owned_children_by_id() {
    run_config(codemode_config(), async |fleet, _| {
        setup(fleet).await;
        start(fleet, "coder", &json!({"tool_calls":[spawn()]})).await;
        let child = &children(fleet, "idle", 1).await[0];
        let code = format!("return await tools.stop_agent({{agent:{}}})", child["id"]);
        let script = json!({"tool_calls":[{"tool":"execute","input":{"code":code}}]});
        send(fleet, 2, &script).await;
        let history = events(fleet, "1").await;
        let result = history
            .iter()
            .rfind(|event| event["type"] == "tool_result")
            .unwrap();
        assert_eq!(result["output"]["is_error"], true);
        assert_eq!(children(fleet, "idle", 1).await[0]["id"], child["id"]);
        let cancel = json!({"tool_calls":[{"tool":"cancel","input":{"tasks":["editor"]}}]});
        send(fleet, 3, &cancel).await;
        assert_eq!(children(fleet, "ended", 1).await[0]["id"], child["id"]);
    });
}
