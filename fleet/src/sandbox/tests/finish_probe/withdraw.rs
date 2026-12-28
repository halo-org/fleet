use super::{execute, *};

#[test]
fn slots_and_tokens_in_quickjs() {
    run_config(codemode_config(), async |fleet, _| {
        setup(fleet).await;
        let cases = [
            (
                r"await Promise.all([tools.hidden({set:['k','x',true]}), tools.hidden({set:['k','x',true]})]);
                return await tools.hidden({set:['k','x',false]})",
                "set",
                0,
            ),
            (
                r"await Promise.all([tools.hidden({set:['k','x',true]}), tools.hidden({set:['k','y',true]})]);
                return await tools.hidden({set:['k','x',false]})",
                "set",
                1,
            ),
            (
                r"return await tools.hidden({ops:[{set:['on','x',true]}, {set:['off','x',false]},
                {set:['on','x',true]}, {set:['off','y',true]}]})",
                "set/set/set/conflict",
                0,
            ),
            (
                r"const [a,b] = await Promise.all([tools.hidden({request:'k'}), tools.hidden({request:'k'})]);
                if (a === b) throw 'collision';
                return (await Promise.all([tools.hidden({withdraw:a}),tools.hidden({withdraw:a})])).join('/')",
                "withdrawn/withdrawn",
                1,
            ),
            (
                r"const a = await tools.execute({code:`return await tools.hidden({request:'k'})`});
                return await tools.hidden({withdraw:a})",
                "withdrawn",
                0,
            ),
            (
                r"const [a,b,c,d] = (await tools.hidden({ops:[{request:'k'},{withdraw:0},{request:'k'},{request:'new'}]})).split('/');
                if (a !== c || c === d) throw 'wrong identity';
                return await tools.hidden({withdraw:c})",
                "withdrawn",
                1,
            ),
            (
                r"const steps = JSON.parse(await tools.wrap({steps:[
                {call:['k','hidden',{request:'r'}]}, {call:['k','hidden',{request:'r'}]},
                {checkpoint:['done',['k']]}, {call:['k','hidden',{request:'r'}]}
            ]}));
            const old = steps[0].text[0];
            if (old !== steps[1].text[0] || old === steps[3].text[0]) throw 'wrong generation';
            return await tools.hidden({withdraw:old})",
                "withdrawn",
                1,
            ),
            (
                r"return await tools.hidden({request:'k',fail:true}).catch(() => 'caught')",
                "caught",
                1,
            ),
        ];
        let steps = cases
            .iter()
            .map(|(code, _, _)| json!({"tool_calls":[execute(code)]}))
            .collect::<Vec<_>>();
        start(fleet, "prober", &json!({"steps":steps})).await;
        let history = events(fleet, "1").await;
        let results = history
            .iter()
            .filter(|e| e["type"] == "tool_result")
            .collect::<Vec<_>>();
        assert_eq!(results.len(), cases.len());
        for (result, (code, expected, count)) in results.into_iter().zip(cases) {
            assert_eq!(
                result["output"]["content"][0]["text"], expected,
                "{code}: {result}"
            );
            assert_eq!(
                sample(fleet, &result["call_id"]).await,
                (count, count != 0),
                "{code}"
            );
        }
    });
}

#[test]
fn retry_after_withdrawal_does_not_resurrect_either_kind() {
    run_config(codemode_config(), async |fleet, _| {
        setup(fleet).await;
        let code = r"return await tools.hidden({
            ops:[{request:'r'}, {withdraw:0}, {set:['on','x',true]}, {set:['off','x',false]}],
            retry:{ops:[{request:'r'}, {set:['on','x',true]}]}
        })";
        start(fleet, "prober", &json!({"tool_calls":[execute(code)]})).await;
        let result = &events(fleet, "1").await[2];
        assert!(
            result["output"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .ends_with("/set"),
            "{result}"
        );
        assert_eq!(sample(fleet, &result["call_id"]).await, (0, false));
    });
}

