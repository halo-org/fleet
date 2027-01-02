use super::*;

#[test]
fn adaptive() {
    runtime().block_on(experiment());
}

async fn experiment() {
    let dir = temporary_directory();
    for restart in [false, true] {
        let mut config = inspection::inspection_config();
        config.plugins.insert(
            "sql".parse().unwrap(),
            crate::PluginConfig::Local {
                path: plugins().join("fleet_plugin_sql.wasm"),
            },
        );
        let store = Store::open(dir.join("fleet.db")).unwrap();
        let (fleet, providers) = open_store(config, &directory(), store).await.unwrap();
        inspection::grant(&fleet, "inspect", json!({"inspection":"subtree"})).await;
        let db = json!({"plugin":"sql","capabilities":{"databases":true}});
        assert_eq!(
            put_provider(&fleet, "db", None, &db).await.0,
            StatusCode::CREATED
        );
        let cm = json!({"plugin":"codemode","capabilities":{"blobs":true,"tool_access":true,"agents":true}});
        assert_eq!(
            put_provider(&fleet, "codemode", None, &cm).await.0,
            StatusCode::CREATED
        );
        let registry = providers.registry();
        let run = fleet.run(registry, registry, registry);
        let test = async {
            if !restart {
                let mut role =
                    json!({"model":{"name":"sandbox:scripted"},"tools":{"sql":{"name":"db:sql"}}});
                assert_eq!(
                    put(&fleet, "/roles/worker", None, &role).await.0,
                    StatusCode::CREATED
                );
                for name in [
                    "codemode:execute",
                    "db:create_database",
                    "agents:spawn_agent",
                    "agents:stop_agent",
                    "inspect:read_agent",
                ] {
                    role["tools"][name.split_once(':').unwrap().1] = json!({"name":name});
                }
                assert_eq!(
                    put(&fleet, "/roles/coder", None, &role).await.0,
                    StatusCode::CREATED
                );
                let setup = "const database=await tools.create_database({}); await tools.sql({database,sql:'CREATE TABLE phase(name TEXT PRIMARY KEY)'}); return database;";
                let output = run_code(&fleet, &[setup]).await;
                let db = &output[0]["content"][0]["text"];
                let code = format!(
                    r#"const database={db}, requests=[["ink",2],["wax",4],["ink",5]], fault=true;
{}"#,
                    include_str!("job.js")
                );
                let a = json!({"tool_calls":[{"tool":"execute","input":{"code":code,"task":"A","background_after_ms":0}}]});
                send(&fleet, 2, &a).await;
                let b = format!(
                    r#"const database={db};
                        const q = sql => tools.sql({{database,sql,wait:true}});
                        await q("INSERT INTO phase SELECT 'B' FROM phase WHERE name='ready' RETURNING name");
                        await q("SELECT 1 FROM phase WHERE name='notified'");
                        await sleep(1500);
                        return (await q('SELECT sum(sample) FROM need')).rows;"#
                );
                let script = json!({"tool_calls":[{"tool":"execute","input":{"code":b}}]});
                let status = call(
                    &fleet,
                    "POST",
                    "/agents/1/messages",
                    Some(&message(3, &script)),
                )
                .await
                .0;
                assert_eq!(status, StatusCode::CREATED);
            }
            let mut revision = fleet_kit::Revision::default();
            for _ in 0..500 {
                let history = events(&fleet, "1").await;
                let results = history
                    .iter()
                    .filter(|e| e["type"] == "tool_result")
                    .map(|e| &e["output"])
                    .collect::<Vec<_>>();
                for r in &results {
                    assert_eq!(r["is_error"], false, "{r}");
                }
                if restart && results.len() == 3 {
                    let texts = results[1..]
                        .iter()
                        .map(|r| r["content"][0]["text"].as_str().unwrap())
                        .collect::<Vec<_>>();
                    let inputs = history
                        .iter()
                        .filter(|e| e["type"] == "input")
                        .skip(3)
                        .map(|e| e["content"][0]["text"].as_str().unwrap())
                        .collect::<Vec<_>>();
                    eprintln!("results={texts:?} notices={inputs:?}");
                    assert_eq!(texts, ["[[11]]", r#"[["ink",null],[3,25],true]"#]);
                    assert_eq!(inputs, ["A: 2 reviews", "A: reduced"]);
                    let (_, page) = call(&fleet, "GET", "/agents?parent=1&state=ended", None).await;
                    assert_eq!(page["agents"].as_array().unwrap().len(), 6);
                    fleet.shutdown();
                    return;
                }
                if !restart {
                    let updates = fleet.updates(1.into(), revision).await.unwrap();
                    revision = updates.revision;
                    for record in updates.messages {
                        if let fleet_kit::MessageRecord::Pending { message, .. } = record
                            && message.content == [ContentBlock::Text("A: 2 reviews".into())]
                        {
                            eprintln!("notice pending; stopping Fleet with B active");
                            tokio::time::sleep(Duration::from_millis(100)).await;
                            fleet.shutdown();
                            return;
                        }
                    }
                    continue;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            panic!(
                "timeout restart={restart} {:?}",
                event_types(&events(&fleet, "1").await)
            );
        };
        tokio::time::timeout(Duration::from_secs(45), future::join(run, test))
            .await
            .unwrap();
        providers.shutdown().await;
    }
    fs::remove_dir_all(dir).unwrap();
}
