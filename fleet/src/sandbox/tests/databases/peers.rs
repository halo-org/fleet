use super::*;

#[test]
fn siblings_reduce_a_ring_without_a_parent_relay() {
    run_config(sql_config(), async |fleet, _| {
        enable_providers(fleet).await;
        roles(fleet).await;
        let peer = json!({
            "model": {"name":"sandbox:scripted"},
            "tools": {
                "sql": {"name":"db:sql"},
                "ask": {"name":"agents:message_agent"}
            }
        });
        let (status, _) = put(fleet, "/roles/peer", None, &peer).await;
        assert_eq!(status, StatusCode::CREATED);
        let code = r"
            const database = await tools.create_database({});
            const run = (sql,wait=false) => tools.sql({database,sql,wait});
            await run(`CREATE TABLE hop(round, dest, total, PRIMARY KEY(round,dest))`);
            const step = (sql,params,wait=false) => ({tool_calls:[
                {tool:'sql',input:{database,sql,params,wait}}
            ]});
            const ids = [];
            for (let i=0; i<4; i++) {
                const steps = [];
                if (i===1) {
                    for (const agent of ['p0',ids[0]]) {
                        steps.push({tool_calls:[{tool:'ask',input:{agent,prompt:'hello'}}]});
                    }
                }
                steps.push(step('INSERT INTO hop VALUES(0,?,?)',[i,i+1]));
                for (let r=1; r<4; r++) {
                    steps.push(step(`INSERT INTO hop SELECT ?,?,total+? FROM hop
                                     WHERE round=? AND dest=? RETURNING total`,
                                    [r,i,i+1,r-1,(i+3)%4],true));
                }
                const prompt = JSON.stringify({steps});
                const role = i===1 ? 'peer' : 'worker';
                const child = await tools.spawn_agent({task:`p${i}`,role,prompt});
                ids.push(child.id);
            }
            const result = await run(`SELECT min(total),max(total) FROM hop
                                      WHERE round=3 HAVING count(*)=4`,true);
            return [ids[1],result.rows];
        ";
        let outputs = run_code(fleet, &[code]).await;
        let text = outputs[0]["content"][0]["text"].as_str().unwrap();
        assert_eq!(outputs[0]["is_error"], false, "{text}");
        let result: Value = serde_json::from_str(text).unwrap();
        assert_eq!(result[1], json!([[10, 10]]));
        let history = events(fleet, result[0].as_str().unwrap()).await;
        let errors = history
            .iter()
            .filter(|e| e["output"]["is_error"] == true)
            .count();
        assert_eq!(errors, 2, "{history:?}");
    });
}

#[test]
fn one_detached_script_two_questions_later_reply_unlocks_earlier() {
    run_config(sql_config(), async |fleet, _| {
        enable_providers(fleet).await;
        roles(fleet).await;
        enable_code_messages(fleet).await;
        let setup = r"
            const database = await tools.create_database({});
            await tools.sql({database,sql:'CREATE TABLE answers(id PRIMARY KEY, value)'});
            return database;
        ";
        let database = run_code(fleet, &[setup]).await[0]["content"][0]["text"].clone();
        let code = r#"
            const get = async id => (await tools.sql({database,wait:true,
                sql:'DELETE FROM answers WHERE id=? RETURNING value',params:[id]})).rows[0][0];
            const first = get('a');
            const second = get('b');
            const id = await agent.send(`Answer b then a via ${database}`);
            const b = await second;
            await tools.sql({database,sql:"INSERT INTO answers VALUES('ack',?)",params:[b]});
            return [await first,b,await agent.consumed(id)];
        "#;
        let code = format!("const database = {database};{code}");
        let script = json!({"steps":[
            {"tool_calls":[{"tool":"execute","input":{
                "task":"dialog","background_after_ms":0,"code":code
            }}]},
            {"text":"Ready."},
            {"tool_calls":[{"tool":"sql","input":{
                "database":database,"sql":"INSERT INTO answers VALUES('b',40)"
            }}]},
            {"tool_calls":[{"tool":"sql","input":{
                "database":database,"wait":true,
                "sql":"INSERT INTO answers SELECT 'a',value+2 FROM answers WHERE id='ack' RETURNING value"
            }}]}
        ]});
        send(fleet, 2, &script).await;
        let results = code_results(fleet, 4).await;
        assert!(results.iter().all(|o| !o.is_error), "{results:?}");
        assert!(results.iter().skip(1).any(|o| text(o) == "[42,40,true]"));
    });
}