#[test]
fn async_driver_never_qualifies() {
    run_config(fixture_config(), async |fleet, _| {
        let provider = json!({
            "plugin":"fixture", "config":{"tools":["probe"],"async":"probe"},
            "capabilities":{"workers":true,"tool_calls":true}
        });
        let (status, _) = put_provider(fleet, "fixture", None, &provider).await;
        assert_eq!(status, StatusCode::CREATED);
        let role = json!({
            "model":{"name":"sandbox:scripted"}, "tools":{"publish":{"name":"fixture:probe"}}
        });
        let (status, _) = put(fleet, "/roles/prober", None, &role).await;
        assert_eq!(status, StatusCode::CREATED);
        let script = json!({"tool_calls":[{"tool":"publish","input":{"request":"r"}}]});
        start(fleet, "prober", &script).await;
        let outputs = code_results(fleet, 1).await;
        assert!(!outputs[0].is_error);
        let history = events(fleet, "1").await;
        assert_eq!(
            sample(fleet, &history[1]["output"][0]["id"]).await,
            (1, false)
        );
    });
}

#[test]
fn live_drivers_are_isolated_and_interruption_disqualifies_both() {
    run_config(codemode_config(), async |fleet, _| {
        setup(fleet).await;
        let waiting = execute("await tools.hidden({request:'k'}); await sleep(60000)");
        let script = json!({"tool_calls":[waiting,waiting]});
        let agent = json!({"id":"1","role":"prober","message":message(1,&script)});
        let (status, _) = call(fleet, "POST", "/agents", Some(&agent)).await;
        assert_eq!(status, StatusCode::CREATED);
        let (a, b) = loop {
            let history = events(fleet, "1").await;
            if let Some(response) = history.get(1) {
                let driver = |i: usize| {
                    fleet.blob_store().tool_call_access(
                        1.into(),
                        response["output"][i]["id"].as_str().unwrap().into(),
                    )
                };
                let (a, b) = (driver(0), driver(1));
                if a.turn_end_probe().await.unwrap() == (1, false)
                    && b.turn_end_probe().await.unwrap() == (1, false)
                {
                    break (a, b);
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        let token = a.request_turn_end("k").await.unwrap();
        let error = b.withdraw_turn_end(&token).await.unwrap_err();
        assert!(matches!(error, fleet_store::StoreError::Conflict(_)));
        fleet
            .interrupt_agent("stop".into(), 1.into(), false, None)
            .await
            .unwrap();
        let end = fleet.wait_for_turn_end(1.into(), 1.into()).await.unwrap();
        assert_eq!(end.payload, TurnEnd::Interrupted);
        assert_eq!(a.turn_end_probe().await.unwrap(), (2, false));
        assert_eq!(b.turn_end_probe().await.unwrap(), (1, false));
    });
}

#[test]
fn another_driver_cannot_withdraw() {
    run_config(codemode_config(), async |fleet, _| {
        setup(fleet).await;
        let direct = json!({"tool":"publish", "input":{"request":"r"}});
        start(fleet, "prober", &json!({"tool_calls":[direct]})).await;
        let result = &events(fleet, "1").await[2];
        let token = &result["output"]["content"][0]["text"];
        let code = format!(
            "await tools.hidden({{request:'r'}}); return await tools.hidden({{withdraw:{token}}})"
        );
        send(fleet, 2, &json!({"tool_calls":[execute(&code)]})).await;
        let results = code_results(fleet, 2).await;
        assert_eq!(text(&results[1]), "conflict");
        let access = fleet
            .blob_store()
            .tool_call_access(1.into(), result["call_id"].as_str().unwrap().into());
        let error = access
            .withdraw_turn_end(token.as_str().unwrap())
            .await
            .unwrap_err();
        assert!(matches!(error, fleet_store::StoreError::ScopeClosed));
        assert_eq!(access.turn_end_probe().await.unwrap(), (1, true));
    });
}
