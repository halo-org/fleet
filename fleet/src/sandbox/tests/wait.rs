use super::*;

#[test]
fn a_message_can_release_a_join_before_the_producer_finishes() {
    run_config(codemode_config(), async |fleet, _| {
        put_coder(fleet, &[]).await;
        enable_code_messages(fleet).await;
        let script = json!({ "steps": [
            { "tool_calls": [{ "tool": "execute", "input": {
                "task": "watch", "background_after_ms": 0,
                "code": "return await agent.consumed(await agent.send('tick'))",
            } }] },
            { "tool_calls": [
                { "tool": "tasks__wait", "input": {
                    "tasks": ["watch"], "messages": true, "until": "all",
                } },
                { "tool": "tasks__wait", "input": {
                    "tasks": ["watch"], "messages": true, "until": "any",
                } },
            ] },
            { "tool_calls": [{ "tool": "tasks__wait", "input": { "tasks": ["watch"] } }] },
            { "text": "Done." },
        ] });

        let end = start(fleet, "coder", &script).await;
        let history = events(fleet, "1").await;
        let results = history
            .iter()
            .filter(|event| event["type"] == "tool_result")
            .map(|event| {
                assert_eq!(event["output"]["is_error"], false);
                event["output"]["content"][0]["text"].as_str().unwrap()
            })
            .collect::<Vec<_>>();

        assert_eq!(history[4]["type"], "input");
        assert_eq!(history[4]["content"][0]["text"], "tick");
        assert_eq!(history[4]["origin"]["call_id"], history[2]["call_id"]);
        assert!(results.contains(&"Still running: watch.\nA new message arrived."));
        assert_eq!(results.len(), 4);
        assert!(results.contains(&"true"));
        assert_eq!(results.last(), Some(&"Finished: watch."));
        assert_eq!(
            history
                .iter()
                .filter(|event| event["type"] == "turn_end")
                .count(),
            1
        );
        assert_eq!(end.payload, TurnEnd::Completed);
    });
}

#[test]
fn nested_waits_share_one_input_without_returning_its_content() {
    run_config(codemode_config(), async |fleet, _| {
        put_coder(fleet, &[]).await;
        enable_code_messages(fleet).await;
        let code = r"
            const first = await agent.send('for the model');
            const second = await agent.send('later');
            const waits = await Promise.all([
                tools.tasks.wait({messages: true}),
                tools.tasks.wait({messages: true, until: 'any'}),
            ]);
            return [...waits, await agent.consumed(first), await agent.withdraw(second)];
        ";

        let outputs = run_code(fleet, &[code]).await;
        let history = events(fleet, "1").await;

        assert_eq!(
            event_types(&history),
            [
                "input",
                "model_response",
                "input",
                "tool_result",
                "model_response",
                "turn_end"
            ]
        );
        assert_eq!(history[2]["content"][0]["text"], "for the model");
        assert_eq!(
            outputs[0]["content"][0]["text"],
            r#"["A new message arrived.","A new message arrived.",true,true]"#
        );
    });
}

#[test]
fn background_code_cannot_accept_input_even_before_its_timer_fires() {
    run_config(codemode_config(), async |fleet, _| {
        put_coder(fleet, &[]).await;
        enable_code_messages(fleet).await;
        let code = r"
            const id = await agent.send('pending');
            const error = await tools.tasks.wait({messages: true}).catch(e => e.message);
            return [error, await agent.withdraw(id)];
        ";
        let script = json!({ "tool_calls": [{ "tool": "execute", "input": {
            "code": code, "task": "watch", "background_after_ms": 60000,
        } }] });
        start(fleet, "coder", &script).await;
        let results = code_results(fleet, 1).await;
        let output = json_text(&results[0]);
        assert!(output[0].as_str().unwrap().contains("foreground"));
        assert_eq!(output[1], true);
    });
}
