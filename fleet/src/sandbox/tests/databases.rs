use super::*;

#[test]
fn a_script_and_its_children_coordinate_through_sql_alone() {
    swarm(2);
}

#[test]
#[ignore = "full scripted swarm"]
fn thousand_workers() {
    swarm(1000);
}

fn sql_config() -> Config {
    let mut config = codemode_config();
    config.plugins.insert(
        "sql".parse().unwrap(),
        crate::PluginConfig::Local {
            path: plugins().join("fleet_plugin_sql.wasm"),
        },
    );
    config
}

async fn enable_providers(fleet: &Fleet) {
    for (name, provider) in [
        (
            "codemode",
            json!({"plugin":"codemode", "capabilities":{"tool_access":true, "blobs":true}}),
        ),
        ("denied", json!({"plugin":"sql"})),
        (
            "db",
            json!({"plugin":"sql", "capabilities":{"databases":true}}),
        ),
    ] {
        let (status, _) = put_provider(fleet, name, None, &provider).await;
        assert_eq!(status, StatusCode::CREATED);
    }
}

async fn roles(fleet: &Fleet) {
    let worker = json!({
        "model": {"name":"sandbox:scripted"},
        "tools": { "sql": {"name":"db:sql"} }
    });
    let coder = json!({
        "model": {"name":"sandbox:scripted"},
        "tools": {
            "execute": {"name":"codemode:execute"},
            "spawn_agent": {"name":"agents:spawn_agent"},
            "create_database": {"name":"db:create_database"},
            "denied": {"name":"denied:create_database"},
            "sql": {"name":"db:sql"}
        }
    });
    for (path, role) in [("/roles/worker", worker), ("/roles/coder", coder)] {
        let (status, _) = put(fleet, path, None, &role).await;
        assert_eq!(status, StatusCode::CREATED);
    }
}

#[test]
fn code_can_recover_a_database_only_with_a_separate_grant() {
    run_config(sql_config(), async |fleet, registry| {
        for (name, grant) in [
            ("db", "databases"),
            ("catalog", "list_databases"),
            ("wrong", "list_tasks"),
        ] {
            let provider = json!({ "plugin": "sql", "capabilities": { (grant): true } });
            let (status, _) = put_provider(fleet, name, None, &provider).await;
            assert_eq!(status, StatusCode::CREATED);
        }
        let list = registry.tool_list("catalog").await.unwrap().unwrap();
        let (_, default) = list
            .toolkits()
            .find(|(name, _)| *name == "default")
            .unwrap();
        assert_eq!(default.len(), 2);
        assert!(!default.contains_key(&"list_databases".into()));
        put_coder(
            fleet,
            &[
                ("create_database", "db:create_database"),
                ("sql", "db:sql"),
                ("denied", "db:list_databases"),
                ("list_tasks", "wrong:list_databases"),
                ("mine", "catalog:list_databases"),
            ],
        )
        .await;
        let create = r"
            const database = await tools.create_database({});
            await tools.sql({database, sql:'CREATE TABLE jobs AS SELECT 42 AS id'});
        ";
        let recover = r"
            const [database] = await tools.mine({});
            return (await tools.sql({database, sql:'SELECT id FROM jobs'})).rows;
        ";
        let outputs = run_code(
            fleet,
            &[
                create,
                "return await tools.denied({})",
                "return await tools.list_tasks({})",
                "return await tools.mine({agent: 2})",
                recover,
            ],
        )
        .await;

        assert_eq!(outputs[0]["is_error"], false);
        assert_eq!(outputs[1]["is_error"], true);
        assert_eq!(outputs[2]["is_error"], true);
        assert_eq!(outputs[3]["is_error"], true);
        assert_eq!(outputs[4]["content"][0]["text"], "[[42]]");
    });
}

