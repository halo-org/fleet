use super::*;
use crate::AdminToken;
use core::{
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};
use fleet_core::{Configured, JsonObject, ToolContext, ToolOutput, Tools as _, TurnEnd};
use fleet_kit::{TurnEndEvent, WorkspaceContext, WorkspaceWrite, Workspaces, WorkspacesErrorKind};
use fleet_wasm::{WasmError, WasmRegistry};
use futures_util::future;
use http_body_util::{BodyExt as _, Full};
use hyper::{Request, StatusCode, body::Bytes, header};
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::PathBuf, process::Command, sync::OnceLock};
use tokio::sync::{Semaphore, SemaphorePermit};

const TOKEN: &str = "sandbox-test-token-0123456789abcdef";

fn directory() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("sandbox")
}

/// Returns the plugin directory from `FLEET_TEST_WASM`, or builds the plugins if that is unset.
fn plugins() -> &'static Path {
    static PLUGINS: OnceLock<PathBuf> = OnceLock::new();
    PLUGINS.get_or_init(|| {
        std::env::var_os("FLEET_TEST_WASM")
            .map_or_else(build, |directory| std::path::absolute(directory).unwrap())
    })
}

fn build() -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let target = root.join("target/sandbox-fixture");
    let output = Command::new(env!("CARGO"))
        .current_dir(root)
        .args(["build", "--offline", "--locked", "--target"])
        .args([
            "wasm32-unknown-unknown",
            "--config",
            "profile.dev.opt-level=1",
        ])
        .args(["-p", "fleet-plugin-agents", "-p", "fleet-plugin-host"])
        .args(["-p", "fleet-plugin-roles", "-p", "fleet-plugin-sandbox"])
        .args(["-p", "fleet-plugin-sprites", "-p", "fleet-plugin-tasks"])
        .args(["-p", "fleet-plugin-tools", "-p", "fleet-wasm-test-worker"])
        .arg("--target-dir")
        .arg(&target)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    target.join("wasm32-unknown-unknown/debug")
}

/// Loads the example config with the fixture plugins and additional top-level settings.
fn config(settings: Value) -> Config {
    let mut config: Value =
        serde_json::from_slice(&fs::read(directory().join("config.json")).unwrap()).unwrap();
    for (name, plugin) in config["plugins"].as_object_mut().unwrap() {
        let path = plugins().join(format!("fleet_plugin_{name}.wasm"));
        plugin["path"] = path.to_str().unwrap().into();
    }
    let Value::Object(settings) = settings else {
        panic!("settings must be an object")
    };
    for (key, value) in settings {
        config[key.as_str()] = value;
    }
    serde_json::from_value(config).unwrap()
}

/// Waits until fewer than eight tests have a Fleet open.
///
/// With its worker engine, each Fleet reserves about 8 TiB of address space for pooled
/// WebAssembly instances, and an x86-64 process can address 128 TiB. Drop the permit after the
/// Fleet and its providers.
async fn fleet_permit() -> SemaphorePermit<'static> {
    static FLEETS: Semaphore = Semaphore::const_new(8);
    FLEETS.acquire().await.unwrap()
}

fn run(test: impl AsyncFnOnce(&Fleet)) {
    run_with(json!({}), async |fleet, _| test(fleet).await);
}

/// Returns the example config with the test worker as the `fixture` plugin.
///
/// Its schema marks `token` write-only, and its requirements include credentials when the
/// config has a `token`.
fn fixture_config() -> Config {
    let mut config = config(json!({}));
    let path = plugins().join("fleet_wasm_test_worker.wasm");
    config
        .plugins
        .insert("fixture".into(), crate::PluginConfig::Local { path });
    config
}

fn run_with(settings: Value, test: impl AsyncFnOnce(&Fleet, &WasmRegistry)) {
    run_config(config(settings), test);
}

fn run_config(config: Config, test: impl AsyncFnOnce(&Fleet, &WasmRegistry)) {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let _permit = fleet_permit().await;
            let (fleet, providers) = open(config, &directory()).await.unwrap();
            let registry = providers.registry();
            tokio::time::timeout(
                Duration::from_secs(60),
                future::join(fleet.run(registry, registry, registry), async {
                    test(&fleet, registry).await;
                    fleet.shutdown();
                }),
            )
            .await
            .unwrap();
            providers.shutdown().await;
        });
}

/// Reads a file from an agent's own sandbox workspace, or returns `None` if it does not exist.
async fn workspace_file(providers: &WasmRegistry, agent: &str, path: &str) -> Option<String> {
    let id = agent.parse::<u128>().unwrap();
    let context = WorkspaceContext {
        workspace: Configured {
            name: "sandbox:default".into(),
            config: JsonObject::new(),
        },
        agent_id: id.into(),
        id: id.into(),
    };
    match Workspaces::read(providers, &context, path, 1024).await {
        Ok(bytes) => Some(String::from_utf8(bytes).unwrap()),
        Err(error)
            if fleet_core::Error::<WorkspacesErrorKind>::kind(&error)
                == WorkspacesErrorKind::FileNotFound =>
        {
            None
        }
        Err(error) => panic!("{error}"),
    }
}

/// Waits until a file is released from an agent's own sandbox workspace.
async fn wait_for_release(providers: &WasmRegistry, agent: &str, path: &str) {
    while workspace_file(providers, agent, path).await.is_some() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn call(
    fleet: &Fleet,
    method: &str,
    path: &str,
    body: Option<&Value>,
) -> (StatusCode, Value) {
    call_with(fleet, method, path, &[], body).await
}

async fn call_with(
    fleet: &Fleet,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&Value>,
) -> (StatusCode, Value) {
    static KEYS: AtomicU64 = AtomicU64::new(0);
    let key = KEYS.fetch_add(1, Ordering::Relaxed);
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .header(header::CONTENT_TYPE, "application/json")
        .header("idempotency-key", key.to_string());
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let request = request
        .body(Full::new(Bytes::from(
            body.map_or_else(String::new, Value::to_string),
        )))
        .unwrap();
    let token = AdminToken::new(TOKEN.as_ref()).unwrap();
    let response = crate::admin_auth::handle(token, fleet.clone(), request)
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap()
    };
    (status, body)
}

fn message(id: u128, script: &Value) -> Value {
    json!({
        "id": id.to_string(),
        "mode": "queue",
        "content": [{ "type": "text", "text": script.to_string() }],
    })
}

/// Creates agent 1 with message 1 and waits for its turn to end.
async fn start(fleet: &Fleet, role: &str, script: &Value) -> TurnEndEvent {
    let agent = json!({ "id": "1", "role": role, "message": message(1, script) });
    let (status, _) = call(fleet, "POST", "/agents", Some(&agent)).await;
    assert_eq!(status, StatusCode::CREATED);
    fleet.wait_for_turn_end(1.into(), 1.into()).await.unwrap()
}

/// Sends a message to agent 1 and waits for its turn to end.
async fn send(fleet: &Fleet, id: u128, script: &Value) -> TurnEndEvent {
    let message = message(id, script);
    let (status, _) = call(fleet, "POST", "/agents/1/messages", Some(&message)).await;
    assert_eq!(status, StatusCode::CREATED);
    fleet.wait_for_turn_end(1.into(), id.into()).await.unwrap()
}

async fn events(fleet: &Fleet, agent: &str) -> Vec<Value> {
    let (status, events) = call(fleet, "GET", &format!("/agents/{agent}/events"), None).await;
    assert_eq!(status, StatusCode::OK);
    events
        .as_array()
        .unwrap()
        .iter()
        .map(|event| event["payload"].clone())
        .collect()
}

/// Returns the text of agent 1's latest model response.
async fn reply(fleet: &Fleet) -> String {
    let events = events(fleet, "1").await;
    let response = events
        .iter()
        .rfind(|event| event["type"] == "model_response")
        .unwrap();
    response["output"][0]["text"].as_str().unwrap().into()
}