#[test]
fn an_old_database_grant_can_answer_a_new_foreground_call_before_input() {
    run_config(sql_config(), async |fleet, _| {
        enable_providers(fleet).await;
        roles(fleet).await;
        enable_code_messages(fleet).await;
        let setup = r"
            const database = await tools.create_database({});
            await tools.sql({database,sql:'CREATE TABLE replies(id PRIMARY KEY, value)'});
            return database;
        ";
        let database = run_code(fleet, &[setup]).await[0]["content"][0]["text"].clone();
        let code = r#"
            const id = await agent.send('question');
            const rejected = await agent.consumed(id).catch(e => e.message.includes('foreground'));
            const reply = tools.sql({database,wait:true,
                sql:"DELETE FROM replies WHERE id=7 RETURNING value"});
            await agent.edit(id,'waiting');
            return [rejected,(await reply).rows,await agent.withdraw(id)];
        "#;
        let code = format!("const database = {database};{code}");
        let script = json!({"tool_calls":[{"tool":"execute","input":{"code":code}}]});
        let rescue = async {
            let mut revision = fleet_kit::Revision::default();
            loop {
                let updates = fleet.updates(1.into(), revision).await.unwrap();
                revision = updates.revision;
                if let [fleet_kit::MessageRecord::Pending { message, .. }] =
                    updates.messages.as_slice()
                    && message.content == [ContentBlock::Text("waiting".into())]
                {
                    break;
                }
            }
            let inject = json!({"tool_calls":[{"tool":"sql","input":{
                "database":database,"sql":"INSERT INTO replies VALUES(7,'other tree')"
            }}]});
            let worker = json!({"id":"2","role":"worker","message":message(1,&inject)});
            let (status, _) = call(fleet, "POST", "/agents", Some(&worker)).await;
            assert_eq!(status, StatusCode::CREATED);
        };
        Box::pin(future::join(send(fleet, 2, &script), rescue)).await;
        let results = code_results(fleet, 2).await;
        assert_eq!(
            json_text(&results[1]),
            json!([true, [["other tree"]], true])
        );
    });
}

#[test]
fn racing_receives_claims_both_even_if_only_one_result_is_used() {
    run_config(sql_config(), async |fleet, _| {
        enable_providers(fleet).await;
        roles(fleet).await;
        let code = r"
            const database = await tools.create_database({});
            const run = (sql,wait=false) => tools.sql({database,sql,wait});
            await run('CREATE TABLE q(id INTEGER PRIMARY KEY); INSERT INTO q VALUES(1),(2)');
            const claim = where => run(`DELETE FROM q WHERE ${where} RETURNING id`,true);
            const winner = await Promise.race([claim('id=1'),claim('id=2')]);
            const left = await run('SELECT count(*) FROM q HAVING count(*)=0',true);
            await run('INSERT INTO q VALUES(1),(2)');
            const selected = await claim('id=(SELECT min(id) FROM q WHERE id IN (1,2))');
            const rest = await run('SELECT id FROM q');
            return [winner.rows.length,left.rows,selected.rows,rest.rows];
        ";
        let outputs = run_code(fleet, &[code]).await;
        assert_eq!(outputs[0]["content"][0]["text"], "[1,[[0]],[[1]],[[2]]]");
    });
}