fn swarm(n: u32) {
    run_with_timeout(sql_config(), Duration::from_secs(420), async |fleet, _| {
        enable_providers(fleet).await;
        roles(fleet).await;
        let script = r"
            const database = await tools.create_database({});
            const run = (sql, wait=false) => tools.sql({database, sql, wait});
            await run(`CREATE TABLE ready(id INTEGER PRIMARY KEY);
                       CREATE TABLE gate(id INTEGER PRIMARY KEY);
                       CREATE TABLE done(id INTEGER PRIMARY KEY)`);
            const step = (sql, wait=false) => ({tool_calls:[{tool:'sql',input:{database,sql,wait}}]});
            for (let i=0; i<n; i++) {
                const prompt = JSON.stringify({steps:[
                    step(`INSERT INTO ready VALUES(${i})`),
                    step(`INSERT INTO done SELECT id FROM gate WHERE id=${i} RETURNING id`, true)
                ]});
                await tools.spawn_agent({task:`w${i}`, role:'worker', prompt});
            }
            await run(`SELECT count(*) FROM ready HAVING count(*)=${n}`, true);
            await run(`INSERT INTO gate SELECT * FROM ready`);
            const done = await run(`SELECT count(*) FROM done HAVING count(*)=${n}`, true);
            return done.rows[0][0];
        ";
        let script = format!("const n = {n};{script}");
        let outputs = run_code(fleet, &["return await tools.denied({})", &script]).await;
        assert_eq!(outputs[0]["is_error"], true);
        assert_eq!(outputs[1]["content"][0]["text"], n.to_string());
    });
}

#[test]
fn restarting_with_a_pending_claim_delivers_one_result() {
    runtime().block_on(async {
        let dir = temporary_directory();
        let mut database = Value::Null;
        for restarted in [false, true] {
            let _permit = fleet_permit().await;
            let store = Store::open(dir.join("fleet.db")).unwrap();
            let (fleet, providers) = open_store(sql_config(), &directory(), store).await.unwrap();
            enable_providers(&fleet).await;
            let registry = providers.registry();
            let run = fleet.run(registry, registry, registry);
            let test = async {
                if restarted {
                    let insert = json!({
                        "tool_calls": [{ "tool": "sql", "input": {
                            "database": database, "sql": "INSERT INTO jobs VALUES(7)"
                        } }]
                    });
                    send(&fleet, 2, &insert).await;
                    fleet.wait_for_turn_end(2.into(), 1.into()).await.unwrap();
                    let history = events(&fleet, "2").await;
                    let results = history.iter().filter(|event| event["type"] == "tool_result")
                        .map(|event| event["output"]["content"][0]["text"].as_str().unwrap())
                        .collect::<Vec<_>>();
                    assert_eq!(results.len(), 2);
                    let claim: Value = serde_json::from_str(results[1]).unwrap();
                    assert_eq!(claim["rows"], json!([[7]]));
                } else {
                    roles(&fleet).await;
                    let code = r"
                        const database = await tools.create_database({});
                        await tools.sql({database, sql:'CREATE TABLE jobs(id INTEGER PRIMARY KEY)'});
                        return database;
                    ";
                    database = run_code(&fleet, &[code]).await[0]["content"][0]["text"].clone();
                    let claim = json!({
                        "tool_calls": [
                            { "tool": "sql", "input": {
                                "database": database,
                                "sql": "DELETE FROM jobs RETURNING id",
                                "wait": true
                            } },
                            { "tool": "sql", "input": { "database": database, "sql": "SELECT 1" } }
                        ]
                    });
                    let worker = json!({ "id": "2", "role": "worker", "message": message(1, &claim) });
                    let (status, _) = call(&fleet, "POST", "/agents", Some(&worker)).await;
                    assert_eq!(status, StatusCode::CREATED);
                    while !events(&fleet, "2").await.iter().any(|event| event["type"] == "tool_result") {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                }
                fleet.shutdown();
            };
            tokio::time::timeout(Duration::from_secs(60), future::join(run, test)).await.unwrap();
            providers.shutdown().await;
        }
        fs::remove_dir_all(dir).unwrap();
    });
}
