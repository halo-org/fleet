use super::*;

#[test]
fn only_successful_branches_can_end_the_turn_or_withdraw() {
    run_config(codemode_config(), async |fleet, _| {
        let code = json!({
            "plugin": "codemode",
            "capabilities": { "blobs": true, "tool_access": true }
        });
        let (status, _) = put_provider(fleet, "codemode", None, &code).await;
        assert_eq!(status, StatusCode::CREATED);
        let role = json!({
            "model": { "name": "sandbox:scripted" },
            "tools": {
                "execute": { "name": "codemode:execute" },
                "done": { "name": "tasks:yield" },
                "yield": { "name": "tasks:yield", "hidden": true },
                "withdraw_yield": { "name": "tasks:withdraw_yield", "hidden": true }
            }
        });
        let (status, _) = put(fleet, "/roles/monitor", None, &role).await;
        assert_eq!(status, StatusCode::CREATED);
        let end = start(
            fleet,
            "monitor",
            &json!({ "tool_calls": [{ "tool": "done" }] }),
        )
        .await;
        assert_eq!(end.payload, TurnEnd::ToolRequested);
        let history = events(fleet, "1").await;
        assert_eq!(history.len(), 4);
        assert_eq!(history[3]["reason"], "tool_requested");
        let foreign = &history[2]["output"]["content"][0]["text"];
        assert!(foreign.is_string());

        for (index, (code, expected, text)) in [
            ("const id = await tools.yield(); await tools.withdraw_yield({id}); return typeof id",
             TurnEnd::Completed, "string"),
            ("const [id,b] = await Promise.all([tools.yield(), tools.yield()]); \
              await tools.withdraw_yield({id}); await tools.withdraw_yield({id}); return id !== b",
             TurnEnd::ToolRequested, "true"),
            ("return await tools.execute({code:`await tools.yield(); return 'ok'`})",
             TurnEnd::ToolRequested, "ok"),
            ("const id = await tools.execute({code:`return await tools.yield()`}); \
              await tools.withdraw_yield({id}); return 'withdrawn'",
             TurnEnd::Completed, "withdrawn"),
            ("return await tools.execute({code:`await tools.yield(); throw 'failed'`}).catch(() => 'caught')",
             TurnEnd::Completed, "caught"),
            ("const id = await tools.yield(); return await tools.execute({code: \
              `await tools.withdraw_yield({id:'${id}'}); throw 'failed'`}).catch(() => 'caught')",
             TurnEnd::ToolRequested, "caught"),
            (&format!("return await tools.withdraw_yield({{id:{foreign}}}).catch(() => 'foreign')"),
             TurnEnd::Completed, "foreign"),
        ].into_iter().enumerate() {
            let script = json!({"tool_calls": [{ "tool": "execute", "input": { "code": code } }]});
            let end = send(fleet, index as u128 + 2, &script).await;
            let history = events(fleet, "1").await;
            let result = history.iter().rev().find(|event| event["type"] == "tool_result").unwrap();
            assert_eq!(result["output"]["content"][0]["text"], text, "{code}: {result}");
            assert_eq!(end.payload, expected, "{code}");
        }
    });
}