#[test]
fn scripted_agents_use_tools_in_an_in_memory_workspace() {
    run(async |fleet| {
        let script = json!({
            "steps": [
                { "tool_calls": [{ "tool": "write", "input": { "path": "notes.txt", "content": "hello" } }] },
                {
                    "tool_calls": [{
                        "tool": "edit",
                        "input": { "path": "notes.txt", "edits": [{ "old": "hello", "new": "hello world" }] },
                    }],
                },
                { "tool_calls": [{ "tool": "read", "input": { "path": "notes.txt" } }] },
                { "tool_calls": [{ "tool": "bash", "input": { "command": "ls" } }] },
                { "text": "Done." },
            ],
        });

        let end = start(fleet, "assistant", &script).await;

        assert_eq!(end.payload, TurnEnd::Completed);
        let results: Vec<_> = events(fleet, "1")
            .await
            .into_iter()
            .filter(|event| event["type"] == "tool_result")
            .map(|event| event["output"].clone())
            .collect();
        assert_eq!(
            results
                .iter()
                .map(|output| &output["content"][0]["text"])
                .collect::<Vec<_>>(),
            [
                "Wrote 5 bytes to notes.txt.",
                "Edited notes.txt.",
                "hello world",
                "Simulated: ls\n",
            ],
        );
        assert!(results.iter().all(|output| output["is_error"] == false));
        assert_eq!(reply(fleet).await, "Done.");
    });
}

#[test]
fn scripted_agents_delete_roles() {
    run(async |fleet| {
        for (name, tools) in [
            (
                "admin",
                json!({ "delete_role": { "name": "roles:delete_role" } }),
            ),
            ("temporary", json!({})),
        ] {
            let role = json!({ "model": { "name": "sandbox:scripted" }, "tools": tools });
            let path = format!("/roles/{name}");
            let headers = [("if-none-match", "*")];
            let (status, _) = call_with(fleet, "PUT", &path, &headers, Some(&role)).await;
            assert_eq!(status, StatusCode::CREATED);
        }
        let (_, temporary) = call(fleet, "GET", "/roles/temporary", None).await;
        let version = temporary["version"].as_str().unwrap();
        let stale = (version.parse::<u128>().unwrap() - 1).to_string();
        let delete = |version: &str| {
            json!({
                "tool_calls": [{
                    "tool": "delete_role",
                    "input": { "name": "temporary", "version": version },
                }],
            })
        };
        let script = json!({
            "steps": [delete(&stale), delete(version), delete(version), { "text": "Done." }],
        });

        start(fleet, "admin", &script).await;

        let results: Vec<_> = events(fleet, "1")
            .await
            .into_iter()
            .filter(|event| event["type"] == "tool_result")
            .map(|event| {
                let output = &event["output"];
                json!({ "text": output["content"][0]["text"], "is_error": output["is_error"] })
            })
            .collect();
        assert_eq!(
            Value::from(results),
            json!([
                {
                    "text": "Role temporary changed since it was read. Read it again before deleting it.",
                    "is_error": true,
                },
                { "text": "Role temporary was deleted.", "is_error": false },
                { "text": "Role temporary does not exist.", "is_error": true },
            ]),
        );
        let (status, _) = call(fleet, "GET", "/roles/temporary", None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    });
}

#[test]
fn delegated_agents_share_the_parent_workspace() {
    run(async |fleet| {
        let helper = json!({
            "steps": [
                { "tool_calls": [{ "tool": "read", "input": { "path": "notes.txt" } }] },
                { "text": "Read the notes." },
            ],
        });
        let script = json!({
            "steps": [
                { "tool_calls": [{ "tool": "write", "input": { "path": "notes.txt", "content": "shared" } }] },
                {
                    "tool_calls": [{
                        "tool": "delegate",
                        "input": { "role": "helper", "prompt": helper.to_string() },
                    }],
                },
                { "text": "Delegated." },
            ],
        });

        start(fleet, "assistant", &script).await;

        let (_, children) = call(fleet, "GET", "/agents?parent=1", None).await;
        let child = children["agents"][0]["id"].as_str().unwrap();
        let read = events(fleet, child)
            .await
            .into_iter()
            .find(|event| event["type"] == "tool_result")
            .unwrap();
        assert_eq!(read["output"]["content"][0]["text"], "shared");
        assert_eq!(read["output"]["is_error"], false);
        let delegated = events(fleet, "1")
            .await
            .into_iter()
            .rfind(|event| event["type"] == "tool_result")
            .unwrap();
        assert_eq!(delegated["output"]["content"][0]["text"], "Read the notes.");
        assert_eq!(reply(fleet).await, "Delegated.");
    });
}

#[test]
fn delegated_tasks_can_be_awaited_and_cancelled() {
    run(async |fleet| {
        let delegate = |task: &str, step: Value| {
            json!({
                "tool": "delegate_async",
                "input": {
                    "role": "helper",
                    "prompt": json!({ "steps": [step] }).to_string(),
                    "task": task,
                },
            })
        };
        let wait = json!({ "tool": "wait", "input": { "tasks": ["fast"] } });
        let script = json!({
            "steps": [
                {
                    "tool_calls": [
                        delegate("slow", json!({ "text": "Too late.", "delay_ms": 30000 })),
                        delegate("fast", json!({ "text": "Helped." })),
                        wait.clone(),
                    ],
                },
                { "tool_calls": [{ "tool": "cancel", "input": { "tasks": ["slow", "missing"] } }] },
                { "tool_calls": [{ "tool": "cancel", "input": { "tasks": ["slow", "fast"] } }] },
                { "tool_calls": [delegate("fast", json!({ "text": "Again." })), wait] },
                { "text": "Done." },
            ],
        });

        start(fleet, "assistant", &script).await;

        let results = loop {
            let results: Vec<_> = events(fleet, "1")
                .await
                .into_iter()
                .filter(|event| event["type"] == "tool_result")
                .map(|event| {
                    let output = &event["output"];
                    (
                        output["content"][0]["text"].as_str().unwrap().to_owned(),
                        output["is_error"].as_bool().unwrap(),
                    )
                })
                .collect();
            if results.len() == 7 {
                break results;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        let interrupted = (
            "The tool call was interrupted. Its remaining agent work is being stopped.".into(),
            true,
        );
        let stopped = ("Stopped: slow.\nAlready finished: fast.".into(), false);
        let position = |result| results.iter().position(|other| other == result).unwrap();
        assert!(position(&interrupted) < position(&stopped));
        let mut results = results;
        results.sort();
        assert_eq!(
            results,
            [
                (
                    "Another call in this conversation already uses the task name fast. Choose \
                     a different name."
                        .into(),
                    true,
                ),
                ("Finished: fast.".into(), false),
                ("Helped.".into(), false),
                (
                    "More than one call in this conversation uses these task names: fast.".into(),
                    true,
                ),
                (
                    "No call in this conversation uses these task names: missing.".into(),
                    true,
                ),
                stopped,
                interrupted,
            ]
        );
    });
}

#[test]
fn closed_subagents_release_only_their_own_workspaces() {
    run_with(json!({}), async |fleet, providers| {
        let worker = json!({
            "model": { "name": "sandbox:scripted" },
            "tools": { "write": { "name": "tools:write" } },
            "workspace": { "name": "sandbox:default" },
        });
        let (status, _) = call_with(
            fleet,
            "PUT",
            "/roles/worker",
            &[("if-none-match", "*")],
            Some(&worker),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let write = |path: &str| json!({ "tool_calls": [{ "tool": "write", "input": { "path": path, "content": path } }] });
        let delegate = |role: &str, step: Value| {
            json!({
                "tool_calls": [{
                    "tool": "delegate",
                    "input": { "role": role, "prompt": json!({ "steps": [step] }).to_string() },
                }],
            })
        };
        let script = json!({
            "steps": [
                write("notes.txt"),
                delegate("helper", write("helped.txt")),
                delegate("worker", write("own.txt")),
                { "text": "Delegated." },
            ],
        });

        start(fleet, "assistant", &script).await;

        let (_, children) = call(fleet, "GET", "/agents?parent=1", None).await;
        let worker = children["agents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|child| child["role"] == "worker")
            .unwrap()["id"]
            .as_str()
            .unwrap();
        let result = events(fleet, worker)
            .await
            .into_iter()
            .find(|event| event["type"] == "tool_result")
            .unwrap();
        assert_eq!(
            result["output"]["content"][0]["text"],
            "Wrote 7 bytes to own.txt."
        );
        tokio::time::timeout(Duration::from_secs(10), async {
            wait_for_release(providers, worker, "own.txt").await;
            let store = fleet.blob_store();
            while !store
                .workspace_releases(u64::MAX, None)
                .await
                .unwrap()
                .0
                .is_empty()
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            workspace_file(providers, "1", "notes.txt").await.as_deref(),
            Some("notes.txt")
        );
        assert_eq!(
            workspace_file(providers, "1", "helped.txt")
                .await
                .as_deref(),
            Some("helped.txt")
        );
    });
}

#[test]
fn settled_agents_release_their_workspace_and_reopen_it_when_used() {
    run_with(
        json!({ "release_settled_workspaces_after_ms": 0 }),
        async |fleet, providers| {
            let write = json!({
                "tool_calls": [{ "tool": "write", "input": { "path": "notes.txt", "content": "kept" } }],
            });
            start(fleet, "assistant", &write).await;
            assert_eq!(
                workspace_file(providers, "1", "notes.txt").await.as_deref(),
                Some("kept")
            );
            let (_, agents) = call(fleet, "GET", "/agents", None).await;
            let version = format!("\"{}\"", agents["agents"][0]["version"].as_str().unwrap());
            let (status, _) = call_with(
                fleet,
                "PUT",
                "/agents/1/inbox",
                &[("if-match", &version)],
                Some(&json!({ "state": "settled" })),
            )
            .await;
            assert_eq!(status, StatusCode::NO_CONTENT);

            tokio::time::timeout(
                Duration::from_secs(10),
                wait_for_release(providers, "1", "notes.txt"),
            )
            .await
            .unwrap();
            send(fleet, 2, &write).await;
            assert_eq!(
                workspace_file(providers, "1", "notes.txt").await.as_deref(),
                Some("kept")
            );
        },
    );
}

#[test]
fn deleted_agents_release_their_workspace() {
    run_with(json!({}), async |fleet, providers| {
        let write = json!({
            "tool_calls": [{ "tool": "write", "input": { "path": "notes.txt", "content": "kept" } }],
        });
        start(fleet, "assistant", &write).await;
        assert!(workspace_file(providers, "1", "notes.txt").await.is_some());

        let (status, _) = call(fleet, "DELETE", "/agents/1", None).await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        tokio::time::timeout(
            Duration::from_secs(10),
            wait_for_release(providers, "1", "notes.txt"),
        )
        .await
        .unwrap();
    });
}

#[test]
fn scripts_continue_across_compaction() {
    run(async |fleet| {
        let role = json!({
            "model": { "name": "sandbox:scripted" },
            "tools": {
                "read": { "name": "tools:read" },
                "write": { "name": "tools:write" },
            },
            "workspace": { "name": "sandbox:default" },
            "compaction": { "threshold": 100 },
        });
        let (status, _) = call_with(
            fleet,
            "PUT",
            "/roles/compacting",
            &[("if-none-match", "*")],
            Some(&role),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let script = json!({
            "steps": [
                { "tool_calls": [{ "tool": "write", "input": { "path": "notes.txt", "content": "kept" } }] },
                { "tool_calls": [{ "tool": "read", "input": { "path": "notes.txt" } }] },
                { "text": "Done after compaction." },
            ],
        });

        let end = start(fleet, "compacting", &script).await;

        assert_eq!(end.payload, TurnEnd::Completed);
        let events = events(fleet, "1").await;
        assert!(events.iter().any(|event| event["type"] == "compaction"));
        let read = events
            .iter()
            .rfind(|event| event["type"] == "tool_result")
            .unwrap();
        assert_eq!(read["output"]["content"][0]["text"], "kept");
        assert_eq!(reply(fleet).await, "Done after compaction.");
    });
}

#[test]
fn sign_in_reaches_plugins_and_refreshes_tokens() {
    run(async |fleet| {
        let connection = "/connections/sandbox:account";
        let credential = json!({ "credential": true });

        start(fleet, "assistant", &credential).await;
        assert_eq!(reply(fleet).await, "Not signed in.");

        let key = json!({ "method": "key", "key": "secret" });
        let (status, _) = call(
            fleet,
            "PUT",
            &format!("{connection}/credential"),
            Some(&key),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        send(fleet, 2, &credential).await;
        assert_eq!(reply(fleet).await, "Signed in with API key secret.");

        let authorize = json!({ "method": "oauth", "redirect_uri": "http://127.0.0.1:9/callback" });
        let (status, authorization) = call(
            fleet,
            "POST",
            &format!("{connection}/authorizations"),
            Some(&authorize),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let url: Url = authorization["url"].as_str().unwrap().parse().unwrap();
        assert_eq!(url.origin().ascii_serialization(), "http://127.0.0.1:1337");
        let browser = Request::get(&url[url::Position::BeforePath..])
            .body(Full::new(Bytes::new()))
            .unwrap();
        let token = AdminToken::new(TOKEN.as_ref()).unwrap();
        let redirect = crate::admin_auth::handle(token, fleet.clone(), browser)
            .await
            .unwrap();
        assert_eq!(redirect.status(), StatusCode::FOUND);
        let callback = json!({ "url": redirect.headers()[header::LOCATION].to_str().unwrap() });
        let id = authorization["id"].as_str().unwrap();
        let (status, completed) = call(
            fleet,
            "POST",
            &format!("{connection}/authorizations/{id}/callback"),
            Some(&callback),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(completed["status"], "complete");

        send(fleet, 3, &credential).await;
        assert_eq!(
            reply(fleet).await,
            "Signed in with OAuth token sandbox-access-1."
        );
        send(fleet, 4, &json!({ "refresh": true })).await;
        assert_eq!(
            reply(fleet).await,
            "Signed in with OAuth token sandbox-access-2."
        );
    });
}

#[test]
fn sign_in_discovers_the_resource_server_and_receives_the_callback() {
    run(async |fleet| {
        let connection = "/connections/sandbox:account";
        let credential = json!({ "credential": true });
        tokio::task::yield_now().await;
        let (status, connections) = call(fleet, "GET", "/connections", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            connections[0]["methods"][2],
            json!({
                "name": "resource",
                "title": "Sign in to the resource",
                "kind": "oauth",
                "resource": "http://127.0.0.1:1337/sandbox/oauth/resource",
                "available": true,
            })
        );

        let requested =
            json!({ "method": "resource", "redirect_uri": "http://127.0.0.1:9/callback" });
        let authorizations = format!("{connection}/authorizations");
        let (status, _) = call(fleet, "POST", &authorizations, Some(&requested)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let authorize = json!({ "method": "resource" });
        let (status, authorization) = call(fleet, "POST", &authorizations, Some(&authorize)).await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(
            authorization["issuer"],
            "http://127.0.0.1:1337/sandbox/oauth"
        );
        assert_eq!(
            authorization["redirect_uri"],
            "http://127.0.0.1:1337/oauth/callback"
        );
        let url: Url = authorization["url"].as_str().unwrap().parse().unwrap();
        let parameters: BTreeMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(parameters["client_id"], "sandbox-client-1");
        assert_eq!(
            parameters["redirect_uri"],
            "http://127.0.0.1:1337/oauth/callback"
        );
        let callback = browse(fleet, &url).await;
        let (status, page) = browse_page(fleet, &callback).await;
        assert_eq!(status, StatusCode::OK);
        assert!(page.contains("Signed in."));
        let (status, page) = browse_page(fleet, &callback).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(!page.contains("Signed in."));
        let id = authorization["id"].as_str().unwrap();
        let (status, completed) = call(fleet, "GET", &format!("{authorizations}/{id}"), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(completed["status"], "complete");

        start(fleet, "assistant", &credential).await;
        assert_eq!(
            reply(fleet).await,
            "Signed in with OAuth token sandbox-access-1."
        );
        send(fleet, 2, &json!({ "refresh": true })).await;
        assert_eq!(
            reply(fleet).await,
            "Signed in with OAuth token sandbox-access-2."
        );
        let (status, signed_out) =
            call(fleet, "DELETE", &format!("{connection}/credential"), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(signed_out, json!({ "revocation_confirmed": true }));
        send(fleet, 3, &credential).await;
        assert_eq!(reply(fleet).await, "Not signed in.");

        let (status, authorization) = call(fleet, "POST", &authorizations, Some(&authorize)).await;
        assert_eq!(status, StatusCode::CREATED);
        let url: Url = authorization["url"].as_str().unwrap().parse().unwrap();
        let parameters: BTreeMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(parameters["client_id"], "sandbox-client-1");
        let pasted = json!({ "url": browse(fleet, &url).await.as_str() });
        let id = authorization["id"].as_str().unwrap();
        let (status, completed) = call(
            fleet,
            "POST",
            &format!("{authorizations}/{id}/callback"),
            Some(&pasted),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(completed["status"], "complete");
        send(fleet, 4, &credential).await;
        assert_eq!(
            reply(fleet).await,
            "Signed in with OAuth token sandbox-access-3."
        );
    });
}

#[test]
fn shared_client_metadata_documents_identify_fleet_on_loopback() {
    let shared = "https://fleet.example.org/oauth/client.json";
    run_with(
        json!({ "oauth_client_metadata_url": shared }),
        async |fleet, _| {
            let authorize = json!({ "method": "resource" });
            let (status, authorization) = call(
                fleet,
                "POST",
                "/connections/sandbox:account/authorizations",
                Some(&authorize),
            )
            .await;
            assert_eq!(status, StatusCode::CREATED);
            let url: Url = authorization["url"].as_str().unwrap().parse().unwrap();
            let parameters: BTreeMap<_, _> = url.query_pairs().into_owned().collect();
            assert_eq!(parameters["client_id"], shared);
            let (status, page) = browse_page(fleet, &browse(fleet, &url).await).await;
            assert_eq!(status, StatusCode::OK);
            assert!(page.contains("Signed in."));
        },
    );
}

/// Follows the authorization URL as a browser without the admin token, returning its redirect.
async fn browse(fleet: &Fleet, url: &Url) -> Url {
    let request = Request::get(&url[url::Position::BeforePath..])
        .body(Full::new(Bytes::new()))
        .unwrap();
    let token = AdminToken::new(TOKEN.as_ref()).unwrap();
    let response = crate::admin_auth::handle(token, fleet.clone(), request)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FOUND);
    response.headers()[header::LOCATION]
        .to_str()
        .unwrap()
        .parse()
        .unwrap()
}

/// Opens a page on Fleet as a browser without the admin token.
async fn browse_page(fleet: &Fleet, url: &Url) -> (StatusCode, String) {
    assert_eq!(url.origin().ascii_serialization(), "http://127.0.0.1:1337");
    let request = Request::get(&url[url::Position::BeforePath..])
        .body(Full::new(Bytes::new()))
        .unwrap();
    let token = AdminToken::new(TOKEN.as_ref()).unwrap();
    let response = crate::admin_auth::handle(token, fleet.clone(), request)
        .await
        .unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8(body.to_vec()).unwrap())
}

#[test]
fn remote_plugins_are_rejected() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let config =
                json!({ "plugins": { "host": { "url": "https://example.com/host.wasm" } } });
            let error = open(serde_json::from_value(config).unwrap(), &directory())
                .await
                .err()
                .unwrap();
            assert_eq!(
                error.to_string(),
                "plugin host uses a remote URL, which the sandbox does not allow"
            );
        });
}

#[test]
fn providers_reaching_outside_fleet_are_rejected() {
    run(async |fleet| {
        for (capabilities, access) in [
            (json!({ "process": true }), "process"),
            (json!({ "process": [{ "program": "true" }] }), "process"),
            (json!({ "http": ["https://example.com"] }), "HTTP"),
            (
                json!({ "filesystem": [{ "host_path": ".", "guest_path": "/", "read_only": true }] }),
                "filesystem",
            ),
        ] {
            let provider = json!({ "plugin": "tools", "capabilities": capabilities });
            let (status, body) = put_provider(fleet, "local", None, &provider).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(
                body["error"]["message"],
                format!(
                    "Could not load provider: provider local uses {access}, which the sandbox does not allow"
                )
            );
        }
        assert!(provider(fleet, "local").await.is_none());
    });
}

#[test]
fn providers_of_one_plugin_have_their_own_capabilities() {
    run_with(json!({}), async |fleet, registry| {
        let (status, _) =
            put_provider(fleet, "unapproved", None, &json!({ "plugin": "roles" })).await;
        assert_eq!(status, StatusCode::CREATED);

        let output = list_roles(registry, "roles").await.unwrap();
        let error = list_roles(registry, "unapproved").await.unwrap_err();

        assert!(!output.is_error);
        assert_eq!(
            error.to_string(),
            "failed to list roles: this provider was not granted roles"
        );
    });
}

#[test]
fn plugins_load_without_outside_access_they_import() {
    let mut config = config(json!({}));
    for plugin in ["host", "sprites"] {
        let path = plugins().join(format!("fleet_plugin_{plugin}.wasm"));
        config
            .plugins
            .insert(plugin.into(), crate::PluginConfig::Local { path });
    }
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let _permit = fleet_permit().await;
            let (fleet, providers) = open(config, &directory()).await.unwrap();
            for plugin in ["host", "sprites"] {
                let (status, _) =
                    put_provider(&fleet, plugin, None, &json!({ "plugin": plugin })).await;
                assert_eq!(status, StatusCode::CREATED);
            }
            let context = WorkspaceContext {
                workspace: Configured {
                    name: "host:default".into(),
                    config: json!({ "cwd": "/" }).as_object().unwrap().clone(),
                },
                agent_id: 1.into(),
                id: 1.into(),
            };

            let error = providers.registry().open(&context).await.unwrap_err();

            assert_eq!(error.to_string(), "no filesystem mount covers /");
            providers.shutdown().await;
        });
}

#[test]
fn providers_are_listed_with_their_config() {
    run(async |fleet| {
        let (status, providers) = call(fleet, "GET", "/providers", None).await;

        assert_eq!(status, StatusCode::OK);
        let sandbox = providers
            .as_array()
            .unwrap()
            .iter()
            .find(|provider| provider["name"] == "sandbox")
            .unwrap();
        assert_eq!(
            sandbox,
            &json!({
                "name": "sandbox",
                "plugin": "sandbox",
                "status": "loaded",
                "config": { "oauth": "http://127.0.0.1:1337/sandbox/oauth" },
                "capabilities": {
                    "blobs": false,
                    "http": [],
                    "filesystem": [],
                    "process": false,
                    "workers": true,
                    "credentials": true,
                    "workspaces": [],
                    "roles": false,
                    "agents": false,
                    "tool_calls": false,
                },
                "version": sandbox["version"],
            })
        );
    });
}

#[test]
fn providers_are_created_replaced_and_deleted_while_running() {
    run_with(json!({}), async |fleet, registry| {
        let approved = json!({ "plugin": "roles", "capabilities": { "roles": true } });
        let (status, body) = call(fleet, "PUT", "/providers/extra", Some(&approved)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body["error"]["message"],
            "Use If-Match with the quoted provider version, or If-None-Match: * to create"
        );
        let (status, _) = put_provider(fleet, "extra", None, &approved).await;
        assert_eq!(status, StatusCode::CREATED);
        let created = provider(fleet, "extra").await.unwrap();
        assert_eq!(created["status"], "loaded");
        assert!(!list_roles(registry, "extra").await.unwrap().is_error);

        let (status, _) = put_provider(fleet, "extra", None, &approved).await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(provider(fleet, "extra").await.unwrap(), created);
        let unapproved = json!({ "plugin": "roles" });
        let (status, _) = put_provider(fleet, "extra", None, &unapproved).await;
        assert_eq!(status, StatusCode::PRECONDITION_FAILED);
        let (status, _) = put_provider(fleet, "extra", Some("0"), &unapproved).await;
        assert_eq!(status, StatusCode::PRECONDITION_FAILED);

        let version = created["version"].as_str();
        let (status, _) = put_provider(fleet, "extra", version, &unapproved).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let replaced = provider(fleet, "extra").await.unwrap();
        assert_ne!(replaced["version"], created["version"]);
        assert_eq!(replaced["capabilities"]["roles"], false);
        let error = list_roles(registry, "extra").await.unwrap_err();
        assert_eq!(
            error.to_string(),
            "failed to list roles: this provider was not granted roles"
        );

        let stale = format!("\"{}\"", created["version"].as_str().unwrap());
        let (status, _) = call_with(
            fleet,
            "DELETE",
            "/providers/extra",
            &[("if-match", &stale)],
            None,
        )
        .await;
        assert_eq!(status, StatusCode::PRECONDITION_FAILED);
        let current = format!("\"{}\"", replaced["version"].as_str().unwrap());
        let (status, _) = call_with(
            fleet,
            "DELETE",
            "/providers/extra",
            &[("if-match", &current)],
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(provider(fleet, "extra").await.is_none());
        let error = list_roles(registry, "extra").await.unwrap_err();
        assert_eq!(error.to_string(), "tool extra:list_roles was not found");
    });
}

#[test]
fn providers_that_cannot_load_change_nothing() {
    run_with(json!({}), async |fleet, registry| {
        let approved = json!({ "plugin": "roles", "capabilities": { "roles": true } });
        let (status, _) = put_provider(fleet, "extra", None, &approved).await;
        assert_eq!(status, StatusCode::CREATED);
        let created = provider(fleet, "extra").await.unwrap();

        for (name, provider, message) in [
            (
                "extra",
                json!({ "plugin": "missing" }),
                "Could not load provider: unknown plugin missing",
            ),
            (
                "extra",
                json!({ "plugin": "sandbox", "config": { "oath": "" } }),
                "Could not load provider: invalid config: unknown field `oath`, expected `oauth` at line 1 column 7",
            ),
            (
                "extra",
                json!({ "plugin": "roles", "config": { "writes": [] } }),
                "Could not load provider: invalid provider config: unknown field `writes`, expected `write` at line 1 column 9",
            ),
            (
                "extra",
                json!({ "plugin": "roles", "capabilities": { "roles": "write" } }),
                "data did not match any variant of untagged enum RoleCapability at line 1 column 33",
            ),
            (
                "extra.json",
                approved.clone(),
                "Provider names may contain only ASCII letters, digits, - and _",
            ),
        ] {
            let version = created["version"].as_str();
            let (status, body) = put_provider(fleet, name, version, &provider).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(body["error"]["message"], message);
        }

        assert_eq!(provider(fleet, "extra").await.unwrap(), created);
        assert!(!list_roles(registry, "extra").await.unwrap().is_error);
    });
}

#[test]
fn replaced_and_deleted_providers_stop_their_workers() {
    run_with(json!({}), async |fleet, registry| {
        let replaced = WasmRegistry::new();
        replaced
            .insert("sandbox", registry.get("sandbox").unwrap())
            .unwrap();
        let context = workspace("sandbox:default", 1);
        let file = WorkspaceWrite {
            path: "notes.txt".into(),
            content: b"hello".to_vec(),
            expected: None,
            create_parents: false,
        };
        registry.write(&context, &file).await.unwrap();
        let version = provider(fleet, "sandbox").await.unwrap()["version"].clone();

        let sandbox = json!({ "plugin": "sandbox", "capabilities": { "workers": true } });
        let (status, _) = put_provider(fleet, "sandbox", version.as_str(), &sandbox).await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        assert_eq!(workspace_file(registry, "1", "notes.txt").await, None);
        let error = replaced
            .read(&context, "notes.txt", 1024)
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "worker provider is shutting down");

        registry.write(&context, &file).await.unwrap();
        let replaced = WasmRegistry::new();
        replaced
            .insert("sandbox", registry.get("sandbox").unwrap())
            .unwrap();
        let version = provider(fleet, "sandbox").await.unwrap()["version"].clone();
        let version = format!("\"{}\"", version.as_str().unwrap());
        let (status, _) = call_with(
            fleet,
            "DELETE",
            "/providers/sandbox",
            &[("if-match", &version)],
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let error = replaced
            .read(&context, "notes.txt", 1024)
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "worker provider is shutting down");
    });
}

#[test]
fn workspace_providers_are_found_when_used() {
    run(async |fleet| {
        let tools = json!({ "plugin": "tools", "capabilities": { "workspaces": ["later"] } });
        let (status, _) = put_provider(fleet, "late", None, &tools).await;
        assert_eq!(status, StatusCode::CREATED);
        let role = json!({
            "model": { "name": "sandbox:scripted" },
            "tools": { "write": { "name": "late:write" } },
            "workspace": { "name": "later:default" },
        });
        let (status, _) = call_with(
            fleet,
            "PUT",
            "/roles/late",
            &[("if-none-match", "*")],
            Some(&role),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let script = json!({
            "steps": [
                { "tool_calls": [{ "tool": "write", "input": { "path": "notes.txt", "content": "hello" } }] },
                { "text": "Done." },
            ],
        });

        start(fleet, "late", &script).await;
        let sandbox = json!({ "plugin": "sandbox", "capabilities": { "workers": true } });
        let (status, _) = put_provider(fleet, "later", None, &sandbox).await;
        assert_eq!(status, StatusCode::CREATED);
        send(fleet, 2, &script).await;

        let results: Vec<_> = events(fleet, "1")
            .await
            .into_iter()
            .filter(|event| event["type"] == "tool_result")
            .map(|event| {
                let output = &event["output"];
                json!({ "text": output["content"][0]["text"], "is_error": output["is_error"] })
            })
            .collect();
        assert_eq!(
            Value::from(results),
            json!([
                {
                    "text": "No workspace is available for this agent, so tools that require a workspace cannot run.\n\nDetails: could not open workspace: workspace later:default was not found",
                    "is_error": true,
                },
                { "text": "Wrote 5 bytes to notes.txt.", "is_error": false },
            ]),
        );
    });
}

#[test]
fn replaced_providers_keep_credentials_of_their_remaining_connections() {
    run(async |fleet| {
        let sandbox = json!({ "plugin": "sandbox", "capabilities": { "credentials": true } });
        let (status, _) = put_provider(fleet, "second", None, &sandbox).await;
        assert_eq!(status, StatusCode::CREATED);
        sign_in(fleet, "second:account").await;

        replace_provider(fleet, "second", &json!({ "plugin": "sandbox" })).await;
        assert_eq!(connected(fleet, "second:account").await, Some(true));
        replace_provider(fleet, "second", &json!({ "plugin": "roles" })).await;
        assert_eq!(connected(fleet, "second:account").await, None);
        replace_provider(fleet, "second", &sandbox).await;
        assert_eq!(connected(fleet, "second:account").await, Some(false));

        sign_in(fleet, "second:account").await;
        let version = provider(fleet, "second").await.unwrap()["version"].clone();
        let version = format!("\"{}\"", version.as_str().unwrap());
        let (status, _) = call_with(
            fleet,
            "DELETE",
            "/providers/second",
            &[("if-match", &version)],
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(connected(fleet, "second:account").await, None);
        let (status, _) = put_provider(fleet, "second", None, &sandbox).await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(connected(fleet, "second:account").await, Some(false));
    });
}

#[test]
fn stored_providers_that_cannot_load_are_reported() {
    let directory = std::env::temp_dir().join(format!(
        "fleet-sandbox-{}",
        crate::oauth::random_value().unwrap()
    ));
    let providers = directory.join("providers");
    fs::create_dir_all(&providers).unwrap();
    fs::write(directory.join("invalid.wasm"), b"not a component").unwrap();
    fs::write(directory.join("imports.wasm"), unsatisfiable_component()).unwrap();
    for (name, provider) in [
        (
            "roles",
            r#"{ "plugin": "roles", "capabilities": { "roles": true } }"#,
        ),
        ("missing", r#"{ "plugin": "missing" }"#),
        ("unreadable", r#"{ "plugin": "unreadable" }"#),
        ("invalid", r#"{ "plugin": "invalid" }"#),
        ("imports", r#"{ "plugin": "imports" }"#),
        (
            "outside",
            r#"{ "plugin": "roles", "capabilities": { "http": ["https://example.com"] } }"#,
        ),
        (
            "connections",
            r#"{ "plugin": "sandbox", "config": { "oath": "" } }"#,
        ),
        ("unparsable", r#"{ "plugin": "#),
    ] {
        fs::write(providers.join(format!("{name}.json")), provider).unwrap();
    }
    let path =
        |plugin: &str| json!({ "path": plugins().join(format!("fleet_plugin_{plugin}.wasm")) });
    let config = json!({
        "plugins": {
            "roles": path("roles"),
            "sandbox": path("sandbox"),
            "unreadable": { "path": "unreadable.wasm" },
            "invalid": { "path": "invalid.wasm" },
            "imports": { "path": "imports.wasm" },
        },
    });
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let _permit = fleet_permit().await;
            let (fleet, providers) = open(serde_json::from_value(config).unwrap(), &directory)
                .await
                .unwrap();

            let unreadable = format!(
                "plugin unreadable could not be loaded: could not read {}: No such file or directory",
                directory.join("unreadable.wasm").display()
            );
            for (name, error) in [
                ("connections", "invalid config: unknown field `oath`"),
                (
                    "imports",
                    "component imports function `missing`, but a matching implementation was not found",
                ),
                (
                    "invalid",
                    "plugin invalid could not be loaded: WebAssembly operation failed",
                ),
                ("missing", "unknown plugin missing"),
                (
                    "outside",
                    "provider outside uses HTTP, which the sandbox does not allow",
                ),
                ("unreadable", &unreadable),
            ] {
                let provider = provider(&fleet, name).await.unwrap();
                assert_eq!(provider["status"], "failed", "{name}");
                assert!(provider["error"].as_str().unwrap().contains(error), "{name}");
            }
            let loaded = provider(&fleet, "roles").await.unwrap();
            assert_eq!(loaded["status"], "loaded");
            assert_eq!(loaded.get("error"), None);
            assert_eq!(loaded["config"], json!({}));
            let missing = provider(&fleet, "missing").await.unwrap();
            assert_eq!(missing.get("config"), None);

            assert_eq!(provider(&fleet, "unparsable").await, None);
            let output = list_roles(providers.registry(), "roles").await.unwrap();
            assert!(!output.is_error);
            providers.shutdown().await;
        });
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn plugins_are_listed_with_their_schemas() {
    let directory = std::env::temp_dir().join(format!(
        "fleet-plugins-{}",
        crate::oauth::random_value().unwrap()
    ));
    fs::create_dir_all(&directory).unwrap();
    fs::write(directory.join("empty.wasm"), b"\0asm\x0d\0\x01\0").unwrap();
    let mut config = fixture_config();
    for (name, path) in [("empty", "empty.wasm"), ("missing", "missing.wasm")] {
        let path = directory.join(path);
        config
            .plugins
            .insert(name.into(), crate::PluginConfig::Local { path });
    }

    run_config(config, async |fleet, _| {
        let (status, plugins) = call(fleet, "GET", "/plugins", None).await;

        assert_eq!(status, StatusCode::OK);
        let plugins = plugins.as_array().unwrap();
        let names: Vec<_> = plugins.iter().map(|plugin| &plugin["name"]).collect();
        assert_eq!(
            names,
            [
                "agents", "empty", "fixture", "missing", "roles", "sandbox", "tasks", "tools"
            ]
        );
        assert_eq!(plugins[1], json!({ "name": "empty", "status": "loaded" }));
        assert_eq!(
            plugins[2],
            json!({
                "name": "fixture",
                "status": "loaded",
                "schema": {
                    "type": "object",
                    "properties": {
                        "token": { "type": "string", "writeOnly": true },
                    },
                },
            })
        );
        assert_eq!(plugins[3]["status"], "failed");
        assert!(
            plugins[3]["error"]
                .as_str()
                .unwrap()
                .starts_with("could not read ")
        );
        assert_eq!(plugins[3].get("schema"), None);
        for plugin in [0, 4, 5, 6, 7] {
            assert_eq!(plugins[plugin]["schema"]["type"], "object");
        }
    });
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn previews_return_requirements_without_changing_anything() {
    run_config(fixture_config(), async |fleet, _| {
        let (status, _) = put_provider(
            fleet,
            "secret",
            None,
            &json!({ "plugin": "fixture", "config": { "token": "secret" } }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let providers = call(fleet, "GET", "/providers", None).await;

        for (request, credentials) in [
            (json!({ "plugin": "fixture" }), false),
            (json!({ "plugin": "fixture", "name": "secret" }), true),
            (
                json!({ "plugin": "fixture", "config": { "token": null }, "name": "secret" }),
                false,
            ),
        ] {
            let (status, body) = call(fleet, "POST", "/provider-previews", Some(&request)).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(body["requirements"]["workers"], true);
            assert_eq!(
                body["requirements"]["credentials"], credentials,
                "{request}"
            );
        }
        let request = json!({ "plugin": "roles", "config": { "write": [] } });
        let (status, body) = call(fleet, "POST", "/provider-previews", Some(&request)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            json!({
                "requirements": {
                    "blobs": false,
                    "http": [],
                    "filesystem": [],
                    "process": false,
                    "workers": false,
                    "credentials": false,
                    "workspaces": false,
                    "roles": "read",
                    "agents": false,
                    "tool_calls": false,
                },
            })
        );

        for (request, message) in [
            (
                json!({ "plugin": "roles", "config": { "writes": [] } }),
                "invalid provider config: unknown field `writes`, expected `write` at line 1 column 9",
            ),
            (
                json!({ "plugin": "fixture", "config": { "requirements": "invalid" } }),
                "fixture rejects this config",
            ),
            (
                json!({ "plugin": "fixture", "config": { "requirements": "workers" } }),
                "this provider was not granted workers",
            ),
            (
                json!({ "plugin": "fixture", "config": { "requirements": "origin" } }),
                "plugin fixture returned invalid requirements: invalid HTTP origin \"example.com\"",
            ),
            (json!({ "plugin": "missing" }), "unknown plugin missing"),
            (
                json!({ "plugin": "fixture", "name": "missing" }),
                "unknown provider missing",
            ),
        ] {
            let (status, body) = call(fleet, "POST", "/provider-previews", Some(&request)).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(
                body["error"]["message"],
                format!("Could not preview provider: {message}")
            );
        }
        assert_eq!(call(fleet, "GET", "/providers", None).await, providers);
    });
}

#[test]
fn previews_of_plugins_without_setup_have_no_requirements() {
    let directory = std::env::temp_dir().join(format!(
        "fleet-plugins-{}",
        crate::oauth::random_value().unwrap()
    ));
    fs::create_dir_all(&directory).unwrap();
    fs::write(directory.join("empty.wasm"), b"\0asm\x0d\0\x01\0").unwrap();
    let mut config = config(json!({}));
    let path = directory.join("empty.wasm");
    config
        .plugins
        .insert("empty".into(), crate::PluginConfig::Local { path });

    run_config(config, async |fleet, _| {
        let request = json!({ "plugin": "empty", "config": { "any": true } });
        let (status, body) = call(fleet, "POST", "/provider-previews", Some(&request)).await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({}));
    });
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn replacing_providers_keeps_omitted_secrets() {
    run_config(fixture_config(), async |fleet, _| {
        let stored = || {
            let providers = fleet.providers().unwrap().list();
            Value::Object(
                providers["secret"]
                    .stored
                    .provider
                    .as_ref()
                    .unwrap()
                    .config
                    .clone(),
            )
        };
        let config = json!({ "token": "first", "label": "a" });
        let created = json!({ "plugin": "fixture", "config": config });
        let (status, _) = put_provider(fleet, "secret", None, &created).await;
        assert_eq!(status, StatusCode::CREATED);
        let listed = provider(fleet, "secret").await.unwrap();
        assert_eq!(listed["config"], json!({ "label": "a" }));

        replace_provider(
            fleet,
            "secret",
            &json!({ "plugin": "fixture", "config": listed["config"] }),
        )
        .await;
        assert_eq!(provider(fleet, "secret").await.unwrap(), listed);
        assert_eq!(stored(), config);

        let version = listed["version"].as_str();
        let renamed = json!({ "plugin": "fixture", "config": { "label": "b" } });
        let (status, _) = put_provider(fleet, "secret", version, &renamed).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(stored(), json!({ "token": "first", "label": "b" }));

        let replaced = json!({ "plugin": "fixture", "config": { "token": "second" } });
        replace_provider(fleet, "secret", &replaced).await;
        assert_eq!(stored(), json!({ "token": "second" }));

        let removed = json!({ "plugin": "fixture", "config": { "token": null } });
        replace_provider(fleet, "secret", &removed).await;
        assert_eq!(stored(), json!({}));

        let roles = json!({ "plugin": "roles", "config": { "write": ["a"] } });
        replace_provider(fleet, "secret", &roles).await;
        replace_provider(fleet, "secret", &json!({ "plugin": "roles" })).await;
        assert_eq!(stored(), json!({}));

        let unset = json!({ "plugin": "fixture", "config": { "token": null } });
        let (status, _) = put_provider(fleet, "unset", None, &unset).await;
        assert_eq!(status, StatusCode::CREATED);
        let listed = provider(fleet, "unset").await.unwrap();
        replace_provider(
            fleet,
            "unset",
            &json!({ "plugin": "fixture", "config": {} }),
        )
        .await;
        assert_eq!(provider(fleet, "unset").await.unwrap(), listed);
    });
}

#[test]
fn secrets_stay_with_their_plugin() {
    let mut config = fixture_config();
    let path = plugins().join("fleet_wasm_test_worker.wasm");
    config
        .plugins
        .insert("copy".into(), crate::PluginConfig::Local { path });

    run_config(config, async |fleet, _| {
        let created = json!({ "plugin": "fixture", "config": { "token": "secret" } });
        let (status, _) = put_provider(fleet, "secret", None, &created).await;
        assert_eq!(status, StatusCode::CREATED);

        for (plugin, credentials) in [("fixture", true), ("copy", false)] {
            let request = json!({ "plugin": plugin, "name": "secret" });
            let (status, body) = call(fleet, "POST", "/provider-previews", Some(&request)).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(body["requirements"]["credentials"], credentials, "{plugin}");
        }
        replace_provider(fleet, "secret", &json!({ "plugin": "copy" })).await;
        let providers = fleet.providers().unwrap().list();
        assert!(
            providers["secret"]
                .stored
                .provider
                .as_ref()
                .unwrap()
                .config
                .is_empty()
        );
    });
}

#[test]
fn rejected_requirements_change_nothing() {
    run_config(fixture_config(), async |fleet, registry| {
        let (status, _) =
            put_provider(fleet, "fixture", None, &json!({ "plugin": "fixture" })).await;
        assert_eq!(status, StatusCode::CREATED);
        let created = provider(fleet, "fixture").await.unwrap();

        let rejected = json!({ "plugin": "fixture", "config": { "requirements": "invalid" } });
        let (status, body) =
            put_provider(fleet, "fixture", created["version"].as_str(), &rejected).await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body["error"]["message"],
            "Could not load provider: fixture rejects this config"
        );
        assert_eq!(provider(fleet, "fixture").await.unwrap(), created);
        let stored = fleet.providers().unwrap().list();
        assert!(
            stored["fixture"]
                .stored
                .provider
                .as_ref()
                .unwrap()
                .config
                .is_empty()
        );
        assert!(registry.get("fixture").is_some());
    });
}

#[test]
fn stored_providers_are_checked_when_written_again() {
    let directory = std::env::temp_dir().join(format!(
        "fleet-sandbox-{}",
        crate::oauth::random_value().unwrap()
    ));
    fs::create_dir_all(directory.join("providers")).unwrap();
    let stored = json!({ "plugin": "fixture", "config": { "requirements": "invalid" } });
    fs::write(
        directory.join("providers/rejected.json"),
        stored.to_string(),
    )
    .unwrap();

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let _permit = fleet_permit().await;
            let (fleet, providers) = open(fixture_config(), &directory).await.unwrap();
            let rejected = provider(&fleet, "rejected").await.unwrap();
            assert_eq!(rejected["status"], "loaded");

            let version = rejected["version"].as_str();
            let (status, body) = put_provider(&fleet, "rejected", version, &stored).await;

            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(
                body["error"]["message"],
                "Could not load provider: fixture rejects this config"
            );
            assert_eq!(provider(&fleet, "rejected").await.unwrap(), rejected);
            providers.shutdown().await;
        });
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn plugins_describe_requirements_within_ten_seconds() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap()
        .block_on(async {
            let _permit = fleet_permit().await;
            let (fleet, providers) = open(fixture_config(), &directory()).await.unwrap();
            let slow = json!({ "plugin": "fixture", "config": { "requirements": "slow" } });

            let (status, body) = call(&fleet, "POST", "/provider-previews", Some(&slow)).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(
                body["error"]["message"],
                "Could not preview provider: plugin fixture did not describe its requirements within 10 seconds"
            );
            let (status, body) = put_provider(&fleet, "slow", None, &slow).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(
                body["error"]["message"],
                "Could not load provider: plugin fixture did not describe its requirements within 10 seconds"
            );
            assert!(provider(&fleet, "slow").await.is_none());
            providers.shutdown().await;
        });
}

#[test]
fn providers_are_created_from_previews() {
    run(async |fleet| {
        let (_, plugins) = call(fleet, "GET", "/plugins", None).await;
        let roles = plugins
            .as_array()
            .unwrap()
            .iter()
            .find(|plugin| plugin["name"] == "roles")
            .unwrap();
        assert!(roles["schema"]["properties"]["write"].is_object());
        let config = json!({ "write": ["drafts-*"] });
        let preview = json!({ "plugin": "roles", "config": config });
        let (_, preview) = call(fleet, "POST", "/provider-previews", Some(&preview)).await;
        let mut capabilities = preview["requirements"].clone();
        capabilities["workspaces"] = json!([]);

        let provider = json!({ "plugin": "roles", "config": config, "capabilities": capabilities });
        let (status, _) = put_provider(fleet, "drafts", None, &provider).await;

        assert_eq!(status, StatusCode::CREATED);
        let created = self::provider(fleet, "drafts").await.unwrap();
        assert_eq!(created["status"], "loaded");
        assert_eq!(created["config"], config);
        assert_eq!(created["capabilities"]["roles"], true);
    });
}

/// Returns a component that imports a `missing` function Fleet does not provide.
fn unsatisfiable_component() -> Vec<u8> {
    b"\0asm\x0d\0\x01\0\x07\x05\x01\x40\0\x01\0\x0a\x0c\x01\0\x07missing\x01\0".to_vec()
}

/// Puts a provider, creating it unless a version is given.
async fn put_provider(
    fleet: &Fleet,
    name: &str,
    version: Option<&str>,
    provider: &Value,
) -> (StatusCode, Value) {
    let path = format!("/providers/{name}");
    match version {
        Some(version) => {
            let version = format!("\"{version}\"");
            call_with(
                fleet,
                "PUT",
                &path,
                &[("if-match", &version)],
                Some(provider),
            )
            .await
        }
        None => {
            call_with(
                fleet,
                "PUT",
                &path,
                &[("if-none-match", "*")],
                Some(provider),
            )
            .await
        }
    }
}

/// Replaces a provider at its current version.
async fn replace_provider(fleet: &Fleet, name: &str, provider: &Value) {
    let version = self::provider(fleet, name).await.unwrap()["version"].clone();
    let (status, _) = put_provider(fleet, name, version.as_str(), provider).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
}

/// Returns a provider listed by `GET /providers`.
async fn provider(fleet: &Fleet, name: &str) -> Option<Value> {
    let (status, providers) = call(fleet, "GET", "/providers", None).await;
    assert_eq!(status, StatusCode::OK);
    providers
        .as_array()
        .unwrap()
        .iter()
        .find(|provider| provider["name"] == name)
        .cloned()
}

/// Signs in to a connection with an API key.
async fn sign_in(fleet: &Fleet, connection: &str) {
    let key = json!({ "method": "key", "key": "secret" });
    let path = format!("/connections/{connection}/credential");
    let (status, _) = call(fleet, "PUT", &path, Some(&key)).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
}

/// Returns whether a registered connection is signed in.
async fn connected(fleet: &Fleet, connection: &str) -> Option<bool> {
    let (status, connections) = call(fleet, "GET", "/connections", None).await;
    assert_eq!(status, StatusCode::OK);
    connections
        .as_array()
        .unwrap()
        .iter()
        .find(|candidate| candidate["id"] == connection)
        .map(|connection| connection["connected"].as_bool().unwrap())
}

async fn list_roles(registry: &WasmRegistry, provider: &str) -> Result<ToolOutput, WasmError> {
    let context = ToolContext {
        tool: Configured {
            name: format!("{provider}:list_roles").into(),
            config: JsonObject::new(),
        },
        agent_id: 1.into(),
        call_id: "call".into(),
        role_extensions: JsonObject::new(),
    };
    registry.execute(&context, false, &JsonObject::new()).await
}

fn workspace(name: &str, agent: u128) -> WorkspaceContext {
    WorkspaceContext {
        workspace: Configured {
            name: name.into(),
            config: JsonObject::new(),
        },
        agent_id: agent.into(),
        id: agent.into(),
    }
}

/// Puts a `broken` role whose `missing` tool does not exist, or the same role without it.
async fn put_broken_role(fleet: &Fleet, fixed: bool) {
    let mut role = json!({
        "model": { "name": "sandbox:scripted" },
        "tools": { "missing": { "name": "tools:missing" } },
    });
    let (status, current) = call(fleet, "GET", "/roles/broken", None).await;
    let status = if status == StatusCode::OK {
        assert!(fixed);
        role["tools"] = json!({});
        let version = format!("\"{}\"", current["version"].as_str().unwrap());
        call_with(
            fleet,
            "PUT",
            "/roles/broken",
            &[("if-match", &version)],
            Some(&role),
        )
        .await
        .0
    } else {
        call_with(
            fleet,
            "PUT",
            "/roles/broken",
            &[("if-none-match", "*")],
            Some(&role),
        )
        .await
        .0
    };
    assert!(status.is_success());
}

/// Creates agent 1, which delegates to an assistant that delegates to a `broken` agent, and
/// waits until the `broken` agent is stalled. Returns the IDs of the root's descendants.
async fn start_stalled_chain(fleet: &Fleet) -> [String; 2] {
    put_broken_role(fleet, false).await;
    let delegate = |role: &str, prompt: &Value| {
        json!({
            "tool_calls": [{
                "tool": "delegate",
                "input": { "role": role, "prompt": prompt.to_string() },
            }],
        })
    };
    let child = json!({ "steps": [delegate("broken", &json!({})), { "text": "Child done." }] });
    let root = json!({ "steps": [delegate("assistant", &child), { "text": "Root done." }] });
    let agent = json!({ "id": "1", "role": "assistant", "message": message(1, &root) });
    let (status, _) = call(fleet, "POST", "/agents", Some(&agent)).await;
    assert_eq!(status, StatusCode::CREATED);

    tokio::time::timeout(Duration::from_secs(10), async {
        while call(fleet, "GET", "/agents/1/activity", None).await.1["stalled_descendants"] != 1 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    let (_, children) = call(fleet, "GET", "/agents?parent=1", None).await;
    let child = children["agents"][0]["id"].as_str().unwrap().to_owned();
    let (_, children) = call(fleet, "GET", &format!("/agents?parent={child}"), None).await;
    let grandchild = children["agents"][0]["id"].as_str().unwrap().to_owned();
    [child, grandchild]
}

/// Returns each agent's own stall and its count of stalled descendants.
async fn stalls(fleet: &Fleet, agents: &[&str]) -> Vec<(Value, Value)> {
    let mut stalls = Vec::new();
    for agent in agents {
        let (_, activity) = call(fleet, "GET", &format!("/agents/{agent}/activity"), None).await;
        stalls.push((
            activity["stalled"].clone(),
            activity["stalled_descendants"].clone(),
        ));
    }
    stalls
}

fn event_types(events: &[Value]) -> Vec<&str> {
    events
        .iter()
        .map(|event| event["type"].as_str().unwrap())
        .collect()
}

/// Asserts that a stalled chain shows its stall only through activity and counts.
async fn assert_stalled_chain(fleet: &Fleet, [child, grandchild]: &[String; 2]) {
    let stalled = json!({
        "kind": "tool_not_found",
        "role": "broken",
        "alias": "missing",
        "tool": "tools:missing",
    });
    assert_eq!(
        stalls(fleet, &["1", child, grandchild]).await,
        [
            (Value::Null, json!(1)),
            (Value::Null, json!(1)),
            (stalled, json!(0)),
        ]
    );
    for agent in ["1", child] {
        let events = events(fleet, agent).await;
        assert_eq!(event_types(&events), ["input", "model_response"]);
    }
    assert_eq!(event_types(&events(fleet, grandchild).await), ["input"]);
    let (_, agents) = call(fleet, "GET", "/agents", None).await;
    assert_eq!(agents["agents"][0]["inbox"], "busy");
    assert_eq!(agents["agents"][0]["stalled_descendants"], 1);
}

/// Fixes the `broken` role, resumes the root, and waits for the root's turn to end.
async fn resume_stalled_chain(fleet: &Fleet, [child, grandchild]: &[String; 2]) {
    put_broken_role(fleet, true).await;
    let (status, _) = call(fleet, "POST", "/agents/1/resumes", Some(&json!({}))).await;
    assert_eq!(status, StatusCode::ACCEPTED);

    let end = fleet.wait_for_turn_end(1.into(), 1.into()).await.unwrap();
    assert_eq!(end.payload, TurnEnd::Completed);
    assert_eq!(reply(fleet).await, "Root done.");
    assert_eq!(
        stalls(fleet, &["1", child, grandchild]).await,
        vec![(Value::Null, json!(0)); 3]
    );
}

#[test]
fn resuming_a_root_resumes_its_stalled_subagents() {
    run(async |fleet| {
        let chain = start_stalled_chain(fleet).await;

        assert_stalled_chain(fleet, &chain).await;
        resume_stalled_chain(fleet, &chain).await;
    });
}

#[test]
fn stalled_subagents_stay_stalled_across_restarts() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let store = Store::memory().unwrap();
            let mut chain = None;

            for restarted in [false, true] {
                let _permit = fleet_permit().await;
                let (fleet, providers) = open_store(config(json!({})), &directory(), store.clone())
                    .await
                    .unwrap();
                let registry = providers.registry();
                tokio::time::timeout(
                    Duration::from_secs(60),
                    future::join(fleet.run(registry, registry, registry), async {
                        if restarted {
                            let chain = chain.as_ref().unwrap();
                            assert_stalled_chain(&fleet, chain).await;
                            resume_stalled_chain(&fleet, chain).await;
                        } else {
                            chain = Some(start_stalled_chain(&fleet).await);
                        }
                        fleet.shutdown();
                    }),
                )
                .await
                .unwrap();
                providers.shutdown().await;
            }
        });
}

#[test]
fn deleting_a_running_root_stops_its_subagents() {
    run(async |fleet| {
        let [child, grandchild] = start_stalled_chain(fleet).await;

        let (status, _) = call(fleet, "DELETE", "/agents/1", None).await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        for agent in ["1", &child, &grandchild] {
            let (status, _) = call(fleet, "GET", &format!("/agents/{agent}"), None).await;
            assert_eq!(status, StatusCode::NOT_FOUND);
        }
        let script = json!({ "steps": [{ "text": "Done." }] });
        let agent = json!({ "id": "2", "role": "assistant", "message": message(1, &script) });
        let (status, _) = call(fleet, "POST", "/agents", Some(&agent)).await;
        assert_eq!(status, StatusCode::CREATED);
        let end = fleet.wait_for_turn_end(2.into(), 1.into()).await.unwrap();
        assert_eq!(end.payload, TurnEnd::Completed);
        let (_, page) = call(fleet, "GET", "/agents", None).await;
        assert_eq!(page["agents"].as_array().unwrap().len(), 1);
    });
}

#[test]
fn interrupting_a_root_stops_its_stalled_subagents() {
    run(async |fleet| {
        let [child, grandchild] = start_stalled_chain(fleet).await;
        let interrupt = json!({ "include_async_tool_calls": false });

        let (status, _) = call(fleet, "POST", "/agents/1/interrupts", Some(&interrupt)).await;
        assert_eq!(status, StatusCode::ACCEPTED);

        let end = fleet.wait_for_turn_end(1.into(), 1.into()).await.unwrap();
        assert_eq!(end.payload, TurnEnd::Interrupted);
        tokio::time::timeout(Duration::from_secs(10), async {
            while stalls(fleet, &["1", &child, &grandchild]).await
                != vec![(Value::Null, json!(0)); 3]
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        for agent in [&child, &grandchild] {
            let events = events(fleet, agent).await;
            assert_eq!(events.last().unwrap()["type"], "turn_end");
        }
    });
}
