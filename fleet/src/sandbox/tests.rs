use super::*;
use crate::{AdminToken, PinnedPlugin};
use core::{
    convert::Infallible,
    pin::pin,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};
use fleet_core::{
    Configured, ConfiguredTool, ContentBlock, JsonObject, ToolContext, ToolEvent, ToolOutput,
    ToolkitName, Tools, TurnEnd,
};
use fleet_kit::{
    Blobs as _, TurnEndEvent, WorkspaceContext, WorkspaceWrite, Workspaces, WorkspacesErrorKind,
};
use fleet_store::SkillPrecondition;
use fleet_wasm::{WasmError, WasmRegistry};
use futures_util::{StreamExt as _, future};
use http_body_util::{BodyExt as _, Full};
use hyper::{
    Request, Response, StatusCode,
    body::{Bytes, Incoming},
    header,
};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use std::{
    collections::BTreeMap,
    path::PathBuf,
    process::Command,
    sync::{Arc, Mutex, OnceLock},
};
use tokio::sync::{Semaphore, SemaphorePermit, mpsc, oneshot};

mod agent_tasks;
mod databases;
mod inspection;
mod provider_workspaces;
mod turn_end;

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
    build_packages(&[
        "fleet-plugin-agents",
        "fleet-plugin-host",
        "fleet-plugin-inspect",
        "fleet-plugin-registry",
        "fleet-plugin-roles",
        "fleet-plugin-sandbox",
        "fleet-plugin-skills",
        "fleet-plugin-sprites",
        "fleet-plugin-sql",
        "fleet-plugin-tasks",
        "fleet-plugin-tools",
        "fleet-wasm-test-worker",
    ])
}

fn build_packages(packages: &[&str]) -> PathBuf {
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
        .args(packages.iter().flat_map(|package| ["-p", package]))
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

/// Builds Code Mode separately so unrelated tests need not build the interpreter.
fn codemode_plugin() -> &'static Path {
    static PLUGIN: OnceLock<PathBuf> = OnceLock::new();
    PLUGIN.get_or_init(|| {
        let directory = if std::env::var_os("FLEET_TEST_WASM").is_some() {
            plugins().to_owned()
        } else {
            build_packages(&["fleet-plugin-codemode"])
        };
        directory.join("fleet_plugin_codemode.wasm")
    })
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
    config.plugins.insert(
        "fixture".parse().unwrap(),
        crate::PluginConfig::Local { path },
    );
    config
}

/// Returns the fixture config with the code mode plugin as `codemode`.
fn codemode_config() -> Config {
    let mut config = fixture_config();
    let path = codemode_plugin().to_owned();
    config.plugins.insert(
        "codemode".parse().unwrap(),
        crate::PluginConfig::Local { path },
    );
    config
}

fn run_with(settings: Value, test: impl AsyncFnOnce(&Fleet, &WasmRegistry)) {
    run_config(config(settings), test);
}

fn run_config(config: Config, test: impl AsyncFnOnce(&Fleet, &WasmRegistry)) {
    run_with_timeout(config, Duration::from_secs(60), test);
}

fn run_with_timeout(
    config: Config,
    timeout: Duration,
    test: impl AsyncFnOnce(&Fleet, &WasmRegistry),
) {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let _permit = fleet_permit().await;
            let (fleet, providers) = open(config, &directory()).await.unwrap();
            let registry = providers.registry();
            tokio::time::timeout(
                timeout,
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
fn scripted_agents_call_toolkit_tools_by_their_presented_names() {
    run(async |fleet| {
        let role = json!({
            "model": { "name": "sandbox:scripted" },
            "tools": { "write": { "name": "tools:write" } },
            "toolkits": {
                "files": { "name": "tools:default", "config": { "read_limit": 4 } },
            },
            "workspace": { "name": "sandbox:default" },
        });
        let (status, _) = put(fleet, "/roles/files", None, &role).await;
        assert_eq!(status, StatusCode::CREATED);
        let call =
            |tool: &str, input: Value| json!({ "tool_calls": [{ "tool": tool, "input": input }] });
        let script = json!({
            "steps": [
                call("write", json!({ "path": "notes.txt", "content": "hello" })),
                call("files__read", json!({ "path": "notes.txt" })),
                call("files__write", json!({ "path": "short.txt", "content": "hi" })),
                call("files__read", json!({ "path": "short.txt" })),
                call("files__list", json!({})),
                { "text": "Done." },
            ],
        });

        start(fleet, "files", &script).await;

        let events = events(fleet, "1").await;
        let calls: Value = events
            .iter()
            .filter(|event| event["type"] == "model_response")
            .map(|event| &event["output"][0])
            .filter(|call| call["type"] == "tool_call")
            .map(|call| json!([call["toolkit"], call["tool"]]))
            .collect();
        let results: Vec<_> = events
            .iter()
            .filter(|event| event["type"] == "tool_result")
            .map(|event| &event["output"]["content"][0]["text"])
            .collect();
        assert_eq!(
            calls,
            json!([
                [null, "write"],
                ["files", "read"],
                ["files", "write"],
                ["files", "read"],
                [null, "files__list"],
            ])
        );
        assert_eq!(
            results,
            [
                "Wrote 5 bytes to notes.txt.",
                "The file exceeds the read limit. Use Bash to read sections of larger files.",
                "Wrote 2 bytes to short.txt.",
                "hi",
                "Unknown tool: files__list",
            ]
        );
        assert_eq!(reply(fleet).await, "Done.");
    });
}

#[test]
fn agents_stall_on_undeclared_toolkits() {
    run(async |fleet| {
        let role = json!({
            "model": { "name": "sandbox:scripted" },
            "toolkits": { "files": { "name": "tools:files" } },
        });
        let (status, _) = put(fleet, "/roles/undeclared", None, &role).await;
        assert_eq!(status, StatusCode::CREATED);
        let agent = json!({ "id": "1", "role": "undeclared", "message": message(1, &json!({})) });
        let (status, _) = call(fleet, "POST", "/agents", Some(&agent)).await;
        assert_eq!(status, StatusCode::CREATED);

        let stalled = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let (_, activity) = call(fleet, "GET", "/agents/1/activity", None).await;
                if !activity["stalled"].is_null() {
                    return activity["stalled"].clone();
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();

        assert_eq!(
            stalled,
            json!({
                "kind": "toolkit_not_found",
                "role": "undeclared",
                "alias": "files",
                "toolkit": "tools:files",
            })
        );
    });
}

#[test]
fn plugins_declare_toolkits() {
    run_with(json!({}), async |_, registry| {
        let toolkits = [
            "agents:default",
            "registry:default",
            "registry:read",
            "roles:default",
            "skills:default",
            "tasks:default",
            "tasks:turns",
            "tools:default",
        ];

        let names = toolkits.map(ToolkitName::from);
        let (_, loaded) = Tools::load(registry, &[], &names).await.unwrap();
        let declared = loaded
            .into_iter()
            .map(|toolkit| {
                let tools = toolkit
                    .tools
                    .into_iter()
                    .map(|(alias, tool)| json!([alias.to_string(), tool.name.to_string()]))
                    .collect::<Vec<_>>();
                (toolkit.name.to_string(), tools)
            })
            .collect::<BTreeMap<_, _>>();

        assert_eq!(
            json!(declared),
            json!({
                "agents:default": [
                    ["message_agent", "agents:message_agent"],
                    ["oneshot_agent", "agents:oneshot_agent"],
                    ["oneshot_agent_async", "agents:oneshot_agent_async"],
                    ["spawn_agent", "agents:spawn_agent"],
                    ["stop_agent", "agents:stop_agent"],
                ],
                "registry:default": [
                    ["install_plugin", "registry:install_plugin"],
                    ["list_plugins", "registry:list_plugins"],
                    ["list_providers", "registry:list_providers"],
                    ["preview_plugin", "registry:preview_plugin"],
                    ["preview_provider", "registry:preview_provider"],
                    ["remove_plugin", "registry:remove_plugin"],
                    ["remove_provider", "registry:remove_provider"],
                    ["write_provider", "registry:write_provider"],
                ],
                "registry:read": [
                    ["list_plugins", "registry:list_plugins"],
                    ["list_providers", "registry:list_providers"],
                    ["preview_provider", "registry:preview_provider"],
                ],
                "roles:default": [
                    ["delete_role", "roles:delete_role"],
                    ["edit_role", "roles:edit_role"],
                    ["list_roles", "roles:list_roles"],
                    ["read_role", "roles:read_role"],
                    ["write_role", "roles:write_role"],
                ],
                "skills:default": [
                    ["copy_skill", "skills:copy_skill"],
                    ["delete_skill", "skills:delete_skill"],
                    ["delete_skill_file", "skills:delete_skill_file"],
                    ["edit_skill_file", "skills:edit_skill_file"],
                    ["list_skills", "skills:list_skills"],
                    ["save_skill", "skills:save_skill"],
                    ["skill", "skills:skill"],
                    ["write_skill_file", "skills:write_skill_file"],
                ],
                "tasks:turns": [
                    ["withdraw_yield", "tasks:withdraw_yield"],
                    ["yield", "tasks:yield"],
                ],
                "tasks:default": [
                    ["cancel", "tasks:cancel"],
                    ["wait", "tasks:wait"],
                ],
                "tools:default": [
                    ["bash", "tools:bash"],
                    ["edit", "tools:edit"],
                    ["read", "tools:read"],
                    ["write", "tools:write"],
                ],
            })
        );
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
fn scripted_agents_write_load_and_copy_skills() {
    run_with(json!({}), async |fleet, registry| {
        let role = json!({
            "model": { "name": "sandbox:scripted" },
            "tools": { "write": { "name": "tools:write" } },
            "toolkits": { "skills": { "name": "skills:default" } },
            "workspace": { "name": "sandbox:default" },
        });
        let (status, _) = put(fleet, "/roles/author", None, &role).await;
        assert_eq!(status, StatusCode::CREATED);
        let call =
            |tool: &str, input: Value| json!({ "tool_calls": [{ "tool": tool, "input": input }] });
        let file =
            |path: &str, content: &str| json!({ "name": "pdf", "path": path, "content": content });
        let instructions = "---\nname: pdf\ndescription: Private.\n---\n\nRead the references.\n";
        let script = json!({
            "steps": [
                call("skills__write_skill_file", file("references/forms.md", "Fill forms.")),
                call("skills__write_skill_file", file("SKILL.md", instructions)),
                call("skills__write_skill_file", file("references/forms.md", "Fill forms.")),
                call(
                    "skills__edit_skill_file",
                    json!({
                        "name": "pdf",
                        "path": "references/forms.md",
                        "edits": [{ "old": "Fill", "new": "Complete" }],
                    }),
                ),
                call("skills__skill", json!({ "name": "pdf" })),
                call("skills__skill", json!({ "name": "pdf", "path": "references/forms.md" })),
                call("skills__copy_skill", json!({ "name": "pdf" })),
                call("write", json!({ "path": ".agents/skills/pdf/scripts/fill.py", "content": "print()" })),
                call(
                    "skills__save_skill",
                    json!({
                        "name": "pdf",
                        "directory": ".agents/skills/pdf",
                        "paths": ["scripts/fill.py"],
                    }),
                ),
                call("skills__delete_skill_file", json!({ "name": "pdf", "path": "references/forms.md" })),
                call("skills__skill", json!({ "name": "pdf", "path": "SKILL.md" })),
                { "text": "Done." },
            ],
        });

        start(fleet, "author", &script).await;

        let results: Vec<_> = events(fleet, "1")
            .await
            .into_iter()
            .filter(|event| event["type"] == "tool_result")
            .map(|event| {
                let output = &event["output"];
                json!([output["content"][0]["text"], output["is_error"]])
            })
            .collect();
        assert_eq!(
            Value::from(results),
            json!([
                ["Skill pdf is not available.", true],
                ["Wrote SKILL.md of skill pdf.", false],
                ["Wrote references/forms.md of skill pdf.", false],
                ["Edited references/forms.md of skill pdf.", false],
                [
                    "Read the references.\n\nFiles:\n- references/forms.md\n\nCall this tool again \
                     with a path to read one of these files.",
                    false,
                ],
                ["Complete forms.", false],
                ["Copied skill pdf to .agents/skills/pdf.", false],
                [
                    "Wrote 7 bytes to .agents/skills/pdf/scripts/fill.py.",
                    false
                ],
                ["Saved scripts/fill.py to skill pdf.", false],
                ["Deleted references/forms.md from skill pdf.", false],
                ["Read the references.", false],
            ]),
        );
        let copied = workspace_file(registry, "1", ".agents/skills/pdf/SKILL.md").await;
        assert_eq!(copied.as_deref(), Some(instructions));
        let skill = fleet.skill("pdf").await.unwrap().unwrap();
        assert_eq!(
            skill.files.keys().collect::<Vec<_>>(),
            ["SKILL.md", "scripts/fill.py"]
        );
    });
}

#[test]
fn retried_skill_tools_finish_without_repeating_writes() {
    run_with(json!({}), async |fleet, registry| {
        put_skill(fleet, "pdf").await;
        let role = json!({
            "model": { "name": "sandbox:scripted" },
            "workspace": { "name": "sandbox:default" },
        });
        let (status, _) = put(fleet, "/roles/author", None, &role).await;
        assert_eq!(status, StatusCode::CREATED);
        start(fleet, "author", &json!({ "steps": [{ "text": "Done." }] })).await;
        let context = workspace("sandbox:default", 1);
        let write_workspace = async |path: &str, content: &[u8]| {
            let file = WorkspaceWrite {
                path: path.into(),
                content: content.into(),
                expected: None,
                create_parents: true,
            };
            registry.write(&context, &file).await.unwrap();
        };

        let input = json!({ "name": "pdf", "path": "notes.md", "content": "One." });
        let output = execute(registry, "skills:write_skill_file", false, input.clone())
            .await
            .unwrap();
        assert_eq!(text(&output), "Wrote notes.md of skill pdf.");
        fleet
            .put_skill_file(
                "edit".into(),
                "pdf".into(),
                "notes.md".into(),
                b"Two.".into(),
                SkillPrecondition::Any,
            )
            .await
            .unwrap();
        let output = execute(registry, "skills:write_skill_file", true, input)
            .await
            .unwrap();
        assert_eq!(text(&output), "Wrote notes.md of skill pdf.");
        let (notes, _) = fleet.skill_file("pdf", "notes.md").await.unwrap().unwrap();
        assert_eq!(notes, b"Two.");

        let copied = ".agents/skills/pdf/notes.md";
        for is_retry in [false, true] {
            write_workspace(copied, b"Changed.").await;
            let output = execute(
                registry,
                "skills:copy_skill",
                is_retry,
                json!({ "name": "pdf" }),
            )
            .await
            .unwrap();
            assert_eq!(text(&output), "Copied skill pdf to .agents/skills/pdf.");
            let notes = workspace_file(registry, "1", copied).await;
            assert_eq!(notes.as_deref(), Some("Two."));
        }

        write_workspace("drafts/forms.md", b"Forms.").await;
        let input = json!({ "name": "pdf", "directory": "drafts", "paths": ["forms.md"] });
        let output = execute(registry, "skills:save_skill", false, input.clone())
            .await
            .unwrap();
        assert_eq!(text(&output), "Saved forms.md to skill pdf.");
        let version = fleet.skill("pdf").await.unwrap().unwrap().version;
        fleet
            .delete_skill("delete".into(), "pdf".into(), version)
            .await
            .unwrap();
        let output = execute(registry, "skills:save_skill", true, input)
            .await
            .unwrap();
        assert_eq!(text(&output), "Saved forms.md to skill pdf.");
        assert_eq!(fleet.skill("pdf").await.unwrap(), None);
    });
}

#[test]
fn skill_tools_hide_skills_outside_their_lists() {
    run_with(json!({}), async |fleet, registry| {
        for name in ["pdf", "secret"] {
            put_skill(fleet, name).await;
        }
        let provider = json!({
            "plugin": "skills",
            "config": { "skills": ["secret"] },
            "capabilities": { "skills": true },
        });
        let (status, _) = put_provider(fleet, "limited", None, &provider).await;
        assert_eq!(status, StatusCode::CREATED);
        let reader = json!({ "plugin": "skills", "capabilities": { "skills": "read" } });
        let (status, _) = put_provider(fleet, "reader", None, &reader).await;
        assert_eq!(status, StatusCode::CREATED);
        let tools = [
            "skill",
            "write_skill_file",
            "delete_skill_file",
            "save_skill",
        ];
        let mut role_tools = json!({});
        for tool in tools.iter().chain(&["list_skills"]) {
            role_tools[*tool] =
                json!({ "name": format!("limited:{tool}"), "config": { "skills": ["pdf*"] } });
        }
        let role = json!({ "model": { "name": "sandbox:scripted" }, "tools": role_tools });
        let (status, _) = put(fleet, "/roles/reader", None, &role).await;
        assert_eq!(status, StatusCode::CREATED);
        let call =
            |tool: &str, input: Value| json!({ "tool_calls": [{ "tool": tool, "input": input }] });
        let mut steps = Vec::new();
        for name in ["secret", "pdf-forms"] {
            let file = |path: &str| json!({ "name": name, "path": path, "version": "1" });
            let mut write = file("notes.md");
            write["content"] = "Notes.".into();
            let mut malformed = write.clone();
            malformed["version"] = "latest".into();
            let save = |paths| json!({ "name": name, "directory": "drafts", "paths": paths });
            steps.extend([
                call("skill", json!({ "name": name })),
                call("write_skill_file", write),
                call("delete_skill_file", file("SKILL.md")),
                call("save_skill", save(json!(["notes.md"]))),
                call("write_skill_file", malformed),
                call("save_skill", save(json!([]))),
            ]);
        }
        steps.extend([call("list_skills", json!({})), json!({ "text": "Done." })]);

        start(fleet, "reader", &json!({ "steps": steps })).await;

        let outputs: Vec<_> = events(fleet, "1")
            .await
            .into_iter()
            .filter(|event| event["type"] == "tool_result")
            .map(|event| event["output"].clone())
            .collect();
        for (outputs, name) in outputs.chunks(6).zip(["secret", "pdf-forms"]) {
            let unavailable = format!("Skill {name} is not available.");
            let texts: Vec<_> = outputs
                .iter()
                .map(|output| output["content"][0]["text"].clone())
                .collect();
            assert_eq!(
                Value::from(texts),
                json!([
                    unavailable,
                    unavailable,
                    unavailable,
                    unavailable,
                    "The version must come from list_skills.",
                    "List at least one file to save.",
                ]),
            );
            assert!(outputs.iter().all(|output| output["is_error"] == true));
        }
        let version = fleet.skill("pdf").await.unwrap().unwrap().version;
        let listed = outputs[12]["content"][0]["text"].as_str().unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(listed).unwrap(),
            json!([{ "name": "pdf", "version": version.to_string(), "description": "About pdf." }]),
        );
        let input = json!({ "name": "secret", "path": "SKILL.md", "content": "" });
        let error = execute(registry, "reader:write_skill_file", false, input)
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("skill writes are not allowed"),
            "{error}"
        );
    });
}

#[test]
fn skill_files_are_read_as_text_or_images() {
    run(async |fleet| {
        put_skill(fleet, "pdf").await;
        let image = include_bytes!("../../../fleet-store/tests/fixtures/image.png").to_vec();
        for (path, content) in [
            ("assets/logo.png", image),
            ("assets/data.bin", vec![0, 159]),
        ] {
            fleet
                .put_skill_file(
                    path.into(),
                    "pdf".into(),
                    path.into(),
                    content,
                    SkillPrecondition::Any,
                )
                .await
                .unwrap();
        }
        let role = json!({
            "model": { "name": "sandbox:scripted" },
            "tools": { "skill": { "name": "skills:skill" } },
        });
        let (status, _) = put(fleet, "/roles/viewer", None, &role).await;
        assert_eq!(status, StatusCode::CREATED);
        let call = |path: &str| json!({ "tool_calls": [{ "tool": "skill", "input": { "name": "pdf", "path": path } }] });
        let script = json!({
            "steps": [call("assets/logo.png"), call("assets/data.bin"), { "text": "Done." }],
        });

        start(fleet, "viewer", &script).await;

        let outputs: Vec<_> = events(fleet, "1")
            .await
            .into_iter()
            .filter(|event| event["type"] == "tool_result")
            .map(|event| event["output"].clone())
            .collect();
        assert_eq!(
            outputs[0]["content"][0]["text"],
            "assets/logo.png: image/png image, 2x1 pixels."
        );
        assert_eq!(outputs[0]["content"][1]["type"], "image");
        assert_eq!(
            outputs[1],
            json!({
                "content": [{
                    "type": "text",
                    "text": "assets/data.bin is neither text nor an image. Use copy_skill to copy \
                             the skill into the workspace and use the file there.",
                }],
                "is_error": true,
            }),
        );
    });
}

#[test]
fn stored_roles_that_break_the_rules_still_run() {
    run(async |fleet| {
        let name = "a".repeat(65);
        let role = fleet_core::Role {
            name: name.as_str().into(),
            parameters: BTreeMap::new(),
            model: Configured {
                name: "sandbox:scripted".into(),
                config: JsonObject::new(),
            },
            tools: BTreeMap::new(),
            toolkits: BTreeMap::new(),
            system_prompt: String::new(),
            compaction: None,
            extensions: JsonObject::from_iter([(crate::roles::TITLE.into(), "Two\nlines".into())]),
        };
        fleet.put_role("stored".into(), role, None).await.unwrap();

        let end = start(fleet, &name, &json!({ "steps": [{ "text": "Done." }] })).await;

        assert_eq!(end.payload, TurnEnd::Completed);
        assert_eq!(reply(fleet).await, "Done.");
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
                { "tool_calls": [delegate("slow", json!({ "text": "Never." }))] },
                { "tool_calls": [{ "tool": "cancel", "input": { "tasks": ["slow", "missing"] } }] },
                { "tool_calls": [{ "tool": "cancel", "input": { "tasks": ["slow", "fast"] } }] },
                {
                    "tool_calls": [
                        delegate("fast", json!({ "text": "Again.", "delay_ms": 100 })),
                        delegate("twin", json!({ "text": "Twin." })),
                        delegate("twin", json!({ "text": "Twin." })),
                        wait,
                    ],
                },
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
            if results.len() == 10 {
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
        let text = |text: &str| results.iter().position(|(other, _)| other == text).unwrap();
        let waits = results
            .iter()
            .enumerate()
            .filter_map(|(index, (text, _))| (text == "Finished: fast.").then_some(index))
            .collect::<Vec<_>>();
        assert!(text("Helped.") < waits[0] && text("Again.") < waits[1]);
        let mut results = results;
        results.sort();
        assert_eq!(
            results,
            [
                ("Again.".into(), false),
                (
                    "Another running call already uses the task name slow. Choose a different \
                     name."
                        .into(),
                    true,
                ),
                (
                    "Another running call already uses the task name twin. Choose a different \
                     name."
                        .into(),
                    true,
                ),
                ("Finished: fast.".into(), false),
                ("Finished: fast.".into(), false),
                ("Helped.".into(), false),
                (
                    "No call in this conversation uses these task names: missing.".into(),
                    true,
                ),
                stopped,
                interrupted,
                ("Twin.".into(), false),
            ]
        );
    });
}

#[test]
fn tools_checkpoint_without_access_to_other_tools() {
    run_config(fixture_config(), async |fleet, _| {
        let provider = json!({ "plugin": "fixture", "config": { "tools": ["compose"] }, "capabilities": { "workers": true } });
        let (status, _) = put_provider(fleet, "fixture", None, &provider).await;
        assert_eq!(status, StatusCode::CREATED);
        let role = json!({
            "model": { "name": "sandbox:scripted" },
            "tools": { "compose": { "name": "fixture:compose" } },
        });
        let (status, _) = put(fleet, "/roles/composer", None, &role).await;
        assert_eq!(status, StatusCode::CREATED);
        let script = json!({
            "steps": [
                { "tool_calls": [{ "tool": "compose", "input": {"steps":[
                    { "save": "private" }, { "state": null }, { "list": null }
                ]} }] },
                { "text": "Done." },
            ],
        });
        start(fleet, "composer", &script).await;
        let history = events(fleet, "1").await;
        let results: Value =
            serde_json::from_str(history[2]["output"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(results, json!([null, "private", {"error":"other"}]));
    });
}

#[test]
fn tools_call_the_tools_of_their_agents_role() {
    run_config(fixture_config(), async |fleet, _| {
        let provider = json!({
            "plugin": "fixture",
            "config": {
                "tools": ["compose", "echo", "image"],
                "toolkits": { "kit": { "echo": "echo" } },
            },
            "capabilities": { "workers": true, "blobs": true, "tool_access": true },
        });
        let (status, _) = put_provider(fleet, "fixture", None, &provider).await;
        assert_eq!(status, StatusCode::CREATED);
        let role = json!({
            "model": { "name": "sandbox:scripted" },
            "tools": {
                "compose": { "name": "fixture:compose" },
                "echo": { "name": "fixture:echo", "config": { "mode": "role" }, "hidden": true },
                "image": { "name": "fixture:image", "hidden": true },
            },
            "toolkits": { "kit": { "name": "fixture:kit", "hidden": true } },
        });
        let (status, _) = put(fleet, "/roles/composer", None, &role).await;
        assert_eq!(status, StatusCode::CREATED);
        let nested =
            json!({ "steps": [{ "call": ["a", "echo", { "text": "inner" }] }, { "state": null }] });
        let steps = json!([
            { "list": null },
            { "call": ["a", "echo", { "text": "hi" }] },
            { "call": ["b", ["kit", "echo"], {}] },
            { "call": ["c", "image", {}] },
            { "call": ["d", "missing", {}] },
            { "call": ["a", "echo", { "text": "other" }] },
            { "call": ["e", "compose", nested] },
            { "checkpoint": ["saved", ["b"]] },
            { "state": null },
        ]);
        let script = json!({
            "steps": [
                { "tool_calls": [{ "tool": "compose", "input": { "steps": steps } }] },
                { "text": "Done." },
            ],
        });

        let end = start(fleet, "composer", &script).await;

        assert_eq!(end.payload, TurnEnd::Completed);
        let events = events(fleet, "1").await;
        let output = &events
            .iter()
            .find(|event| event["type"] == "tool_result")
            .unwrap()["output"];
        let results: Value =
            serde_json::from_str(output["content"][0]["text"].as_str().unwrap()).unwrap();
        let executed = |result: &Value| -> Value {
            serde_json::from_str(result["text"][0].as_str().unwrap()).unwrap()
        };
        assert_eq!(
            results[0],
            json!([
                ["compose", "fixture:compose", false],
                ["echo", "fixture:echo", true],
                ["image", "fixture:image", true],
                ["kit.echo", "fixture:echo", true],
            ])
        );
        assert_eq!(executed(&results[1])["config"], json!({ "mode": "role" }));
        assert_eq!(executed(&results[2])["config"], json!({}));
        assert_eq!(results[3], json!({ "text": [], "is_error": false }));
        assert_eq!(results[4], json!({ "error": "tool-not-found" }));
        assert_eq!(results[5], json!({ "error": "conflict" }));
        let inner: Value = executed(&results[6]);
        assert_eq!(executed(&inner[0])["executed"], "echo");
        assert_eq!(inner[1], Value::Null);
        assert_eq!(results[7], Value::Null);
        assert_eq!(results[8], "saved");
        assert_eq!(output["content"][1]["type"], "image");
        let image = output["content"][1]["blob_id"].as_str().unwrap();
        let blob = fleet
            .blob_store()
            .agent_blobs(1.into())
            .read(image.parse::<u128>().unwrap().into(), 1 << 20)
            .await
            .unwrap();
        assert_eq!(
            blob,
            include_bytes!("../../../fleet-store/tests/fixtures/image.png")
        );
        assert_eq!(reply(fleet).await, "Done.");
    });
}

#[cfg(unix)]
fn run_bash(test: impl AsyncFnOnce(&Fleet, &Path)) {
    let directory = temporary_directory();
    let mut config = config(json!({}));
    config.plugins.insert(
        "host".parse().unwrap(),
        crate::PluginConfig::Local {
            path: plugins().join("fleet_plugin_host.wasm"),
        },
    );
    runtime().block_on(run_installed(config, &directory, async |fleet, _| {
        let host = json!({
            "process": true,
            "filesystem": [
                { "host_path": "/tmp", "guest_path": "/tmp", "read_only": true },
                { "host_path": directory.join("data"), "guest_path": "/state", "read_only": false },
            ],
        });
        for (name, capabilities) in [
            ("sandbox", json!({ "workers": true, "credentials": true })),
            ("host", host),
            ("tools", json!({ "workspaces": ["host"], "blobs": true })),
            ("tasks", json!({ "tool_calls": true })),
        ] {
            let provider = json!({ "plugin": name, "capabilities": capabilities });
            let (status, body) = put_provider(fleet, name, None, &provider).await;
            assert_eq!(status, StatusCode::CREATED, "{body}");
        }
        let role = json!({
            "model": { "name": "sandbox:scripted" },
            "tools": {
                "bash": { "name": "tools:bash", "config": { "output_limit": 5 } },
                "cancel": { "name": "tasks:cancel" },
                "wait": { "name": "tasks:wait" },
            },
            "workspace": { "name": "host:default", "config": { "cwd": "/tmp" } },
        });
        let (status, body) = put(fleet, "/roles/runner", None, &role).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        test(fleet, &directory).await;
    }));
    fs::remove_dir_all(directory).unwrap();
}

#[cfg(unix)]
#[test]
fn bash_merges_output_before_applying_the_limit() {
    run_bash(async |fleet, _| {
        let script = json!({
            "steps": [
                { "tool_calls": [{ "tool": "bash", "input": {
                    "command": "cat; printf ab; printf cdef >&2; printf gh; exit 7",
                    "timeout_ms": 5000,
                } }] },
                { "text": "Done." },
            ],
        });
        start(fleet, "runner", &script).await;
        let history = events(fleet, "1").await;
        assert_eq!(
            history[2]["output"]["content"][0]["text"],
            "abc\n[Omitted 3 bytes of tool output]\ngh\n[exit status 7]\n"
        );
    });
}

#[cfg(unix)]
#[test]
fn bash_logs_output_while_running_in_the_background() {
    run_bash(async |fleet, directory| {
        let script = json!({
            "steps": [
                { "tool_calls": [{ "tool": "bash", "input": {
                    "command": "cat; printf fast", "background_after_ms": 10000, "timeout_ms": 5000,
                } }] },
                { "tool_calls": [{ "tool": "bash", "input": {
                    "command": "printf start; printf error >&2; echo $$ > started; while [ ! -f release ]; do sleep 0.05; done; printf end; exit 7",
                    "cwd": directory, "background_after_ms": 200, "timeout_ms": 15000,
                } }] },
                { "text": "Waiting." },
            ],
        });

        let end = start(fleet, "runner", &script).await;
        let history = events(fleet, "1").await;
        assert_eq!(end.payload, TurnEnd::Completed);
        assert_eq!(history[2]["output"]["content"][0]["text"], "fast");
        assert_eq!(history[4]["type"], "tool_call_detached");
        let message = history[4]["output"]["content"][0]["text"].as_str().unwrap();
        let (task, path) = message.split_once("\nOutput: ").unwrap();
        let (name, pid_line) = task
            .strip_prefix("Running in the background as task ")
            .unwrap()
            .split_once(".\n")
            .unwrap();
        let log = Path::new(path);
        while !directory.join("started").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let pid = fs::read_to_string(directory.join("started")).unwrap();
        assert_eq!(fs::read_to_string(log.with_file_name("pid")).unwrap(), pid);
        assert!(
            pid_line == format!("PID: {}", pid.trim())
                || pid_line == format!("PID file: {}", log.with_file_name("pid").display())
        );
        assert_eq!(fs::read(log).unwrap(), b"starterror");

        let finish = json!({
            "steps": [
                { "tool_calls": [{ "tool": "bash", "input": {
                    "command": "touch release", "cwd": directory, "background_after_ms": 10000,
                } }] },
                { "tool_calls": [{ "tool": "wait", "input": { "tasks": [name] } }] },
                { "text": "Done." },
            ],
        });
        let end = send(fleet, 2, &finish).await;
        let results: Vec<_> = events(fleet, "1")
            .await
            .into_iter()
            .filter(|event| event["type"] == "tool_result")
            .collect();
        let result = results
            .iter()
            .find(|event| event["call_id"] == history[4]["call_id"])
            .unwrap();

        assert_eq!(end.payload, TurnEnd::Completed);
        assert!(
            results
                .iter()
                .any(|event| event["output"]["content"][0]["text"]
                    == "The command completed with no output.")
        );
        assert_eq!(result["output"]["is_error"], true);
        assert_eq!(
            result["output"]["content"][0]["text"],
            format!("sta\n[Omitted 8 bytes of tool output]\nnd\n[exit status 7]\nOutput: {path}\n")
        );
        assert_eq!(
            results.last().unwrap()["output"]["content"][0]["text"],
            format!("Finished: {name}.")
        );
        assert_eq!(fs::read(log).unwrap(), b"starterrorend");
        remove_log(log);
    });
}

#[cfg(unix)]
#[test]
fn bash_can_background_immediately_and_still_time_out() {
    run_bash(async |fleet, _| {
        let script = json!({
            "steps": [
                { "tool_calls": [{ "tool": "bash", "input": {
                    "command": "printf hello; exec sleep 30", "background_after_ms": 0, "timeout_ms": 1000,
                } }] },
                { "text": "Waiting." },
            ],
        });
        let end = start(fleet, "runner", &script).await;
        let history = events(fleet, "1").await;
        assert_eq!(end.payload, TurnEnd::Completed);
        assert_eq!(history[2]["type"], "tool_call_detached");
        let message = history[2]["output"]["content"][0]["text"].as_str().unwrap();
        assert!(message.starts_with("Running in the background as task bash-"));
        let (_, path) = message.split_once("\nOutput: ").unwrap();
        let output = loop {
            let history = events(fleet, "1").await;
            if let Some(result) = history.iter().find(|event| event["type"] == "tool_result") {
                break result["output"].clone();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };

        assert_eq!(output["is_error"], true);
        assert_eq!(
            output["content"][0]["text"],
            format!("hello\n[timed out]\nOutput: {path}\n")
        );
        remove_log(Path::new(path));
    });
}

#[cfg(unix)]
#[test]
fn cancelling_background_bash_preserves_its_log_and_stops_the_command() {
    run_bash(async |fleet, directory| {
        let script = json!({
            "steps": [
                { "tool_calls": [{ "tool": "bash", "input": {
                    "command": "printf ready; while [ ! -f release ]; do sleep .05; done; touch finished",
                    "cwd": directory, "background_after_ms": 0, "timeout_ms": 15000,
                } }] },
                { "text": "Waiting." },
            ],
        });
        start(fleet, "runner", &script).await;
        let history = events(fleet, "1").await;
        let message = history[2]["output"]["content"][0]["text"].as_str().unwrap();
        let (task, path) = message.split_once("\nOutput: ").unwrap();
        let name = task
            .strip_prefix("Running in the background as task ")
            .unwrap()
            .split_once('.')
            .unwrap()
            .0;
        while !fs::read(path).is_ok_and(|log| log == b"ready") {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let cancel = json!({
            "steps": [
                { "tool_calls": [{ "tool": "cancel", "input": { "tasks": [name] } }] },
                { "text": "Done." },
            ],
        });

        send(fleet, 2, &cancel).await;
        fs::write(directory.join("release"), "").unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;

        let history = events(fleet, "1").await;
        let results: Vec<_> = history
            .iter()
            .filter(|event| event["type"] == "tool_result")
            .collect();
        assert_eq!(results[0]["output"]["is_error"], true);
        assert!(
            results[0]["output"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .ends_with(&format!("Output: {path}"))
        );
        assert_eq!(
            results[1]["output"]["content"][0]["text"],
            format!("Stopped: {name}.")
        );
        assert!(!directory.join("finished").exists());
        remove_log(Path::new(path));
    });
}

#[cfg(unix)]
fn remove_log(log: &Path) {
    fs::remove_file(log).unwrap();
    fs::remove_file(log.with_file_name("pid")).unwrap();
    fs::remove_dir(log.parent().unwrap()).unwrap();
}

#[test]
fn detached_tool_calls_outlast_their_turn_until_they_are_interrupted() {
    run_config(fixture_config(), async |fleet, _| {
        let provider = json!({
            "plugin": "fixture",
            "config": { "tools": ["detach"] },
            "capabilities": { "workers": true },
        });
        let (status, _) = put_provider(fleet, "fixture", None, &provider).await;
        assert_eq!(status, StatusCode::CREATED);
        let role = json!({
            "model": { "name": "sandbox:scripted" },
            "tools": { "detach": { "name": "fixture:detach" } },
        });
        let (status, _) = put(fleet, "/roles/detacher", None, &role).await;
        assert_eq!(status, StatusCode::CREATED);
        let script = json!({
            "steps": [
                { "tool_calls": [{ "tool": "detach", "input": {} }] },
                { "text": "Waiting." },
                { "text": "Done." },
            ],
        });
        let types = async || {
            events(fleet, "1")
                .await
                .iter()
                .map(|event| event["type"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        };

        let end = start(fleet, "detacher", &script).await;
        let (_, calls) = call(fleet, "GET", "/agents/1/tool-calls", None).await;
        let interrupt = json!({ "include_async_tool_calls": false });
        let (status, _) = call(fleet, "POST", "/agents/1/interrupts", Some(&interrupt)).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        while types().await.len() < 6 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let call_id = calls[0]["id"].as_str().unwrap();
        let interrupt = json!({ "call_ids": [call_id] });
        let path = "/agents/1/tool-calls/interrupts";
        let (status, _) = call(fleet, "POST", path, Some(&interrupt)).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        while types().await.len() < 9 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        assert_eq!(end.payload, TurnEnd::Completed);
        assert_eq!(calls[0]["is_async"], true);
        assert_eq!(
            types().await,
            [
                "input",
                "model_response",
                "tool_call_detached",
                "model_response",
                "turn_end",
                "turn_end",
                "tool_result",
                "model_response",
                "turn_end",
            ]
        );
        let events = events(fleet, "1").await;
        assert_eq!(
            events[2],
            json!({
                "type": "tool_call_detached",
                "call_id": call_id,
                "output": {
                    "content": [{ "type": "text", "text": "Running in the background." }],
                    "is_error": false,
                },
            })
        );
        assert_eq!(events[5]["reason"], "interrupted");
        assert_eq!(
            events[6]["output"]["content"][0]["text"],
            format!("Stopped task {call_id}.")
        );
        assert_eq!(reply(fleet).await, "Done.");
    });
}

#[test]
fn suspended_tool_calls_run_again_once_their_time_passes() {
    run_config(fixture_config(), async |fleet, _| {
        let provider = json!({
            "plugin": "fixture",
            "config": { "tools": ["suspend"] },
            "capabilities": { "workers": true },
        });
        let (status, _) = put_provider(fleet, "fixture", None, &provider).await;
        assert_eq!(status, StatusCode::CREATED);
        let role = json!({
            "model": { "name": "sandbox:scripted" },
            "tools": { "suspend": { "name": "fixture:suspend" } },
        });
        let (status, _) = put(fleet, "/roles/sleeper", None, &role).await;
        assert_eq!(status, StatusCode::CREATED);
        let now = || {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap();
            u64::try_from(now.as_millis()).unwrap()
        };
        let until = now() + 1_000;
        let script = json!({
            "steps": [
                { "tool_calls": [{ "tool": "suspend", "input": { "until": until } }] },
                { "text": "Done." },
            ],
        });

        let end = start(fleet, "sleeper", &script).await;

        assert_eq!(end.payload, TurnEnd::Completed);
        assert!(now() >= until);
        let events = events(fleet, "1").await;
        let types = events
            .iter()
            .map(|event| event["type"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            types,
            [
                "input",
                "model_response",
                "tool_result",
                "model_response",
                "turn_end"
            ]
        );
        let call_id = events[1]["output"][0]["id"].as_str().unwrap();
        assert_eq!(
            events[2]["output"]["content"][0]["text"],
            format!("Woke from wake {call_id}.")
        );
        assert_eq!(reply(fleet).await, "Done.");
    });
}

#[test]
fn tool_calls_send_messages_to_their_agent() {
    run_config(fixture_config(), async |fleet, _| {
        let provider = json!({
            "plugin": "fixture",
            "config": { "tools": ["message"] },
            "capabilities": { "workers": true, "agents": true },
        });
        let (status, _) = put_provider(fleet, "fixture", None, &provider).await;
        assert_eq!(status, StatusCode::CREATED);
        let role = json!({
            "model": { "name": "sandbox:scripted" },
            "tools": { "message": { "name": "fixture:message" } },
        });
        let (status, _) = put(fleet, "/roles/notifier", None, &role).await;
        assert_eq!(status, StatusCode::CREATED);
        let steps = json!([
            { "send": ["tick", "Tick"] },
            { "send": ["tock", "Tock"] },
            { "edit": ["edit", 0, "Tick again"] },
            { "withdraw": ["withdraw", 1] },
        ]);
        let script = json!({
            "steps": [
                { "tool_calls": [{ "tool": "message", "input": { "steps": steps } }] },
                { "text": "Received." },
            ],
        });

        let turn = start(fleet, "notifier", &script).await;
        let history = events(fleet, "1").await;
        let result = &history[3];
        let text = result["output"]["content"][0]["text"].as_str().unwrap();
        let results: Value = serde_json::from_str(text).unwrap();
        let tick = results[0].as_str().unwrap();
        let end = fleet
            .wait_for_turn_end(1.into(), tick.parse::<u128>().unwrap().into())
            .await
            .unwrap();

        assert_eq!(end, turn);
        assert_eq!(end.payload, TurnEnd::Completed);
        assert_eq!(results.as_array().unwrap()[2..], [Value::Null, Value::Null]);
        assert_eq!(
            history[2],
            json!({
                "type": "input",
                "message_id": tick,
                "origin": { "type": "tool_call", "call_id": result["call_id"] },
                "content": [{ "type": "text", "text": "Tick again" }],
            })
        );
        assert_eq!(reply(fleet).await, "Received.");
    });
}

#[test]
fn agents_created_in_nested_calls_belong_to_the_driving_call() {
    run_config(fixture_config(), async |fleet, providers| {
        let provider = json!({
            "plugin": "fixture",
            "config": { "tools": ["compose"] },
            "capabilities": { "workers": true, "tool_access": true },
        });
        let (status, _) = put_provider(fleet, "fixture", None, &provider).await;
        assert_eq!(status, StatusCode::CREATED);
        let role = json!({
            "model": { "name": "sandbox:scripted" },
            "tools": {
                "compose": { "name": "fixture:compose" },
                "delegate": { "name": "agents:oneshot_agent", "hidden": true },
            },
        });
        let (status, _) = put(fleet, "/roles/composer", None, &role).await;
        assert_eq!(status, StatusCode::CREATED);
        let delegate = |title: &str, step: Value| {
            let prompt = json!({ "steps": [step] }).to_string();
            json!({ "role": "assistant", "title": title, "prompt": prompt })
        };
        let write = json!({
            "tool_calls": [{ "tool": "write", "input": { "path": "notes.txt", "content": "kept" } }],
        });
        let wait = json!({ "text": "Late.", "delay_ms": 30000 });
        let steps = json!([
            { "call": ["a", "delegate", delegate("writer", write)] },
            { "checkpoint": ["", ["a"]] },
            { "call": ["a", "delegate", delegate("rewriter", json!({ "text": "Done." }))] },
            { "call": ["b", "delegate", delegate("waiter", wait)] },
        ]);
        let script = json!({
            "steps": [
                { "tool_calls": [{ "tool": "compose", "input": { "steps": steps } }] },
                { "text": "Done." },
            ],
        });
        let agent = json!({ "id": "1", "role": "composer", "message": message(1, &script) });

        let (status, _) = call(fleet, "POST", "/agents", Some(&agent)).await;
        assert_eq!(status, StatusCode::CREATED);
        let children = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let (_, children) = call(fleet, "GET", "/agents?parent=1", None).await;
                let children = children["agents"].as_array().unwrap().clone();
                if let Some(waiter) = children.iter().find(|child| child["title"] == "waiter")
                    && !events(fleet, waiter["id"].as_str().unwrap())
                        .await
                        .is_empty()
                {
                    break children;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let child = |title: &str| {
            children
                .iter()
                .find(|child| child["title"] == title)
                .unwrap()
        };
        let (writer, rewriter, waiter) = (child("writer"), child("rewriter"), child("waiter"));
        let writer_id = writer["id"].as_str().unwrap();
        let kept = workspace_file(providers, writer_id, "notes.txt").await;
        let interrupt = json!({ "include_async_tool_calls": false });
        let path = format!("/agents/{}/interrupts", waiter["id"].as_str().unwrap());
        let (status, _) = call(fleet, "POST", &path, Some(&interrupt)).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        let end = fleet.wait_for_turn_end(1.into(), 1.into()).await.unwrap();
        let released = tokio::time::timeout(
            Duration::from_secs(10),
            wait_for_release(providers, writer_id, "notes.txt"),
        )
        .await;

        assert_eq!(kept.as_deref(), Some("kept"));
        assert_eq!(end.payload, TurnEnd::Completed);
        let result = events(fleet, "1")
            .await
            .into_iter()
            .find(|event| event["type"] == "tool_result")
            .unwrap();
        assert_eq!(
            writer["parent"],
            json!({ "agent": "1", "call": result["call_id"] })
        );
        assert_ne!(rewriter["id"], writer["id"]);
        assert_eq!(rewriter["parent"], writer["parent"]);
        released.unwrap();
    });
}

#[test]
fn code_calls_hidden_tools_and_toolkits() {
    run_config(codemode_config(), async |fleet, _| {
        let request = json!({ "plugin": "codemode" });
        let (status, preview) = call(fleet, "POST", "/provider-previews", Some(&request)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(preview["requirements"]["blobs"], true);
        assert_eq!(preview["requirements"]["tool_access"], true);
        assert_eq!(preview["requirements"]["agents"], false);
        assert_eq!(preview["requirements"]["tool_calls"], false);
        put_coder(
            fleet,
            &[("echo", "fixture:echo"), ("image", "fixture:image")],
        )
        .await;
        let code = r#"
            const [found] = search("kit echo", 1);
            console.log(found.path, found.input_schema);
            const echo = JSON.parse(await tools.echo({ text: "hi" }));
            const call = found.path.split('.').slice(1).reduce((obj, key) => obj[key], tools);
            const kit = JSON.parse(await call({}));
            await tools.image({});
            return [echo.executed, kit.executed];
        "#;

        let outputs = run_code(fleet, &[code]).await;

        let [output] = outputs.as_slice() else {
            panic!("expected one output: {outputs:?}");
        };
        assert_eq!(output["is_error"], false, "{output}");
        assert_eq!(
            output["content"][0]["text"],
            "tools.kit.echo {\"type\":\"object\"}\n[\"echo\",\"echo\"]"
        );
        assert_eq!(output["content"][1]["type"], "image");
    });
}

#[test]
fn code_receives_results_in_completion_order() {
    run_config(codemode_config(), async |fleet, _| {
        put_coder(
            fleet,
            &[
                ("echo", "fixture:echo"),
                ("delegate", "agents:oneshot_agent"),
            ],
        )
        .await;
        let code = r#"
            const call = (delay) => delay
                ? tools.delegate({
                    role: "assistant",
                    prompt: JSON.stringify({ steps: [{ text: "slow", delay_ms: delay }] }),
                })
                : tools.echo({});
            const first = await Promise.race([
                call(500).then(() => "slow"),
                call(0).then(() => "fast"),
            ]);

            const made = [];
            const chain = async (name, delay) => {
                made.push(`${name}1`);
                await call(delay);
                made.push(`${name}2`);
                await call(0);
            };
            await Promise.all([chain("a", 500), chain("b", 0)]);
            await Promise.all([chain("c", 0), chain("d", 500)]);
            return { first, made };
        "#;

        let outputs = run_code(fleet, &[code]).await;

        assert_eq!(
            serde_json::from_str::<Value>(outputs[0]["content"][0]["text"].as_str().unwrap())
                .unwrap(),
            json!({
                "first": "fast",
                "made": ["a1", "b1", "b2", "a2", "c1", "d1", "c2", "d2"],
            })
        );
    });
}

#[test]
fn code_is_retried_after_provider_errors_and_replays_its_calls() {
    run_config(codemode_config(), async |fleet, providers| {
        let unapproved = json!({ "plugin": "registry" });
        let (status, _) = put_provider(fleet, "guarded", None, &unapproved).await;
        assert_eq!(status, StatusCode::CREATED);
        put_coder(
            fleet,
            &[
                ("write", "tools:write"),
                ("edit", "tools:edit"),
                ("read", "tools:read"),
                ("providers", "guarded:list_providers"),
            ],
        )
        .await;
        let code = r#"
            await tools.write({ path: "notes.txt", content: "a" });
            await tools.edit({ path: "notes.txt", edits: [{ old: "a", new: "ab" }] });
            try {
                await tools.providers({});
            } catch (error) {
                return "caught";
            }
            return await tools.read({ path: "notes.txt" });
        "#;
        let script = json!({
            "steps": [
                { "tool_calls": [{ "tool": "execute", "input": { "code": code } }] },
                { "text": "Done." },
            ],
        });
        let agent = json!({ "id": "1", "role": "coder", "message": message(1, &script) });
        let (status, _) = call(fleet, "POST", "/agents", Some(&agent)).await;
        assert_eq!(status, StatusCode::CREATED);
        let stalled = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let (_, activity) = call(fleet, "GET", "/agents/1/activity", None).await;
                if !activity["stalled"].is_null() {
                    return activity["stalled"].clone();
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let approved = json!({ "plugin": "registry", "capabilities": { "registry": "read" } });

        replace_provider(fleet, "guarded", &approved).await;
        let (status, _) = call(fleet, "POST", "/agents/1/resumes", Some(&json!({}))).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        let end = fleet.wait_for_turn_end(1.into(), 1.into()).await.unwrap();

        assert_eq!(
            stalled,
            json!({ "kind": "tool_error", "tool": "codemode:execute" })
        );
        assert_eq!(end.payload, TurnEnd::Completed);
        let result = events(fleet, "1")
            .await
            .into_iter()
            .find(|event| event["type"] == "tool_result")
            .unwrap();
        assert_eq!(
            result["output"],
            json!({ "content": [{ "type": "text", "text": "ab" }], "is_error": false })
        );
        assert_eq!(
            workspace_file(providers, "1", "notes.txt").await.as_deref(),
            Some("ab")
        );
    });
}

#[test]
fn code_waits_in_place_and_detaches_only_if_still_running() {
    run_config(codemode_config(), async |fleet, _| {
        put_coder(fleet, &[("echo", "fixture:echo")]).await;
        let code = r#"
            const order = [];
            await Promise.all([
                sleep(300).then(() => order.push("first")),
                tools.echo({}).then(() => order.push("tool")),
                sleep(0).then(() => order.push("last")),
            ]);
            return order;
        "#;
        let script = json!({
            "steps": [
                { "tool_calls": [{ "tool": "execute", "input": {
                    "code": "return 'fast'", "task": "fast", "background_after_ms": 10000,
                } }] },
                { "tool_calls": [
                    { "tool": "execute", "input": {
                        "code": code, "task": "slow", "background_after_ms": 30,
                    } },
                    { "tool": "tasks__wait", "input": { "tasks": ["slow", "fast"] } },
                ] },
                { "text": "Done." },
            ],
        });

        let before = std::time::Instant::now();
        start(fleet, "coder", &script).await;
        let history = events(fleet, "1").await;

        assert!(before.elapsed() >= Duration::from_millis(300));
        assert_eq!(history[2]["output"]["content"][0]["text"], "fast");
        assert_eq!(history[4]["type"], "tool_call_detached");
        assert_eq!(
            history[4]["output"]["content"][0]["text"],
            "Running in the background as task slow."
        );
        assert_eq!(
            history[5]["output"]["content"][0]["text"],
            r#"["last","tool","first"]"#
        );
        assert_eq!(
            history[6]["output"]["content"][0]["text"],
            "Finished: fast, slow."
        );
    });
}

#[test]
fn code_binds_before_detaching_and_cancels_while_asleep() {
    run_config(codemode_config(), async |fleet, _| {
        put_coder(fleet, &[]).await;
        let task = |code: &str, delay: u32| {
            json!({ "tool_calls": [{ "tool": "execute", "input": {
                "code": code, "task": "timer", "background_after_ms": delay,
            } }] })
        };
        let script = json!({
            "steps": [
                task("await sleep(60000)", 50),
                task("throw 'did run'", 0),
                { "tool_calls": [{ "tool": "tasks__cancel", "input": { "tasks": ["timer"] } }] },
                task("return 'done'", 0),
                { "tool_calls": [{ "tool": "tasks__wait", "input": { "tasks": ["timer"] } }] },
                { "text": "Done." },
            ],
        });

        start(fleet, "coder", &script).await;
        let history = events(fleet, "1").await;
        let outputs = history
            .iter()
            .filter_map(|event| event["output"]["content"][0]["text"].as_str())
            .collect::<Vec<_>>();

        assert_eq!(
            outputs,
            [
                "Running in the background as task timer.",
                "Another running call already uses the task name timer. Choose a different name.",
                "The script was interrupted.",
                "Stopped: timer.",
                "Running in the background as task timer.",
                "done",
                "Finished: timer.",
            ]
        );
    });
}

#[test]
fn code_requires_a_task_and_delay_together() {
    run_config(codemode_config(), async |fleet, _| {
        put_coder(fleet, &[]).await;
        let invalid = |mut input: Value| {
            input["code"] = "return 1".into();
            json!({ "tool": "execute", "input": input })
        };
        let script = json!({
            "steps": [
                { "tool_calls": [{ "tool": "execute", "input": {
                    "code": "return 'foreground'", "task": null, "background_after_ms": null,
                } }] },
                { "tool_calls": [
                    invalid(json!({ "task": "timer" })),
                    invalid(json!({ "background_after_ms": 0 })),
                    invalid(json!({ "task": "  ", "background_after_ms": 0 })),
                    invalid(json!({ "task": "timer", "background_after_ms": -1 })),
                    invalid(json!({ "task": "timer", "background_after_ms": 0.5 })),
                    invalid(json!({ "task": "timer", "background_after_ms": null })),
                ] },
                { "text": "Done." },
            ],
        });

        start(fleet, "coder", &script).await;
        let history = events(fleet, "1").await;

        assert_eq!(history[2]["output"]["content"][0]["text"], "foreground");
        assert!(
            !history
                .iter()
                .any(|event| event["type"] == "tool_call_detached")
        );
        assert_eq!(
            history
                .iter()
                .filter(|event| event["output"]["is_error"] == true)
                .count(),
            6
        );
    });
}

#[test]
fn code_rejects_invalid_arguments_and_unapproved_messages() {
    run_config(codemode_config(), async |fleet, _| {
        put_coder(fleet, &[]).await;
        let code = r#"
            const errors = await Promise.all([
                sleep(-1), sleep(0.5), sleep(Infinity), sleep(2**32), sleep("1"),
                agent.send(1), agent.edit(1, "text"), agent.send("😄".slice(0, 1)), agent.withdraw("bad"),
                agent.consumed(1), agent.consumed("01"), agent.consumed("340282366920938463463374607431768211456"),
            ].map(p => p.catch(e => e.name)));
            return [...errors, await agent.send("hi").catch(e => e.message),
                    await agent.consumed("1").catch(e => e.message)];
        "#;

        let outputs = run_code(fleet, &[code]).await;

        let errors: Value =
            serde_json::from_str(outputs[0]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(
            errors,
            json!([
                "RangeError",
                "RangeError",
                "RangeError",
                "RangeError",
                "RangeError",
                "TypeError",
                "TypeError",
                "TypeError",
                "Error",
                "TypeError",
                "Error",
                "Error",
                "this provider was not granted agents",
                "this provider was not granted agents",
            ])
        );
    });
}

#[test]
fn code_gets_a_fresh_compute_budget_after_a_long_sleep() {
    run_config(codemode_config(), async |fleet, _| {
        put_coder(fleet, &[]).await;
        let code = r#"
            for (let i = 0; i < 6000; i++) {
                await sleep(i === 3000 ? 1000 : 0);
            }
            return "done";
        "#;

        let outputs = run_code(fleet, &[code, "for (;;) await sleep(0)"]).await;

        assert_eq!(outputs[0]["content"][0]["text"], "done");
        assert_eq!(
            outputs[1]["content"][0]["text"],
            "The script computed for too long."
        );
    });
}

#[test]
fn code_gets_a_fresh_compute_budget_after_waiting_for_a_tool() {
    run_config(codemode_config(), async |fleet, _| {
        put_coder(fleet, &[]).await;
        let code = r"
            function compute() {
                for (let i = 0; i < 256; i++) search('echo', 0);
                return 'x'.repeat(1200000).length + 'y'.repeat(1200000).length;
            }
            const first = compute();
            await tools.execute({code: 'await sleep(1100)'});
            return first + compute();
        ";

        let outputs = run_code(fleet, &[code]).await;

        assert_eq!(outputs[0]["content"][0]["text"], "4800000");
    });
}

async fn enable_code_messages(fleet: &Fleet) {
    let provider = json!({
        "plugin": "codemode",
        "capabilities": { "blobs": true, "tool_access": true, "agents": true },
    });
    replace_provider(fleet, "codemode", &provider).await;
}

#[test]
fn code_can_change_its_own_pending_messages() {
    run_config(codemode_config(), async |fleet, _| {
        put_coder(fleet, &[]).await;
        enable_code_messages(fleet).await;
        let code = r#"
            const [a, b] = await Promise.all([agent.send("first"), agent.send("second")]);
            const results = await Promise.all([
                agent.edit(a, "changed"), agent.withdraw(b), agent.edit(b, "too late"), agent.withdraw(b),
            ]);
            return [a, a !== b, ...results];
        "#;

        let outputs = run_code(fleet, &[code]).await;
        let results: Value =
            serde_json::from_str(outputs[0]["content"][0]["text"].as_str().unwrap()).unwrap();
        let id = results[0].as_str().unwrap().parse::<u128>().unwrap();
        fleet.wait_for_turn_end(1.into(), id.into()).await.unwrap();
        let history = events(fleet, "1").await;

        assert_eq!(
            results,
            json!([id.to_string(), true, true, true, false, false])
        );
        assert_eq!(
            history[2],
            json!({
                "type": "input", "message_id": id.to_string(),
                "origin": { "type": "tool_call", "call_id": history[3]["call_id"] },
                "content": [{ "type": "text", "text": "changed" }],
            })
        );
    });
}

#[test]
fn foreground_consumption_rejects_even_with_a_concurrent_nested_withdrawal() {
    run_config(codemode_config(), async |fleet, _| {
        put_coder(fleet, &[]).await;
        enable_code_messages(fleet).await;
        let code = r#"
            const id = await agent.send("pending");
            const order = [];
            await Promise.all([
                agent.consumed(id).catch(error => order.push(error.message)),
                tools.execute({ code: `return await agent.withdraw(${JSON.stringify(id)})` })
                    .then(value => order.push(value)),
            ]);
            return [...order, await agent.consumed(id),
                    await agent.consumed("1").catch(e => e.message),
                    await agent.consumed("2").catch(e => e.message)];
        "#;

        let outputs = run_code(fleet, &[code]).await;
        let results: Value =
            serde_json::from_str(outputs[0]["content"][0]["text"].as_str().unwrap()).unwrap();

        assert_eq!(
            results,
            json!([
                "Cannot wait for pending input in a foreground call. Detach and let the agent finish its turn.",
                "true",
                false,
                "message access denied",
                "message access denied"
            ])
        );
    });
}

#[test]
fn interrupting_code_stops_the_wait_and_consumes_the_message() {
    run_config(codemode_config(), async |fleet, _| {
        put_coder(fleet, &[]).await;
        enable_code_messages(fleet).await;
        let code = r#"
            const id = await agent.send("tick");
            await Promise.all([agent.consumed(id), tools.execute({
                code: `return await agent.edit(${JSON.stringify(id)}, "waiting")`,
            })]);
        "#;
        let script = json!({ "tool_calls": [{ "tool": "execute", "input": {
            "code": code, "task": "watch", "background_after_ms": 60000,
        } }] });
        let agent = json!({ "id": "1", "role": "coder", "message": message(1, &script) });
        let (status, _) = call(fleet, "POST", "/agents", Some(&agent)).await;
        assert_eq!(status, StatusCode::CREATED);
        let mut revision = fleet_kit::Revision::default();
        let id = loop {
            let updates = fleet.updates(1.into(), revision).await.unwrap();
            revision = updates.revision;
            if let [fleet_kit::MessageRecord::Pending { message, .. }] = updates.messages.as_slice()
                && message.content == [ContentBlock::Text("waiting".into())]
            {
                break message.id;
            }
        };

        fleet
            .interrupt_agent("stop".into(), 1.into(), false, None)
            .await
            .unwrap();
        let turn = fleet.wait_for_turn_end(1.into(), 1.into()).await.unwrap();
        let end = fleet.wait_for_turn_end(1.into(), id).await.unwrap();
        let history = events(fleet, "1").await;

        assert_eq!(turn.payload, TurnEnd::Interrupted);
        assert_eq!(end, turn);
        assert_eq!(history[2]["message_id"], id.to_string());
        assert_eq!(history[2]["content"][0]["text"], "waiting");
        assert_eq!(
            history[3]["output"]["content"][0]["text"],
            "The script was interrupted."
        );
    });
}

#[test]
fn nested_code_cannot_detach_or_wait_for_its_driving_call() {
    run_config(codemode_config(), async |fleet, _| {
        put_coder(fleet, &[]).await;
        enable_code_messages(fleet).await;
        let code = r#"
            return await tools.execute({ task: "nested", background_after_ms: 0, code: `
                const id = await agent.send("pending");
                return [await agent.consumed(id).catch(e => e.message),
                        await agent.withdraw(id),
                        await tools.tasks.wait({tasks: ["nested"]}).catch(e => e.message),
                        await tools.tasks.cancel({tasks: ["nested"]}).catch(e => e.message)];
            ` });
        "#;

        let outputs = run_code(fleet, &[code]).await;
        let results: Value =
            serde_json::from_str(outputs[0]["content"][0]["text"].as_str().unwrap()).unwrap();

        assert!(results[0].as_str().unwrap().contains("foreground"));
        assert_eq!(results[1], true);
        assert_eq!(
            results[2],
            "Waiting for these tasks would create a dependency cycle. Let the agent finish its turn instead."
        );
        assert_eq!(results[3], "A call cannot cancel itself.");
    });
}

#[test]
fn same_response_tasks_can_escape_any_but_not_a_mutual_wait() {
    run_config(codemode_config(), async |fleet, _| {
        put_coder(fleet, &[]).await;
        let task = |name: &str, code: &str| {
            json!({ "tool": "execute", "input": {
                "task": name, "background_after_ms": 60000, "code": code,
            } })
        };
        let script = json!({ "steps": [
            { "tool_calls": [
                task("a", "return await tools.tasks.wait({tasks: ['a', 'b'], until: 'any'})"),
                task("b", "return 'done'"),
            ] },
            { "tool_calls": [
                task("c", "return await tools.tasks.wait({tasks: ['d']})"),
                task("d", "return await tools.tasks.wait({tasks: ['c']})"),
            ] },
            { "text": "Done." },
        ] });

        start(fleet, "coder", &script).await;
        let history = events(fleet, "1").await;

        assert_eq!(
            history[3]["output"]["content"][0]["text"],
            "Finished: b.\nStill running: a."
        );
        assert_eq!(history[5]["output"]["is_error"], true);
        assert!(
            history[5]["output"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("dependency cycle")
        );
        assert_eq!(history[6]["output"]["is_error"], false);
    });
}

/// Collects tool results from agent 1, including calls that outlive their turn.
async fn code_results(fleet: &Fleet, count: usize) -> Vec<ToolOutput> {
    let mut results = Vec::new();
    let mut revision = fleet_kit::Revision::default();
    while results.len() < count {
        let updates = fleet.updates(1.into(), revision).await.unwrap();
        revision = updates.revision;
        for record in updates.events {
            if let fleet_kit::EventRecord::Settled(event) = record
                && let fleet_core::EventPayload::ToolResult(result) = event.payload
            {
                results.push(result.output);
            }
        }
    }
    results
}

#[test]
fn foreground_wait_releases_a_chain_of_background_tasks_waiting_for_input() {
    run_config(codemode_config(), async |fleet, _| {
        put_coder(fleet, &[]).await;
        enable_code_messages(fleet).await;
        let script = json!({ "steps": [
            { "tool_calls": [
                { "tool": "tasks__wait", "input": { "tasks": ["a"] } },
                { "tool": "execute", "input": {
                    "task": "a", "background_after_ms": 30,
                    "code": "return await tools.tasks.wait({tasks: ['b']})",
                } },
                { "tool": "execute", "input": {
                    "task": "b", "background_after_ms": 0,
                    "code": "return await agent.consumed(await agent.send('tick'))",
                } },
            ] },
            { "text": "Ready." },
        ] });

        start(fleet, "coder", &script).await;
        let results = code_results(fleet, 3).await;

        assert!(results[0].is_error);
        core::assert_matches!(
            &results[0].content[0],
            ContentBlock::Text(message) if message.contains("dependency cycle")
        );
        assert_eq!(json_text(&results[1]), true);
        assert_eq!(
            results[2].content,
            [ContentBlock::Text("Finished: b.".into())]
        );
    });
}

#[test]
fn background_code_waits_for_queued_input() {
    for delay in [0, 50] {
        run_config(codemode_config(), async |fleet, _| {
            put_coder(fleet, &[]).await;
            enable_code_messages(fleet).await;
            let code = r#"
                const id = await agent.send("tick");
                return [await agent.consumed(id), await agent.consumed(id)];
            "#;
            let script = json!({ "steps": [
                { "tool_calls": [{ "tool": "execute", "input": {
                    "code": code, "task": "watch", "background_after_ms": delay,
                } }] },
                { "text": "Ready." },
            ] });

            start(fleet, "coder", &script).await;
            let results = code_results(fleet, 1).await;

            assert_eq!(json_text(&results[0]), json!([true, true]));
            let history = events(fleet, "1").await;
            assert_eq!(history[5]["type"], "input");
            assert_eq!(history[5]["content"][0]["text"], "tick");
        });
    }
}

/// Runs a script until calling the unapproved registry provider stalls the agent.
async fn stall_code(fleet: &Fleet, script: &Value) {
    let (status, _) = put_provider(fleet, "guarded", None, &json!({ "plugin": "registry" })).await;
    assert_eq!(status, StatusCode::CREATED);
    put_coder(fleet, &[("providers", "guarded:list_providers")]).await;
    enable_code_messages(fleet).await;
    let agent = json!({ "id": "1", "role": "coder", "message": message(1, script) });
    let (status, _) = call(fleet, "POST", "/agents", Some(&agent)).await;
    assert_eq!(status, StatusCode::CREATED);
    loop {
        let (_, activity) = call(fleet, "GET", "/agents/1/activity", None).await;
        if !activity["stalled"].is_null() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[test]
fn code_replays_completed_consumption_and_restarts_pending_waits() {
    run_config(codemode_config(), async |fleet, _| {
        let code = r#"
            const id = await agent.send("once");
            const [done] = await Promise.all([agent.consumed(id), agent.withdraw(id)]);
            const next = await agent.send("pending");
            const [, retried] = await Promise.all([
                tools.providers({}), agent.consumed(next).catch(e => e.message),
            ]);
            return [done, retried];
        "#;
        let script = json!({ "tool_calls": [{ "tool": "execute", "input": {
            "code": code, "task": "watch", "background_after_ms": 60000,
        } }] });
        stall_code(fleet, &script).await;
        let approved = json!({ "plugin": "registry", "capabilities": { "registry": "read" } });
        replace_provider(fleet, "guarded", &approved).await;
        let revoked =
            json!({ "plugin": "codemode", "capabilities": { "blobs": true, "tool_access": true } });
        replace_provider(fleet, "codemode", &revoked).await;

        let (status, _) = call(fleet, "POST", "/agents/1/resumes", Some(&json!({}))).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        fleet.wait_for_turn_end(1.into(), 1.into()).await.unwrap();
        let history = events(fleet, "1").await;

        assert_eq!(history[2]["content"][0]["text"], "pending");
        assert_eq!(
            history[3]["output"]["content"][0]["text"],
            r#"[false,"this provider was not granted agents"]"#
        );
    });
}

#[test]
fn code_stops_if_a_retry_would_send_a_different_message() {
    run_config(codemode_config(), async |fleet, _| {
        let code = r#"
            await agent.send(tools.providers ? "first" : "changed");
            await tools.providers({});
        "#;
        let script = json!({ "tool_calls": [{ "tool": "execute", "input": { "code": code } }] });
        stall_code(fleet, &script).await;
        let (_, current) = call(fleet, "GET", "/roles/coder", None).await;
        let role = json!({
            "model": { "name": "sandbox:scripted" },
            "tools": { "execute": { "name": "codemode:execute" } },
        });
        let (status, _) = put(fleet, "/roles/coder", current["version"].as_str(), &role).await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        let (status, _) = call(fleet, "POST", "/agents/1/resumes", Some(&json!({}))).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        fleet.wait_for_turn_end(1.into(), 1.into()).await.unwrap();
        let history = events(fleet, "1").await;

        assert_eq!(history[2]["content"][0]["text"], "first");
        assert_eq!(history[3]["output"]["is_error"], true);
        assert_eq!(
            history[3]["output"]["content"][0]["text"],
            "The run could not be resumed because its calls changed. Some calls may already have taken effect."
        );
    });
}

#[test]
fn code_replays_deadlines_and_messages_after_a_stall() {
    run_config(codemode_config(), async |fleet, _| {
        let code = r#"
            const id = await agent.send("only once");
            await Promise.all([tools.providers({}), sleep(3000), sleep(2000)]);
            return id;
        "#;
        let script = json!({
            "steps": [
                { "tool_calls": [{ "tool": "execute", "input": {
                    "code": code, "task": "report", "background_after_ms": 2000,
                } }] },
                { "tool_calls": [{ "tool": "tasks__wait", "input": { "tasks": ["report"] } }] },
                { "text": "Done." },
            ],
        });
        stall_code(fleet, &script).await;
        let approved = json!({ "plugin": "registry", "capabilities": { "registry": "read" } });
        replace_provider(fleet, "guarded", &approved).await;
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert_eq!(events(fleet, "1").await.len(), 2);

        let (status, _) = call(fleet, "POST", "/agents/1/resumes", Some(&json!({}))).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        tokio::time::timeout(
            Duration::from_secs(2),
            fleet.wait_for_turn_end(1.into(), 1.into()),
        )
        .await
        .unwrap()
        .unwrap();
        let history = events(fleet, "1").await;
        assert_eq!(history[2]["type"], "tool_call_detached");
        let [input, result] = history
            .array_windows()
            .find(|[_, event]| {
                event["type"] == "tool_result" && event["call_id"] == history[2]["call_id"]
            })
            .unwrap();
        assert_eq!(input["type"], "input");
        assert_eq!(input["message_id"], result["output"]["content"][0]["text"]);
        assert_eq!(
            history
                .iter()
                .filter(|event| event["type"] == "input")
                .count(),
            2
        );
    });
}

#[test]
fn code_catches_failed_and_unknown_tools() {
    run_config(codemode_config(), async |fleet, _| {
        put_coder(
            fleet,
            &[
                ("echo", "fixture:echo"),
                ("wait", "tasks:wait"),
                ("read_role", "roles:read_role"),
                ("write_role", "roles:write_role"),
            ],
        )
        .await;
        let code = r#"
            const caught = [];
            try { await tools.wait({ tasks: [] }) } catch (error) { caught.push(error.message) }
            try { await tools.missing({}) } catch (error) { caught.push(error.name) }
            try { await tools.echo({ text: "😄".slice(0, 1) }) } catch (error) { caught.push(error.name) }
            const { role, version } = JSON.parse(await tools.read_role({ name: "coder" }));
            delete role.tools.echo;
            await tools.write_role({ role, version });
            try { await tools.echo({}) } catch (error) { caught.push(error.message) }
            return caught;
        "#;

        let outputs = run_code(fleet, &[code]).await;

        assert_eq!(
            outputs,
            [json!({
                "content": [{
                    "type": "text",
                    "text": "[\"Name at least one task.\",\"TypeError\",\"TypeError\",\"tool not found: echo\"]",
                }],
                "is_error": false,
            })]
        );
    });
}

#[test]
fn code_that_exceeds_a_limit_fails_without_trapping() {
    run_config(codemode_config(), async |fleet, _| {
        put_coder(fleet, &[]).await;
        let nested = |open: &str, close: &str| {
            format!("return {}1{}", open.repeat(10_000), close.repeat(10_000))
        };
        let deep = "let a = []; for (let i = 0; i < 1e5; i++) a = [a];";
        let codes = [
            "function f() { return f() + 1 } return f()".into(),
            "function f() { return [0].map(f) } return f()".into(),
            "let o = {}; for (let i = 0; i < 1e5; i++) o = { o }; return JSON.stringify(o)".into(),
            r#"return JSON.parse("[".repeat(1e5) + "]".repeat(1e5))"#.into(),
            nested("[", "]"),
            nested("(", ")"),
            format!("const {}a{} = 1", "[".repeat(10_000), "]".repeat(10_000)),
            r#"return new RegExp("(".repeat(1e5) + ")".repeat(1e5))"#.into(),
            r#"return /(a+)+$/.test("a".repeat(40) + "!")"#.into(),
            format!("{deep} return a.flat(Infinity)"),
            format!("{deep} return String(a)"),
            "let p = {}; for (let i = 0; i < 1e5; i++) p = new Proxy(p, {}); return Object.setPrototypeOf(p, null)".into(),
            "const a = []; for (;;) a.push(new Array(1e5).fill(1))".into(),
            r#"for (;;) console.log("x".repeat(1 << 10))"#.into(),
            "while (true) {}".into(),
            "return { toJSON() { for (;;) {} } }".into(),
            "return eval('1')".into(),
            "let v = []; for (let i=0;i<500;i++) v = [v]; return JSON.stringify(v)".into(),
            "let v = []; for (let i=0;i<500;i++) v = [v]; return v.flat(Infinity)".into(),
        ];

        let outputs = run_code(fleet, &codes.iter().map(String::as_str).collect::<Vec<_>>()).await;

        let overflow = "Uncaught RangeError: Maximum call stack size exceeded";
        let memory = "Uncaught InternalError: out of memory";
        let syntax = "Uncaught SyntaxError: nesting limit exceeded";
        let regex = "Uncaught SyntaxError: unsupported regular expression";
        let too_long = "The script computed for too long.";
        let errors = outputs
            .iter()
            .map(|output| {
                assert_eq!(output["is_error"], true, "{output}");
                let content = output["content"].as_array().unwrap();
                let text = content.last().unwrap()["text"].as_str().unwrap();
                text.lines()
                    .find(|line| line.starts_with("Uncaught") || line.starts_with("The "))
                    .unwrap()
            })
            .collect::<Vec<_>>();
        assert_eq!(
            errors,
            [
                overflow,
                overflow,
                memory,
                "Uncaught SyntaxError: recursion limit exceeded at line 1 column 128",
                syntax,
                syntax,
                syntax,
                regex,
                regex,
                memory,
                memory,
                "Uncaught ReferenceError: Proxy is not defined",
                memory,
                "Uncaught RangeError: The log is too long.",
                too_long,
                "The returned value cannot be converted to JSON: Uncaught TypeError: custom toJSON is not supported",
                "Uncaught SyntaxError: unexpected or unsupported token eval (line 1)",
                overflow,
                overflow,
            ]
        );
    });
}

#[test]
fn code_that_exceeds_the_tool_access_budget_fails() {
    let mut config = codemode_config();
    config.tool_access_budget_bytes = 1;
    run_config(config, async |fleet, _| {
        put_coder(fleet, &[("echo", "fixture:echo")]).await;

        let outputs = run_code(
            fleet,
            &["for (;;) await tools.echo({})", "await sleep(1000)"],
        )
        .await;

        assert!(outputs.iter().all(|output| output["is_error"] == true));
        for output in outputs {
            assert_eq!(
                output["content"][0]["text"],
                "The script needs more checkpoint space than a single run may keep. Split the work into smaller runs."
            );
        }
    });
}

#[test]
fn code_keeps_historical_receipts_in_the_budget() {
    let mut config = codemode_config();
    config.tool_access_budget_bytes = 16 * 1024;
    run_config(config, async |fleet, _| {
        put_coder(fleet, &[("echo", "fixture:echo")]).await;
        let code = "for (;;) await tools.echo({})";
        let outputs = run_code(fleet, &[code]).await;
        assert_eq!(outputs[0]["is_error"], true);
        assert_eq!(
            outputs[0]["content"][0]["text"],
            "The script's tool calls returned more data than a single run may keep. Split the work into smaller runs."
        );
    });
}

#[test]
fn code_cannot_read_the_clock_or_random_numbers() {
    run_config(codemode_config(), async |fleet, _| {
        put_coder(fleet, &[]).await;
        let code = "
            const errors = [];
            for (const read of [() => Date.now(), () => new Date(), () => Date(), Math.random]) {
                try { read() } catch (error) { errors.push(error.message) }
            }
            return [...errors, new Date(0).toISOString()];
        ";

        let outputs = run_code(fleet, &[code]).await;

        let time = "The current time is not available because a run must be reproducible.";
        let random = "Random numbers are not available because a run must be reproducible.";
        assert_eq!(
            serde_json::from_str::<Value>(outputs[0]["content"][0]["text"].as_str().unwrap())
                .unwrap(),
            json!([time, time, time, random, "1970-01-01T00:00:00.000Z"])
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
            (json!({ "websockets": ["wss://example.com"] }), "WebSockets"),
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
            .insert(plugin.parse().unwrap(), crate::PluginConfig::Local { path });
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
                    "databases": false,
                    "http": [],
                    "websockets": [],
                    "filesystem": [],
                    "process": false,
                    "workers": true,
                    "credentials": true,
                    "workspaces": [],
                    "roles": false,
                    "skills": false,
                    "agents": false,
                    "agent_tasks": false,
                    "tool_calls": false,
                    "tool_access": false,
                    "registry": false,
                },
                "version": sandbox["version"],
            })
        );
    });
}

#[test]
fn providers_list_their_tools_and_toolkits() {
    run_config(fixture_config(), async |fleet, registry| {
        let provider = json!({
            "plugin": "fixture",
            "config": {
                "tools": ["write", "read"],
                "toolkits": { "files": { "load": "read", "read": "read" }, "empty": {} },
            },
            "capabilities": { "workers": true },
        });
        let (status, _) = put_provider(fleet, "fixture", None, &provider).await;
        assert_eq!(status, StatusCode::CREATED);
        Tools::load(registry, &["fixture:read".into()], &[])
            .await
            .unwrap();

        let (status, tools) = call(fleet, "GET", "/providers/fixture/tools", None).await;
        let (_, agents) = call(fleet, "GET", "/providers/agents/tools", None).await;
        let (_, sandbox) = call(fleet, "GET", "/providers/sandbox/tools", None).await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            tools,
            json!({
                "tools": [
                    { "name": "read", "description": "Listed 1 times" },
                    { "name": "write", "description": "Listed 1 times" },
                ],
                "toolkits": [
                    { "name": "empty", "tools": {} },
                    { "name": "files", "tools": { "load": "read", "read": "read" } },
                ],
            })
        );
        let delegate = agents["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == "oneshot_agent")
            .unwrap();
        assert_eq!(delegate["title"], "Delegate to agent");
        assert_eq!(sandbox, json!({ "tools": [], "toolkits": [] }));
    });
}

#[test]
fn provider_tools_report_missing_and_failing_providers() {
    run_config(fixture_config(), async |fleet, _| {
        let provider = json!({
            "plugin": "fixture",
            "config": { "tools": ["read"], "fail_after": 0 },
            "capabilities": { "workers": true },
        });
        let (status, _) = put_provider(fleet, "failing", None, &provider).await;
        assert_eq!(status, StatusCode::CREATED);

        let (status, failing) = call(fleet, "GET", "/providers/failing/tools", None).await;
        let (missing, unknown) = call(fleet, "GET", "/providers/missing/tools", None).await;
        let (invalid, name) = call(fleet, "GET", "/providers/a.b/tools", None).await;

        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(
            failing,
            json!({
                "error": {
                    "code": "provider_failed",
                    "message": "could not list the tools of provider failing\n  caused by: fixture list failure",
                },
            })
        );
        assert_eq!(missing, StatusCode::NOT_FOUND);
        assert_eq!(unknown["error"]["code"], "provider_not_found");
        assert_eq!(invalid, StatusCode::NOT_FOUND);
        assert_eq!(name["error"]["code"], "provider_not_found");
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
                "Invalid provider name: name \"extra.json\" must have 1 to 64 ASCII letters, digits, - or _",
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
            let (status, body) = call(&fleet, "GET", "/providers/missing/tools", None).await;
            assert_eq!(status, StatusCode::BAD_GATEWAY);
            assert_eq!(
                body["error"]["message"],
                "provider missing is not loaded: unknown plugin missing"
            );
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
            .insert(name.parse().unwrap(), crate::PluginConfig::Local { path });
    }

    run_config(config, async |fleet, _| {
        let (status, plugins) = call(fleet, "GET", "/plugins", None).await;

        assert_eq!(status, StatusCode::OK);
        let plugins = plugins.as_array().unwrap();
        let names: Vec<_> = plugins.iter().map(|plugin| &plugin["name"]).collect();
        assert_eq!(
            names,
            [
                "agents", "empty", "fixture", "missing", "registry", "roles", "sandbox", "skills",
                "tasks", "tools"
            ]
        );
        assert_eq!(
            plugins[1],
            json!({ "name": "empty", "source": "bundled", "status": "loaded", "imports": [] })
        );
        assert_eq!(
            plugins[2],
            json!({
                "name": "fixture",
                "source": "bundled",
                "status": "loaded",
                "imports": worker_imports(),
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
        for plugin in [0, 4, 5, 6, 7, 8] {
            assert_eq!(plugins[plugin]["schema"]["type"], "object");
        }
    });
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn credential_changes_drop_tool_lists() {
    run_config(fixture_config(), async |fleet, registry| {
        let provider = json!({
            "plugin": "fixture",
            "config": { "tools": ["read"], "account": true },
            "capabilities": { "workers": true },
        });
        let (status, _) = put_provider(fleet, "fixture", None, &provider).await;
        assert_eq!(status, StatusCode::CREATED);
        let listed = async || {
            let (tools, _) = Tools::load(registry, &["fixture:read".into()], &[])
                .await
                .unwrap();
            let [tool] = tools.as_slice() else {
                panic!("expected one tool");
            };
            tool.description.clone().unwrap()
        };

        let first = listed().await;
        let reused = listed().await;
        sign_in(fleet, "fixture:account").await;
        let signed_in = listed().await;
        let path = "/connections/fixture:account/credential";
        let (status, _) = call(fleet, "DELETE", path, None).await;
        let signed_out = listed().await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            [first, reused, signed_in, signed_out],
            [
                "Listed 1 times",
                "Listed 1 times",
                "Listed 2 times",
                "Listed 3 times",
            ]
        );
    });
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
        let request = json!({ "plugin": "fixture", "config": { "requirements": "registry" } });
        let (status, body) = call(fleet, "POST", "/provider-previews", Some(&request)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["requirements"]["registry"], "read");
        let request = json!({ "plugin": "fixture", "config": { "requirements": "websockets" } });
        let (status, body) = call(fleet, "POST", "/provider-previews", Some(&request)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body["requirements"]["websockets"],
            json!(["wss://example.com"])
        );
        let request = json!({ "plugin": "roles", "config": { "write": [] } });
        let (status, body) = call(fleet, "POST", "/provider-previews", Some(&request)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            json!({
                "requirements": {
                    "blobs": false,
                    "databases": false,
                    "http": [],
                    "websockets": [],
                    "filesystem": [],
                    "process": false,
                    "workers": false,
                    "credentials": false,
                    "workspace": false,
                    "workspaces": false,
                    "roles": "read",
                    "skills": false,
                    "agents": false,
                    "agent_tasks": false,
                    "tool_calls": false,
                    "tool_access": false,
                    "registry": false,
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
            (
                json!({ "plugin": "fixture", "config": { "requirements": "invalid-websockets" } }),
                "plugin fixture returned invalid requirements: invalid WebSocket origin",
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
    config.plugins.insert(
        "empty".parse().unwrap(),
        crate::PluginConfig::Local { path },
    );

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
                    .0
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
        .insert("copy".parse().unwrap(), crate::PluginConfig::Local { path });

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
                .0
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
                .0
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

            let spin = json!({ "plugin": "fixture", "config": { "requirements": "spin" } });
            let (status, body) = advancing(put_provider(&fleet, "spin", None, &spin)).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(
                body["error"]["message"],
                "Could not load provider: plugin fixture did not describe its requirements within 10 seconds"
            );
            assert!(provider(&fleet, "spin").await.is_none());
            let fixture = json!({ "plugin": "fixture" });
            let (status, _) = put_provider(&fleet, "fixture", None, &fixture).await;
            assert_eq!(status, StatusCode::CREATED);
            providers.shutdown().await;
        });
}

/// Advances paused time until a call finishes, also while a plugin computes without awaiting.
async fn advancing<T>(call: impl Future<Output = T>) -> T {
    let advance = async {
        loop {
            tokio::time::advance(crate::plugins::DESCRIBE_TIMEOUT).await;
        }
    };
    match future::select(Box::pin(call), pin!(advance)).await {
        future::Either::Left((output, _)) => output,
        future::Either::Right(((), _)) => unreachable!(),
    }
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
        capabilities.as_object_mut().unwrap().remove("workspace");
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

#[test]
fn plugins_from_urls_are_rejected_in_the_sandbox() {
    run(async |fleet| {
        let url = "https://example.com/plugin.wasm";
        let preview = json!({ "url": url });
        let (status, body) = call(fleet, "POST", "/plugin-previews", Some(&preview)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body["error"]["message"],
            "Could not preview plugin: plugins from a remote URL are not allowed in the sandbox"
        );
        let installed = json!({ "url": url, "sha256": "a".repeat(64) });
        let (status, body) = put_plugin(fleet, "custom", None, &installed).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body["error"]["message"],
            "Could not install plugin: plugins from a remote URL are not allowed in the sandbox"
        );

        let roles = plugin(fleet, "roles").await.unwrap();
        assert_eq!(roles["source"], "bundled");
        assert_eq!(roles["imports"], roles_imports());
        assert!(plugin(fleet, "custom").await.is_none());
    });
}

#[test]
fn installed_plugins_load_from_the_cache_or_their_url() {
    let directory = temporary_directory();
    let roles = component("fleet_plugin_roles");
    let cached = directory.join(format!("cache/{}.wasm", sha256(&roles)));
    runtime().block_on(async {
        let files = served(&[("/roles.wasm", &roles)]);
        let url = format!("{}/roles.wasm", serve(&files).await);
        let loads = async |fleet: &Fleet, registry: &WasmRegistry| {
            assert_eq!(plugin(fleet, "custom").await.unwrap()["status"], "loaded");
            assert!(!list_roles(registry, "work").await.unwrap().is_error);
        };

        run_installed(config(json!({})), &directory, async |fleet, registry| {
            let plugin = json!({ "url": url, "sha256": sha256(&roles) });
            let (status, _) = put_plugin(fleet, "custom", None, &plugin).await;
            assert_eq!(status, StatusCode::CREATED);
            let provider = json!({ "plugin": "custom", "capabilities": { "roles": true } });
            let (status, _) = put_provider(fleet, "work", None, &provider).await;
            assert_eq!(status, StatusCode::CREATED);
            loads(fleet, registry).await;
        })
        .await;
        assert_eq!(fs::read(&cached).unwrap(), roles);

        files.lock().unwrap().clear();
        run_installed(config(json!({})), &directory, loads).await;

        fs::remove_file(&cached).unwrap();
        files
            .lock()
            .unwrap()
            .insert("/roles.wasm".into(), roles.clone());
        run_installed(config(json!({})), &directory, loads).await;
        assert_eq!(fs::read(&cached).unwrap(), roles);
    });
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn installed_plugins_that_cannot_load_are_reported() {
    let directory = temporary_directory();
    let [roles, tasks, tools] = [
        "fleet_plugin_roles",
        "fleet_plugin_tasks",
        "fleet_plugin_tools",
    ]
    .map(component);
    let invalid = b"not a component";
    fs::write(
        directory.join(format!("cache/{}.wasm", sha256(invalid))),
        invalid,
    )
    .unwrap();
    runtime().block_on(async {
        let files = served(&[("/moved.wasm", &roles), ("/roles.wasm", &roles)]);
        let origin = serve(&files).await;
        let store = ProviderStore::open(&directory.join("data/providers")).unwrap();
        for (name, url, bytes) in [
            ("moved", format!("{origin}/moved.wasm"), &*tools),
            (
                "unreachable",
                "http://127.0.0.1:1/plugin.wasm".into(),
                &tasks,
            ),
            ("invalid", format!("{origin}/invalid.wasm"), invalid),
            ("roles", format!("{origin}/roles.wasm"), &roles),
        ] {
            let plugin = PinnedPlugin {
                url,
                sha256: sha256(bytes),
            };
            store
                .put_plugin(name.into(), plugin, None, BTreeMap::new())
                .await
                .unwrap();
        }
        for (name, plugin) in [("work", "unreachable"), ("elsewhere", "roles")] {
            let provider = serde_json::from_value(json!({ "plugin": plugin })).unwrap();
            store.put(name.into(), provider, None).await.unwrap();
        }
        drop(store);

        run_installed(config(json!({})), &directory, async |fleet, _| {
            let (_, plugins) = call(fleet, "GET", "/plugins", None).await;
            let installed: BTreeMap<_, _> = plugins
                .as_array()
                .unwrap()
                .iter()
                .filter(|plugin| plugin["source"] == "installed")
                .map(|plugin| (plugin["name"].as_str().unwrap(), plugin))
                .collect();
            let error = |name: &str| {
                let plugin = installed[name];
                assert_eq!(plugin["status"], "failed");
                assert_eq!(plugin.get("imports"), None);
                plugin["error"].as_str().unwrap()
            };
            assert_eq!(installed.len(), 4);
            assert!(error("invalid").contains("failed to parse WebAssembly module"));
            assert_eq!(
                error("moved"),
                format!(
                    "the component from {origin}/moved.wasm has SHA-256 {}, not {}",
                    sha256(&roles),
                    sha256(&tools),
                )
            );
            assert_eq!(
                error("roles"),
                "shadowed by a bundled plugin of the same name"
            );
            assert!(error("unreachable").starts_with("error sending request"));

            let work = provider(fleet, "work").await.unwrap();
            assert_eq!(work["status"], "failed");
            assert_eq!(
                work["error"],
                format!(
                    "plugin unreachable could not be loaded: {}",
                    error("unreachable")
                )
            );
            let elsewhere = provider(fleet, "elsewhere").await.unwrap();
            assert_eq!(elsewhere["status"], "loaded");
            let version = &installed["roles"]["version"];
            let (status, _) = delete(fleet, "/plugins/roles", version).await;
            assert_eq!(status, StatusCode::NO_CONTENT);
            assert_eq!(plugin(fleet, "roles").await.unwrap()["source"], "bundled");
        })
        .await;
    });
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn unreadable_records_are_reported_and_can_be_replaced_or_deleted() {
    let directory = temporary_directory();
    let roles = component("fleet_plugin_roles");
    runtime().block_on(async {
        let files = served(&[("/roles.wasm", &roles)]);
        let plugin_body = json!({
            "url": format!("{}/roles.wasm", serve(&files).await),
            "sha256": sha256(&roles),
        });
        let sandbox = json!({ "plugin": "sandbox", "capabilities": { "credentials": true } });
        run_installed(config(json!({})), &directory, async |fleet, _| {
            for name in ["custom", "spare"] {
                let (status, _) = put_plugin(fleet, name, None, &plugin_body).await;
                assert_eq!(status, StatusCode::CREATED);
            }
            for (name, provider) in [
                ("old", json!({ "plugin": "roles" })),
                ("gone", sandbox.clone()),
                ("user", json!({ "plugin": "custom" })),
            ] {
                let (status, _) = put_provider(fleet, name, None, &provider).await;
                assert_eq!(status, StatusCode::CREATED);
            }
            sign_in(fleet, "gone:account").await;
        })
        .await;
        for (table, name) in [
            ("providers", "old"),
            ("providers", "gone"),
            ("plugins", "custom"),
            ("plugins", "spare"),
        ] {
            invalidate(&directory, table, name);
        }

        run_installed(config(json!({})), &directory, async |fleet, _| {
            let invalid = "the stored record is not valid for this version of Fleet";
            let mut versions = BTreeMap::new();
            for name in ["old", "gone"] {
                let provider = provider(fleet, name).await.unwrap();
                let version = provider["version"].clone();
                assert_eq!(
                    provider,
                    json!({ "name": name, "status": "failed", "error": invalid, "version": version })
                );
                versions.insert(name, version);
            }
            for name in ["custom", "spare"] {
                let plugin = plugin(fleet, name).await.unwrap();
                let version = plugin["version"].clone();
                assert_eq!(
                    plugin,
                    json!({
                        "name": name,
                        "source": "installed",
                        "status": "failed",
                        "error": invalid,
                        "version": version,
                    })
                );
                versions.insert(name, version);
            }
            let user = provider(fleet, "user").await.unwrap();
            assert_eq!(user["status"], "failed");
            assert_eq!(
                user["error"],
                format!("plugin custom could not be loaded: {invalid}")
            );

            let (status, _) =
                put_provider(fleet, "old", versions["old"].as_str(), &json!({ "plugin": "roles" }))
                    .await;
            assert_eq!(status, StatusCode::NO_CONTENT);
            assert_eq!(provider(fleet, "old").await.unwrap()["status"], "loaded");
            let (status, _) = delete(fleet, "/providers/gone", &versions["gone"]).await;
            assert_eq!(status, StatusCode::NO_CONTENT);
            assert_eq!(provider(fleet, "gone").await, None);
            let (status, _) = put_provider(fleet, "gone", None, &sandbox).await;
            assert_eq!(status, StatusCode::CREATED);
            assert_eq!(connected(fleet, "gone:account").await, Some(false));

            let version = versions["custom"].as_str();
            let (status, _) = put_plugin(fleet, "custom", version, &plugin_body).await;
            assert_eq!(status, StatusCode::NO_CONTENT);
            assert_eq!(plugin(fleet, "custom").await.unwrap()["status"], "loaded");
            assert_eq!(provider(fleet, "user").await.unwrap()["status"], "loaded");
            let (status, _) = delete(fleet, "/plugins/spare", &versions["spare"]).await;
            assert_eq!(status, StatusCode::NO_CONTENT);
            assert_eq!(plugin(fleet, "spare").await, None);
        })
        .await;
    });
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn plugins_are_listed_with_their_source() {
    let directory = temporary_directory();
    let [roles, worker] = ["fleet_plugin_roles", "fleet_wasm_test_worker"].map(component);
    runtime().block_on(async {
        let files = served(&[("/roles.wasm", &roles), ("/worker.wasm", &worker)]);
        let origin = serve(&files).await;
        let remote = format!("{origin}/roles.wasm");
        let lock = json!({ "plugins": { "remote": { "url": remote, "sha256": sha256(&roles) } } });
        fs::write(directory.join("config/plugins.lock"), lock.to_string()).unwrap();
        let mut config = config(json!({}));
        config.plugins.insert(
            "remote".parse().unwrap(),
            crate::PluginConfig::Remote {
                url: remote.clone(),
            },
        );

        run_installed(config, &directory, async |fleet, _| {
            let installed =
                json!({ "url": format!("{origin}/worker.wasm"), "sha256": sha256(&worker) });
            let (status, _) = put_plugin(fleet, "custom", None, &installed).await;
            assert_eq!(status, StatusCode::CREATED);

            let mut local = plugin(fleet, "roles").await.unwrap();
            assert!(local.as_object_mut().unwrap().remove("schema").is_some());
            assert_eq!(
                local,
                json!({
                    "name": "roles",
                    "source": "bundled",
                    "status": "loaded",
                    "imports": roles_imports(),
                })
            );
            let mut remote_plugin = plugin(fleet, "remote").await.unwrap();
            assert!(
                remote_plugin
                    .as_object_mut()
                    .unwrap()
                    .remove("schema")
                    .is_some()
            );
            assert_eq!(
                remote_plugin,
                json!({
                    "name": "remote",
                    "source": "bundled",
                    "status": "loaded",
                    "url": remote,
                    "sha256": sha256(&roles),
                    "imports": roles_imports(),
                })
            );
            let custom = plugin(fleet, "custom").await.unwrap();
            assert_eq!(
                custom,
                json!({
                    "name": "custom",
                    "source": "installed",
                    "status": "loaded",
                    "url": installed["url"],
                    "sha256": sha256(&worker),
                    "version": custom["version"],
                    "imports": worker_imports(),
                    "schema": {
                        "type": "object",
                        "properties": {
                            "token": { "type": "string", "writeOnly": true },
                        },
                    },
                })
            );
        })
        .await;
    });
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn plugin_previews_describe_providers_without_changing_anything() {
    let directory = temporary_directory();
    let [roles, worker] = ["fleet_plugin_roles", "fleet_wasm_test_worker"].map(component);
    runtime().block_on(async {
        let files = served(&[("/roles.wasm", &roles), ("/worker.wasm", &worker), ("/invalid.wasm", b"not a component")]);
        let origin = serve(&files).await;

        run_installed(config(json!({})), &directory, async |fleet, _| {
            let installed = json!({ "url": format!("{origin}/worker.wasm"), "sha256": sha256(&worker) });
            let (status, _) = put_plugin(fleet, "custom", None, &installed).await;
            assert_eq!(status, StatusCode::CREATED);
            for (name, provider) in [
                ("plain", json!({ "plugin": "custom" })),
                ("secret", json!({ "plugin": "custom", "config": { "token": "secret" } })),
                ("elsewhere", json!({ "plugin": "roles" })),
            ] {
                let (status, _) = put_provider(fleet, name, None, &provider).await;
                assert_eq!(status, StatusCode::CREATED);
            }
            let plugins = call(fleet, "GET", "/plugins", None).await;
            let providers = call(fleet, "GET", "/providers", None).await;

            let url = format!("{origin}/roles.wasm");
            let (status, preview) =
                call(fleet, "POST", "/plugin-previews", Some(&json!({ "url": url }))).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(preview["sha256"], sha256(&roles));
            assert_eq!(preview["imports"], roles_imports());
            assert!(preview["schema"]["properties"]["write"].is_object());
            assert_eq!(preview.get("providers"), None);

            let request = json!({ "url": url, "name": "custom" });
            let (status, preview) = call(fleet, "POST", "/plugin-previews", Some(&request)).await;
            assert_eq!(status, StatusCode::OK);
            let requirements = |workers, credentials, roles: Value| {
                json!({
                    "blobs": false,
                    "databases": false,
                    "http": [],
                    "websockets": [],
                    "filesystem": [],
                    "process": false,
                    "workers": workers,
                    "credentials": credentials,
                    "workspace": false,
                    "workspaces": false,
                    "roles": roles,
                    "skills": false,
                    "agents": false,
                    "agent_tasks": false,
                    "tool_calls": false,
                    "tool_access": false,
                    "registry": false,
                })
            };
            assert_eq!(
                preview["providers"],
                json!([
                    {
                        "name": "plain",
                        "current": requirements(true, false, false.into()),
                        "proposed": requirements(false, false, true.into()),
                    },
                    {
                        "name": "secret",
                        "current": requirements(true, true, false.into()),
                        "error": "invalid provider config: unknown field `token`, expected `write` at line 1 column 8",
                    },
                ])
            );

            for (request, message) in [
                (
                    json!({ "url": format!("{origin}/missing.wasm") }),
                    format!("HTTP status client error (404 Not Found) for url ({origin}/missing.wasm)"),
                ),
                (
                    json!({ "url": "file:///etc/passwd" }),
                    r#""file:///etc/passwd" is not an HTTP or HTTPS URL or a valid oci:// reference"#.into(),
                ),
            ] {
                let (status, body) = call(fleet, "POST", "/plugin-previews", Some(&request)).await;
                assert_eq!(status, StatusCode::BAD_REQUEST);
                assert_eq!(
                    body["error"]["message"],
                    format!("Could not preview plugin: {message}")
                );
            }
            let invalid = json!({ "url": format!("{origin}/invalid.wasm") });
            let (status, body) = call(fleet, "POST", "/plugin-previews", Some(&invalid)).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            let message = body["error"]["message"].as_str().unwrap();
            assert!(message.starts_with("Could not preview plugin: "), "{message}");
            assert_eq!(call(fleet, "GET", "/plugins", None).await, plugins);
            assert_eq!(call(fleet, "GET", "/providers", None).await, providers);
        })
        .await;
    });
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn stored_providers_that_break_the_rules_still_load() {
    let directory = temporary_directory();
    let name = "a".repeat(65);
    runtime().block_on(async {
        let store = ProviderStore::open(&directory.join("data/providers")).unwrap();
        let stored = json!({ "plugin": "sandbox", "capabilities": { "credentials": true } });
        for name in [name.as_str(), "bad.name"] {
            let stored = serde_json::from_value(stored.clone()).unwrap();
            store.put(name.into(), stored, None).await.unwrap();
        }
        drop(store);

        run_installed(config(json!({})), &directory, async |fleet, _| {
            assert_eq!(provider(fleet, &name).await.unwrap()["status"], "loaded");
            let connection = format!("{name}:account");
            assert_eq!(connected(fleet, &connection).await, Some(false));
            let failed = provider(fleet, "bad.name").await.unwrap();
            assert_eq!(failed["status"], "failed");
            assert_eq!(failed["error"], "invalid provider namespace \"bad.name\"");
        })
        .await;
    });
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn plugins_are_installed_with_a_matching_hash() {
    let directory = temporary_directory();
    let [roles, worker] = ["fleet_plugin_roles", "fleet_wasm_test_worker"].map(component);
    runtime().block_on(async {
        let files = served(&[("/worker.wasm", &worker)]);
        let url = format!("{}/worker.wasm", serve(&files).await);
        let store = ProviderStore::open(&directory.join("data/providers")).unwrap();
        let orphan = serde_json::from_value(json!({ "plugin": "custom" })).unwrap();
        store.put("orphan".into(), orphan, None).await.unwrap();
        drop(store);

        run_installed(config(json!({})), &directory, async |fleet, _| {
            let plugin_body = json!({ "url": url, "sha256": sha256(&worker) });
            let (status, body) = call(fleet, "PUT", "/plugins/custom", Some(&plugin_body)).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(
                body["error"]["message"],
                "Use If-Match with the quoted plugin version, or If-None-Match: * to create"
            );
            for (name, plugin, message) in [
                (
                    "custom",
                    json!({ "url": url, "sha256": sha256(&roles) }),
                    format!(
                        "Could not install plugin: the component from {url} has SHA-256 {}, not {}",
                        sha256(&worker),
                        sha256(&roles)
                    ),
                ),
                (
                    "custom",
                    json!({ "url": "oci://", "sha256": sha256(&worker) }),
                    r#"Could not install plugin: "oci://" is not an HTTP or HTTPS URL or a valid oci:// reference"#.into(),
                ),
                (
                    "custom",
                    json!({ "url": url, "sha256": "ABC" }),
                    "Could not install plugin: sha256 must be 64 lowercase hexadecimal digits".into(),
                ),
                (
                    "roles",
                    plugin_body.clone(),
                    "Could not install plugin: plugin roles is bundled and cannot be changed through the API".into(),
                ),
                (
                    "custom",
                    json!({ "url": url, "sha256": sha256(&worker), "providers": { "missing": { "version": "1" } } }),
                    "Could not install plugin: unknown provider missing".into(),
                ),
                (
                    "custom.wasm",
                    plugin_body.clone(),
                    "Invalid plugin name: name \"custom.wasm\" must have 1 to 64 ASCII letters, digits, - or _".into(),
                ),
            ] {
                let (status, body) = put_plugin(fleet, name, None, &plugin).await;
                assert_eq!(status, StatusCode::BAD_REQUEST);
                assert_eq!(body["error"]["message"], message);
            }
            assert!(plugin(fleet, "custom").await.is_none());
            assert_eq!(plugin(fleet, "roles").await.unwrap()["source"], "bundled");
            let orphan = provider(fleet, "orphan").await.unwrap();
            assert_eq!(orphan["error"], "unknown plugin custom");

            let (status, _) = put_plugin(fleet, "custom", None, &plugin_body).await;
            assert_eq!(status, StatusCode::CREATED);
            let installed = plugin(fleet, "custom").await.unwrap();
            assert_eq!(installed["status"], "loaded");
            let adopted = provider(fleet, "orphan").await.unwrap();
            assert_eq!(adopted["status"], "loaded");
            assert_eq!(adopted["version"], orphan["version"]);
            assert_eq!(installed["sha256"], sha256(&worker));
            let (status, _) = put_plugin(fleet, "custom", None, &plugin_body).await;
            assert_eq!(status, StatusCode::CREATED);
            let (status, _) = put_plugin(fleet, "custom", Some("0"), &plugin_body).await;
            assert_eq!(status, StatusCode::NO_CONTENT);
            assert_eq!(plugin(fleet, "custom").await.unwrap(), installed);
            let moved = json!({ "url": format!("{url}?v=2"), "sha256": sha256(&worker) });
            let (status, _) = put_plugin(fleet, "custom", None, &moved).await;
            assert_eq!(status, StatusCode::PRECONDITION_FAILED);
        })
        .await;
    });
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn installs_can_replace_the_providers_waiting_for_them() {
    let directory = temporary_directory();
    let worker = component("fleet_wasm_test_worker");
    runtime().block_on(async {
        let files = served(&[("/worker.wasm", &worker)]);
        let url = format!("{}/worker.wasm", serve(&files).await);
        let store = ProviderStore::open(&directory.join("data/providers")).unwrap();
        let waiting = json!({ "plugin": "custom", "config": { "requirements": "invalid" } });
        let waiting = serde_json::from_value(waiting).unwrap();
        store.put("waiting".into(), waiting, None).await.unwrap();
        drop(store);

        run_installed(config(json!({})), &directory, async |fleet, _| {
            let body = json!({ "url": url, "sha256": sha256(&worker) });
            let (status, body) = put_plugin(fleet, "custom", None, &body).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(
                body["error"]["message"],
                "Could not install plugin: provider waiting could not be loaded: fixture rejects this config"
            );
            assert!(plugin(fleet, "custom").await.is_none());

            let version = provider(fleet, "waiting").await.unwrap()["version"].clone();
            let body = json!({
                "url": url,
                "sha256": sha256(&worker),
                "providers": { "waiting": { "version": version, "config": {} } },
            });
            let (status, _) = put_plugin(fleet, "custom", None, &body).await;
            assert_eq!(status, StatusCode::CREATED);
            let waiting = provider(fleet, "waiting").await.unwrap();
            assert_eq!(waiting["status"], "loaded");
            assert_eq!(waiting["config"], json!({}));
            assert_ne!(waiting["version"], version);
        })
        .await;
    });
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn provider_writes_do_not_wait_for_plugin_downloads() {
    let directory = temporary_directory();
    let roles = component("fleet_plugin_roles");
    runtime().block_on(async {
        let (url, mut requests) = serve_held(roles.clone()).await;

        run_installed(config(json!({})), &directory, async |fleet, _| {
            let plugin = json!({ "url": url, "sha256": sha256(&roles) });
            let install = put_plugin(fleet, "custom", None, &plugin);
            let write = async {
                let release = requests.recv().await.unwrap();
                let provider = json!({ "plugin": "roles", "capabilities": { "roles": true } });
                let write = put_provider(fleet, "work", None, &provider);
                let (status, _) = tokio::time::timeout(Duration::from_secs(10), write)
                    .await
                    .unwrap();
                assert_eq!(status, StatusCode::CREATED);
                release.send(()).unwrap();
            };
            let ((status, _), ()) = Box::pin(future::join(install, write)).await;
            assert_eq!(status, StatusCode::CREATED);
        })
        .await;
    });
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn upgrades_rebuild_providers_on_the_new_component() {
    let directory = temporary_directory();
    let [roles, worker] = ["fleet_plugin_roles", "fleet_wasm_test_worker"].map(component);
    runtime().block_on(async {
        let files = served(&[("/roles.wasm", &roles), ("/worker.wasm", &worker)]);
        let origin = serve(&files).await;

        run_installed(config(json!({})), &directory, async |fleet, registry| {
            let installed =
                json!({ "url": format!("{origin}/roles.wasm"), "sha256": sha256(&roles) });
            let (status, _) = put_plugin(fleet, "custom", None, &installed).await;
            assert_eq!(status, StatusCode::CREATED);
            for (name, provider) in [
                (
                    "work",
                    json!({ "plugin": "custom", "capabilities": { "roles": true } }),
                ),
                ("spare", json!({ "plugin": "custom" })),
                ("elsewhere", json!({ "plugin": "roles" })),
            ] {
                let (status, _) = put_provider(fleet, name, None, &provider).await;
                assert_eq!(status, StatusCode::CREATED);
            }
            let old = WasmRegistry::new();
            old.insert("work", registry.get("work").unwrap()).unwrap();
            let plugins = call(fleet, "GET", "/plugins", None).await;
            let providers = call(fleet, "GET", "/providers", None).await;
            let work_version = provider(fleet, "work").await.unwrap()["version"].clone();
            let spare_version = provider(fleet, "spare").await.unwrap()["version"].clone();
            let version = plugin(fleet, "custom").await.unwrap()["version"].clone();
            let upgrade = |providers: Value| {
                json!({
                    "url": format!("{origin}/worker.wasm"),
                    "sha256": sha256(&worker),
                    "providers": providers,
                })
            };

            for (providers, message) in [
                (
                    json!({ "work": { "version": work_version, "config": { "requirements": "invalid" } } }),
                    "provider work could not be loaded: fixture rejects this config",
                ),
                (
                    json!({ "missing": { "version": "1" } }),
                    "unknown provider missing",
                ),
                (
                    json!({ "elsewhere": { "version": "1" } }),
                    "provider elsewhere uses plugin roles",
                ),
            ] {
                let (status, body) =
                    put_plugin(fleet, "custom", version.as_str(), &upgrade(providers)).await;
                assert_eq!(status, StatusCode::BAD_REQUEST);
                assert_eq!(
                    body["error"]["message"],
                    format!("Could not upgrade plugin: {message}")
                );
            }
            let (status, _) = put_plugin(fleet, "custom", Some("0"), &upgrade(json!({}))).await;
            assert_eq!(status, StatusCode::PRECONDITION_FAILED);
            assert_eq!(call(fleet, "GET", "/plugins", None).await, plugins);
            assert_eq!(call(fleet, "GET", "/providers", None).await, providers);
            assert!(!list_roles(registry, "work").await.unwrap().is_error);

            let replaced = json!({
                "work": {
                    "version": work_version,
                    "config": { "token": "secret" },
                    "capabilities": { "workers": true },
                },
            });
            let (status, _) =
                put_plugin(fleet, "custom", version.as_str(), &upgrade(replaced)).await;
            assert_eq!(status, StatusCode::NO_CONTENT);

            let upgraded = plugin(fleet, "custom").await.unwrap();
            assert_eq!(upgraded["sha256"], sha256(&worker));
            assert_ne!(upgraded["version"], version);
            let work = provider(fleet, "work").await.unwrap();
            assert_eq!(work["status"], "loaded");
            assert_eq!(work["config"], json!({}));
            assert_eq!(work["capabilities"]["workers"], true);
            assert_ne!(work["version"], work_version);
            let stored = fleet.providers().unwrap().list();
            assert_eq!(
                Value::Object(stored["work"].0.stored.provider.as_ref().unwrap().config.clone()),
                json!({ "token": "secret" })
            );
            let spare = provider(fleet, "spare").await.unwrap();
            assert_eq!(spare["status"], "loaded");
            assert_eq!(spare["version"], spare_version);

            for name in ["work", "spare"] {
                let output = list_roles(registry, name).await.unwrap();
                let [ContentBlock::Text(text)] = output.content.as_slice() else {
                    panic!("expected text");
                };
                assert!(text.contains(r#""executed":"list_roles""#), "{text}");
            }
            assert!(!list_roles(&old, "work").await.unwrap().is_error);
        })
        .await;
    });
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn upgrades_keep_omitted_secrets_by_the_new_schema() {
    let directory = temporary_directory();
    let [roles, worker] = ["fleet_plugin_roles", "fleet_wasm_test_worker"].map(component);
    runtime().block_on(async {
        let files = served(&[("/roles.wasm", &roles), ("/worker.wasm", &worker)]);
        let origin = serve(&files).await;

        run_installed(config(json!({})), &directory, async |fleet, _| {
            let worker_url = format!("{origin}/worker.wasm");
            let worker_plugin = json!({ "url": worker_url, "sha256": sha256(&worker) });
            let (status, _) = put_plugin(fleet, "custom", None, &worker_plugin).await;
            assert_eq!(status, StatusCode::CREATED);
            let secret = json!({ "plugin": "custom", "config": { "token": "secret" } });
            let (status, _) = put_provider(fleet, "secret", None, &secret).await;
            assert_eq!(status, StatusCode::CREATED);
            let stored = || {
                let providers = fleet.providers().unwrap().list();
                Value::Object(
                    providers["secret"]
                        .0
                        .stored
                        .provider
                        .as_ref()
                        .unwrap()
                        .config
                        .clone(),
                )
            };
            let version = || async { plugin(fleet, "custom").await.unwrap()["version"].clone() };
            let secret_version = provider(fleet, "secret").await.unwrap()["version"].clone();
            let replace = |url: &str, bytes: &[u8], version: &Value, config: Value| {
                let providers = json!({ "secret": { "version": version, "config": config } });
                json!({ "url": url, "sha256": sha256(bytes), "providers": providers })
            };

            let installed = version().await;
            let kept = replace(&worker_url, &worker, &secret_version, json!({}));
            let (status, _) = put_plugin(fleet, "custom", installed.as_str(), &kept).await;
            assert_eq!(status, StatusCode::NO_CONTENT);
            assert_eq!(version().await, installed);
            assert_eq!(stored(), json!({ "token": "secret" }));
            for (label, status) in [
                ("a", StatusCode::NO_CONTENT),
                ("b", StatusCode::PRECONDITION_FAILED),
            ] {
                let labelled = replace(
                    &worker_url,
                    &worker,
                    &secret_version,
                    json!({ "label": label }),
                );
                let (actual, _) = put_plugin(fleet, "custom", installed.as_str(), &labelled).await;
                assert_eq!(actual, status);
            }
            assert_eq!(stored(), json!({ "token": "secret", "label": "a" }));

            let secret_version = provider(fleet, "secret").await.unwrap()["version"].clone();
            let upgrade = replace(
                &format!("{origin}/roles.wasm"),
                &roles,
                &secret_version,
                json!({}),
            );
            let (status, _) = put_plugin(fleet, "custom", version().await.as_str(), &upgrade).await;
            assert_eq!(status, StatusCode::NO_CONTENT);
            assert_eq!(stored(), json!({}));
            assert_eq!(provider(fleet, "secret").await.unwrap()["status"], "loaded");
        })
        .await;
    });
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn upgrade_replacements_need_their_provider_version() {
    let directory = temporary_directory();
    let [roles, worker] = ["fleet_plugin_roles", "fleet_wasm_test_worker"].map(component);
    runtime().block_on(async {
        let files = served(&[("/roles.wasm", &roles), ("/worker.wasm", &worker)]);
        let origin = serve(&files).await;

        run_installed(config(json!({})), &directory, async |fleet, _| {
            let installed =
                json!({ "url": format!("{origin}/roles.wasm"), "sha256": sha256(&roles) });
            let (status, _) = put_plugin(fleet, "custom", None, &installed).await;
            assert_eq!(status, StatusCode::CREATED);
            for name in ["work", "spare"] {
                let (status, _) =
                    put_provider(fleet, name, None, &json!({ "plugin": "custom" })).await;
                assert_eq!(status, StatusCode::CREATED);
            }
            let version = plugin(fleet, "custom").await.unwrap()["version"].clone();
            let work = provider(fleet, "work").await.unwrap()["version"].clone();
            let plugins = call(fleet, "GET", "/plugins", None).await;
            let providers = call(fleet, "GET", "/providers", None).await;
            let upgrade = |providers: Value| {
                json!({
                    "url": format!("{origin}/worker.wasm"),
                    "sha256": sha256(&worker),
                    "providers": providers,
                })
            };

            for (replacements, status, error) in [
                (
                    json!({ "spare": { "version": work }, "work": { "version": work } }),
                    StatusCode::PRECONDITION_FAILED,
                    json!({ "code": "precondition_failed", "message": "Provider spare changed" }),
                ),
                (
                    json!({ "work": { "config": { "label": "b" } } }),
                    StatusCode::BAD_REQUEST,
                    json!({
                        "code": "invalid_request",
                        "message": "missing field `version` at line 1 column 45",
                    }),
                ),
                (
                    json!({ "work": { "version": work, "config": null } }),
                    StatusCode::BAD_REQUEST,
                    json!({
                        "code": "invalid_request",
                        "message": "invalid type: null, expected a map at line 1 column 35",
                    }),
                ),
            ] {
                let (actual, body) =
                    put_plugin(fleet, "custom", version.as_str(), &upgrade(replacements)).await;
                assert_eq!(actual, status);
                assert_eq!(body["error"], error);
            }
            assert_eq!(call(fleet, "GET", "/plugins", None).await, plugins);
            assert_eq!(call(fleet, "GET", "/providers", None).await, providers);

            let replaced =
                upgrade(json!({ "work": { "version": work, "config": { "label": "b" } } }));
            let (status, _) = put_plugin(fleet, "custom", version.as_str(), &replaced).await;
            assert_eq!(status, StatusCode::NO_CONTENT);
            let upgraded = call(fleet, "GET", "/providers", None).await;
            assert_eq!(
                provider(fleet, "work").await.unwrap()["config"],
                json!({ "label": "b" })
            );
            let (status, _) = put_plugin(fleet, "custom", version.as_str(), &replaced).await;
            assert_eq!(status, StatusCode::NO_CONTENT);
            assert_eq!(call(fleet, "GET", "/providers", None).await, upgraded);
        })
        .await;
    });
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn upgrade_replacements_keep_what_they_omit() {
    let directory = temporary_directory();
    let worker = component("fleet_wasm_test_worker");
    runtime().block_on(async {
        let files = served(&[("/worker.wasm", &worker)]);
        let url = format!("{}/worker.wasm", serve(&files).await);

        run_installed(config(json!({})), &directory, async |fleet, _| {
            let installed = json!({ "url": url, "sha256": sha256(&worker) });
            let (status, _) = put_plugin(fleet, "custom", None, &installed).await;
            assert_eq!(status, StatusCode::CREATED);
            let secret = json!({
                "plugin": "custom",
                "config": { "token": "secret", "label": "a" },
                "capabilities": { "blobs": true },
            });
            let (status, _) = put_provider(fleet, "secret", None, &secret).await;
            assert_eq!(status, StatusCode::CREATED);
            let stored = || {
                let providers = fleet.providers().unwrap().list();
                Value::Object(
                    providers["secret"]
                        .0
                        .stored
                        .provider
                        .as_ref()
                        .unwrap()
                        .config
                        .clone(),
                )
            };
            let upgrade = async |mut replacement: Value| {
                let version = plugin(fleet, "custom").await.unwrap()["version"].clone();
                replacement["version"] =
                    provider(fleet, "secret").await.unwrap()["version"].clone();
                let mut upgrade = installed.clone();
                upgrade["providers"] = json!({ "secret": replacement });
                let (status, _) = put_plugin(fleet, "custom", version.as_str(), &upgrade).await;
                assert_eq!(status, StatusCode::NO_CONTENT);
                provider(fleet, "secret").await.unwrap()
            };

            let replaced = upgrade(json!({ "capabilities": { "workers": true } })).await;
            assert_eq!(stored(), json!({ "token": "secret", "label": "a" }));
            assert_eq!(replaced["capabilities"]["blobs"], false);
            assert_eq!(replaced["capabilities"]["workers"], true);

            let replaced = upgrade(json!({ "config": { "label": "b" } })).await;
            assert_eq!(stored(), json!({ "token": "secret", "label": "b" }));
            assert_eq!(replaced["capabilities"]["workers"], true);

            let unchanged = upgrade(json!({})).await;
            assert_eq!(unchanged, replaced);
            assert_eq!(stored(), json!({ "token": "secret", "label": "b" }));
        })
        .await;
    });
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn installed_plugins_are_deleted_once_unused() {
    let directory = temporary_directory();
    let roles = component("fleet_plugin_roles");
    runtime().block_on(async {
        let files = served(&[("/roles.wasm", &roles)]);
        let url = format!("{}/roles.wasm", serve(&files).await);

        run_installed(config(json!({})), &directory, async |fleet, _| {
            let installed = json!({ "url": url, "sha256": sha256(&roles) });
            let (status, _) = put_plugin(fleet, "custom", None, &installed).await;
            assert_eq!(status, StatusCode::CREATED);
            let (status, _) =
                put_provider(fleet, "work", None, &json!({ "plugin": "custom" })).await;
            assert_eq!(status, StatusCode::CREATED);
            let version = plugin(fleet, "custom").await.unwrap()["version"].clone();

            let (status, body) = delete(fleet, "/plugins/custom", &version).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(
                body["error"]["message"],
                "Could not delete plugin: plugin custom is used by providers work"
            );
            let work = provider(fleet, "work").await.unwrap();
            let (status, _) = delete(fleet, "/providers/work", &work["version"]).await;
            assert_eq!(status, StatusCode::NO_CONTENT);
            let (status, _) = delete(fleet, "/plugins/custom", &json!("0")).await;
            assert_eq!(status, StatusCode::PRECONDITION_FAILED);
            let (status, _) = delete(fleet, "/plugins/custom", &version).await;
            assert_eq!(status, StatusCode::NO_CONTENT);
            assert!(plugin(fleet, "custom").await.is_none());
            let (status, _) = delete(fleet, "/plugins/custom", &version).await;
            assert_eq!(status, StatusCode::PRECONDITION_FAILED);

            let (status, body) = delete(fleet, "/plugins/roles", &json!("1")).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(
                body["error"]["message"],
                "Could not delete plugin: plugin roles is bundled and cannot be changed through the API"
            );
        })
        .await;
    });
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn registry_tools_list_and_preview_as_the_api() {
    run_with(json!({}), async |fleet, registry| {
        for (tool, path) in [
            ("registry:list_plugins", "/plugins"),
            ("registry:list_providers", "/providers"),
        ] {
            let output = execute(registry, tool, false, json!({})).await.unwrap();
            let (_, listing) = call(fleet, "GET", path, None).await;
            assert_eq!(json_text(&output), listing);
        }
        for request in [
            json!({ "plugin": "roles", "config": { "write": [] } }),
            json!({ "plugin": "registry", "config": {} }),
        ] {
            let output = execute(
                registry,
                "registry:preview_provider",
                false,
                request.clone(),
            )
            .await
            .unwrap();
            let (_, preview) = call(fleet, "POST", "/provider-previews", Some(&request)).await;
            assert_eq!(json_text(&output), preview);
        }
        let request = json!({ "plugin": "registry", "config": {} });
        let (_, preview) = call(fleet, "POST", "/provider-previews", Some(&request)).await;
        assert_eq!(preview["requirements"]["registry"], true);
        assert_eq!(preview["requirements"]["roles"], false);
    });
}

#[test]
fn registry_tools_report_rejected_requests_with_the_api_message() {
    run_with(json!({}), async |fleet, registry| {
        let providers = call(fleet, "GET", "/providers", None).await;
        let url = "https://example.com/plugin.wasm";
        let provider = |name: &str, capabilities: Value| json!({ "name": name, "plugin": "roles", "config": {}, "capabilities": capabilities });
        for (tool, input, message) in [
            (
                "preview_provider",
                json!({ "plugin": "missing", "config": {} }),
                "Could not preview provider: unknown plugin missing",
            ),
            (
                "preview_plugin",
                json!({ "url": url }),
                "Could not preview plugin: plugins from a remote URL are not allowed in the sandbox",
            ),
            (
                "install_plugin",
                json!({ "name": "custom", "url": url, "sha256": "0".repeat(64) }),
                "Could not install plugin: plugins from a remote URL are not allowed in the sandbox",
            ),
            (
                "remove_plugin",
                json!({ "name": "roles", "version": "1" }),
                "Could not delete plugin: plugin roles is bundled and cannot be changed through the API",
            ),
            (
                "write_provider",
                provider("extra", json!({ "http": ["https://example.com"] })),
                "Could not load provider: provider extra uses HTTP, which the sandbox does not allow",
            ),
            (
                "write_provider",
                provider("extra", json!({ "registry": "write" })),
                "data did not match any variant of untagged enum RegistryCapability",
            ),
            (
                "write_provider",
                provider("extra.json", json!({})),
                "Invalid provider name: name \"extra.json\" must have 1 to 64 ASCII letters, digits, - or _",
            ),
        ] {
            let tool = format!("registry:{tool}");
            let output = execute(registry, &tool, false, input).await.unwrap();
            assert!(output.is_error, "{tool}");
            assert_eq!(text(&output), message);
        }
        assert_eq!(call(fleet, "GET", "/providers", None).await, providers);
    });
}

#[test]
fn registry_tools_write_providers_and_retry_safely() {
    run_with(json!({}), async |fleet, registry| {
        let write = |version: Option<&Value>, roles: Value| {
            let mut input = json!({
                "name": "extra",
                "plugin": "roles",
                "config": {},
                "capabilities": { "roles": roles },
            });
            if let Some(version) = version {
                input["version"] = version.clone();
            }
            input
        };
        let created = "Provider extra was created.";
        for is_retry in [false, true] {
            let input = write(None, json!("read"));
            let output = execute(registry, "registry:write_provider", is_retry, input)
                .await
                .unwrap();
            assert_eq!(text(&output), created);
        }
        let stored = provider(fleet, "extra").await.unwrap();
        assert_eq!(stored["capabilities"]["roles"], "read");
        for (version, message) in [
            (
                None,
                "Provider extra already exists. List providers to get its version.",
            ),
            (
                Some(json!("1")),
                "Provider extra changed or was deleted since it was listed. List providers again \
                 and reapply the changes.",
            ),
        ] {
            let input = write(version.as_ref(), json!(true));
            let output = execute(registry, "registry:write_provider", false, input)
                .await
                .unwrap();
            assert!(output.is_error);
            assert_eq!(text(&output), message);
        }
        assert_eq!(provider(fleet, "extra").await.unwrap(), stored);

        for is_retry in [false, true] {
            let input = write(Some(&stored["version"]), json!(true));
            let output = execute(registry, "registry:write_provider", is_retry, input)
                .await
                .unwrap();
            assert_eq!(text(&output), "Provider extra was replaced.");
        }
        let replaced = provider(fleet, "extra").await.unwrap();
        assert_ne!(replaced["version"], stored["version"]);
        assert_eq!(replaced["capabilities"]["roles"], true);

        let remove = |version: &Value| json!({ "name": "extra", "version": version });
        for (version, is_retry, message, is_error) in [
            (
                &stored["version"],
                false,
                "Provider extra changed since it was listed. List providers again before deleting it.",
                true,
            ),
            (
                &replaced["version"],
                false,
                "Provider extra was deleted.",
                false,
            ),
            (
                &replaced["version"],
                true,
                "Provider extra does not exist. An earlier attempt of this call may already have \
                 deleted it.",
                false,
            ),
            (
                &replaced["version"],
                false,
                "Provider extra does not exist.",
                true,
            ),
        ] {
            let output = execute(
                registry,
                "registry:remove_provider",
                is_retry,
                remove(version),
            )
            .await
            .unwrap();
            assert_eq!(text(&output), message);
            assert_eq!(output.is_error, is_error);
        }
        assert!(provider(fleet, "extra").await.is_none());
    });
}

#[test]
fn registry_tools_withhold_and_keep_secrets() {
    run_config(fixture_config(), async |fleet, registry| {
        let write = |config: Value, version: Option<&Value>| {
            let mut input = json!({
                "name": "secret",
                "plugin": "fixture",
                "config": config,
                "capabilities": {},
            });
            if let Some(version) = version {
                input["version"] = version.clone();
            }
            input
        };
        let input = write(json!({ "token": "secret" }), None);
        execute(registry, "registry:write_provider", false, input)
            .await
            .unwrap();
        let output = execute(registry, "registry:list_providers", false, json!({}))
            .await
            .unwrap();
        assert!(!text(&output).contains("\"token\""));
        let secret = provider(fleet, "secret").await.unwrap();
        assert_eq!(secret["config"], json!({}));

        let input = write(json!({}), Some(&secret["version"]));
        let output = execute(registry, "registry:write_provider", false, input)
            .await
            .unwrap();
        assert_eq!(text(&output), "Provider secret was replaced.");
        assert_eq!(provider(fleet, "secret").await.unwrap(), secret);
        let preview = json!({ "plugin": "fixture", "config": {}, "name": "secret" });
        let output = execute(registry, "registry:preview_provider", false, preview)
            .await
            .unwrap();
        assert_eq!(json_text(&output)["requirements"]["credentials"], true);
    });
}

#[test]
fn registry_access_follows_the_grant() {
    run_with(json!({}), async |fleet, registry| {
        for (name, capabilities) in [
            ("reader", json!({ "registry": "read" })),
            ("ungranted", json!({})),
        ] {
            let provider = json!({ "plugin": "registry", "capabilities": capabilities });
            let (status, _) = put_provider(fleet, name, None, &provider).await;
            assert_eq!(status, StatusCode::CREATED);
        }
        let preview = json!({ "plugin": "roles", "config": {} });
        let write = json!({ "name": "extra", "plugin": "roles", "config": {}, "capabilities": {} });
        let url = json!({ "url": "https://example.com/plugin.wasm" });
        for (tool, input) in [
            ("list_plugins", json!({})),
            ("list_providers", json!({})),
            ("preview_provider", preview.clone()),
            (
                "preview_provider",
                json!({ "plugin": "roles", "config": {}, "name": "roles" }),
            ),
        ] {
            let output = execute(registry, &format!("reader:{tool}"), false, input)
                .await
                .unwrap();
            assert!(!output.is_error, "{tool}");
        }
        for (provider, tool, input, message) in [
            (
                "reader",
                "preview_plugin",
                url,
                "failed to preview plugin: registry write access is required",
            ),
            (
                "reader",
                "write_provider",
                write,
                "failed to write provider: registry write access is required",
            ),
            (
                "ungranted",
                "preview_provider",
                preview,
                "failed to preview provider: this provider was not granted registry",
            ),
        ] {
            let tool = format!("{provider}:{tool}");
            let error = execute(registry, &tool, false, input).await.unwrap_err();
            assert_eq!(error.to_string(), message);
            assert_eq!(
                fleet_core::Error::<fleet_core::ToolsErrorKind>::recovery(&error),
                fleet_core::Recovery::Never
            );
        }
        assert!(provider(fleet, "extra").await.is_none());
    });
}

#[test]
fn tool_calls_replace_and_delete_their_own_provider() {
    run_with(json!({}), async |fleet, registry| {
        let stored = provider(fleet, "registry").await.unwrap();
        let input = json!({
            "name": "registry",
            "plugin": "registry",
            "config": {},
            "capabilities": { "registry": true, "blobs": true },
            "version": stored["version"],
        });
        let output = execute(registry, "registry:write_provider", false, input)
            .await
            .unwrap();
        assert_eq!(text(&output), "Provider registry was replaced.");
        let replaced = provider(fleet, "registry").await.unwrap();
        assert_eq!(replaced["capabilities"]["blobs"], true);

        let input = json!({ "name": "registry", "version": replaced["version"] });
        let output = execute(registry, "registry:remove_provider", false, input)
            .await
            .unwrap();
        assert_eq!(text(&output), "Provider registry was deleted.");
        assert!(provider(fleet, "registry").await.is_none());
        let error = execute(registry, "registry:list_providers", false, json!({}))
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "tool registry:list_providers was not found"
        );
    });
}

#[test]
fn registry_tool_writes_are_serialized_with_the_api() {
    run_with(json!({}), async |fleet, registry| {
        let input = json!({
            "name": "extra",
            "plugin": "roles",
            "config": {},
            "capabilities": { "roles": true },
        });
        let api = json!({ "plugin": "roles", "capabilities": { "roles": "read" } });

        let (output, (status, _)) = future::join(
            execute(registry, "registry:write_provider", false, input),
            put_provider(fleet, "extra", None, &api),
        )
        .await;

        let output = output.unwrap();
        let roles = &provider(fleet, "extra").await.unwrap()["capabilities"]["roles"];
        if output.is_error {
            assert_eq!(status, StatusCode::CREATED);
            assert_eq!(
                text(&output),
                "Provider extra already exists. List providers to get its version."
            );
            assert_eq!(roles, "read");
        } else {
            assert_eq!(status, StatusCode::PRECONDITION_FAILED);
            assert_eq!(roles, true);
        }
    });
}

#[test]
fn registry_tools_install_and_remove_plugins() {
    let directory = temporary_directory();
    let roles = component("fleet_plugin_roles");
    runtime().block_on(async {
        let files = served(&[("/roles.wasm", &roles)]);
        let url = format!("{}/roles.wasm", serve(&files).await);

        run_installed(config(json!({})), &directory, async |fleet, registry| {
            let admin = json!({ "plugin": "registry", "capabilities": { "registry": true } });
            let (status, _) = put_provider(fleet, "admin", None, &admin).await;
            assert_eq!(status, StatusCode::CREATED);
            let output = execute(
                registry,
                "admin:preview_plugin",
                false,
                json!({ "url": url }),
            )
            .await
            .unwrap();
            let preview = json_text(&output);
            assert_eq!(preview["sha256"], sha256(&roles));
            assert_eq!(preview["imports"], roles_imports());

            let install = json!({ "name": "custom", "url": url, "sha256": sha256(&roles) });
            for is_retry in [false, true] {
                let output = execute(registry, "admin:install_plugin", is_retry, install.clone())
                    .await
                    .unwrap();
                assert_eq!(text(&output), "Plugin custom was installed.");
            }
            let installed = plugin(fleet, "custom").await.unwrap();
            let work =
                json!({ "name": "work", "plugin": "custom", "config": {}, "capabilities": {} });
            execute(registry, "admin:write_provider", false, work)
                .await
                .unwrap();
            let written = provider(fleet, "work").await.unwrap();
            let mut upgrade = install.clone();
            upgrade["version"] = installed["version"].clone();
            upgrade["providers"] = json!({
                "work": {
                    "version": written["version"],
                    "config": { "write": [] },
                    "capabilities": { "roles": "read" },
                },
            });
            for is_retry in [false, true] {
                let output = execute(registry, "admin:install_plugin", is_retry, upgrade.clone())
                    .await
                    .unwrap();
                assert_eq!(text(&output), "Plugin custom was upgraded.");
            }
            let upgraded = plugin(fleet, "custom").await.unwrap();
            assert_ne!(upgraded["version"], installed["version"]);
            let work = provider(fleet, "work").await.unwrap();
            assert_eq!(work["capabilities"]["roles"], "read");
            upgrade["version"] = upgraded["version"].clone();
            upgrade["providers"]["work"]["capabilities"] = json!({ "roles": true });
            let output = execute(registry, "admin:install_plugin", false, upgrade)
                .await
                .unwrap();
            assert!(output.is_error);
            assert_eq!(
                text(&output),
                "Provider work changed. List plugins and providers again before upgrading plugin \
                 custom."
            );
            assert_eq!(provider(fleet, "work").await.unwrap(), work);

            let remove = json!({ "name": "custom", "version": upgraded["version"] });
            let output = execute(registry, "admin:remove_plugin", false, remove.clone())
                .await
                .unwrap();
            assert!(output.is_error);
            assert_eq!(
                text(&output),
                "Could not delete plugin: plugin custom is used by providers work"
            );
            let input = json!({ "name": "work", "version": work["version"] });
            execute(registry, "admin:remove_provider", false, input)
                .await
                .unwrap();
            for (is_retry, message, is_error) in [
                (false, "Plugin custom was removed.", false),
                (
                    true,
                    "Plugin custom is not installed. An earlier attempt of this call may already \
                     have removed it.",
                    false,
                ),
                (false, "Plugin custom is not installed.", true),
            ] {
                let output = execute(registry, "admin:remove_plugin", is_retry, remove.clone())
                    .await
                    .unwrap();
                assert_eq!(text(&output), message);
                assert_eq!(output.is_error, is_error);
            }
            assert!(plugin(fleet, "custom").await.is_none());
        })
        .await;
    });
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn registry_tools_have_precise_input_schemas() {
    run_with(json!({}), async |fleet, registry| {
        let mut schemas = BTreeMap::new();
        for tool in [
            "list_plugins",
            "list_providers",
            "preview_plugin",
            "preview_provider",
            "install_plugin",
            "remove_plugin",
            "write_provider",
            "remove_provider",
        ] {
            let name = format!("registry:{tool}").into();
            let (mut definitions, _) = fleet_core::Tools::load(registry, &[name], &[])
                .await
                .unwrap();
            let definition = definitions.pop().unwrap();
            let schema = Value::Object(definition.input_schema);
            assert_eq!(schema["additionalProperties"], false, "{tool}");
            schemas.insert(tool, schema);
        }
        let required: BTreeMap<_, _> = schemas
            .iter()
            .map(|(tool, schema)| (*tool, schema.get("required").cloned()))
            .collect();
        assert_eq!(
            Value::from_iter(
                required
                    .into_iter()
                    .map(|(tool, required)| json!([tool, required]))
            ),
            json!([
                ["install_plugin", ["name", "url", "sha256"]],
                ["list_plugins", null],
                ["list_providers", null],
                ["preview_plugin", ["url"]],
                ["preview_provider", ["plugin", "config"]],
                ["remove_plugin", ["name", "version"]],
                ["remove_provider", ["name", "version"]],
                [
                    "write_provider",
                    ["name", "plugin", "config", "capabilities"]
                ],
            ])
        );
        let capabilities = &schemas["write_provider"]["properties"]["capabilities"];
        let sandbox = provider(fleet, "sandbox").await.unwrap();
        assert_eq!(
            capabilities["properties"]["workspace"]["required"],
            json!(["name"])
        );
        assert_eq!(
            capabilities["properties"]["inspection"]["enum"],
            json!(["self", "subtree", "all"])
        );
        let properties: Vec<_> = capabilities["properties"]
            .as_object()
            .unwrap()
            .keys()
            .filter(|key| *key != "workspace" && *key != "inspection")
            .collect();
        let granted: Vec<_> = sandbox["capabilities"]
            .as_object()
            .unwrap()
            .keys()
            .collect();
        assert_eq!(properties, granted);
        let replacement =
            &schemas["install_plugin"]["properties"]["providers"]["additionalProperties"];
        assert_eq!(replacement["required"], json!(["version"]));
        assert_eq!(
            replacement["properties"]["capabilities"]["properties"],
            capabilities["properties"]
        );
    });
}

#[test]
fn scripted_agents_create_providers() {
    run(async |fleet| {
        let config = json!({ "write": [] });
        let script = json!({
            "steps": [
                { "tool_calls": [{ "tool": "list_providers", "input": {} }] },
                {
                    "tool_calls": [{
                        "tool": "preview_provider",
                        "input": { "plugin": "roles", "config": config },
                    }],
                },
                {
                    "tool_calls": [{
                        "tool": "write_provider",
                        "input": {
                            "name": "reader",
                            "plugin": "roles",
                            "config": config,
                            "capabilities": { "roles": "read" },
                        },
                    }],
                },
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
        assert!(results.iter().all(|output| output["is_error"] == false));
        let text = |index: usize| results[index]["content"][0]["text"].as_str().unwrap();
        let listed: Value = serde_json::from_str(text(0)).unwrap();
        assert!(
            listed
                .as_array()
                .unwrap()
                .iter()
                .any(|provider| provider["name"] == "registry")
        );
        let preview: Value = serde_json::from_str(text(1)).unwrap();
        assert_eq!(preview["requirements"]["roles"], "read");
        assert_eq!(text(2), "Provider reader was created.");
        let reader = provider(fleet, "reader").await.unwrap();
        assert_eq!(reader["status"], "loaded");
        assert_eq!(reader["capabilities"]["roles"], "read");
    });
}

/// Returns a component that imports a `missing` function Fleet does not provide.
fn unsatisfiable_component() -> Vec<u8> {
    b"\0asm\x0d\0\x01\0\x07\x05\x01\x40\0\x01\0\x0a\x0c\x01\0\x07missing\x01\0".to_vec()
}

/// Files served over HTTP by path, which a test can change while they are served.
type Files = Arc<Mutex<BTreeMap<String, Vec<u8>>>>;

/// Returns files to serve.
fn served(files: &[(&str, &[u8])]) -> Files {
    let files = files
        .iter()
        .map(|(path, bytes)| ((*path).to_owned(), bytes.to_vec()))
        .collect();
    Arc::new(Mutex::new(files))
}

/// Serves files on a loopback port and returns its origin.
async fn serve(files: &Files) -> String {
    let listener = tokio::net::TcpListener::bind((core::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let files = files.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let files = files.clone();
            let service = hyper::service::service_fn(move |request: Request<Incoming>| {
                let file = files.lock().unwrap().get(request.uri().path()).cloned();
                let mut response = Response::new(Full::new(Bytes::from(file.unwrap_or_default())));
                if !files.lock().unwrap().contains_key(request.uri().path()) {
                    *response.status_mut() = StatusCode::NOT_FOUND;
                }
                future::ready(Ok::<_, Infallible>(response))
            });
            tokio::spawn(
                hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service),
            );
        }
    });
    origin
}

/// Serves `bytes` on a loopback port and returns their URL and the requests it receives, each
/// answered once its sender is used or dropped.
async fn serve_held(bytes: Vec<u8>) -> (String, mpsc::UnboundedReceiver<oneshot::Sender<()>>) {
    let listener = tokio::net::TcpListener::bind((core::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let url = format!("http://{}/plugin.wasm", listener.local_addr().unwrap());
    let (requests, received) = mpsc::unbounded_channel();
    let bytes = Bytes::from(bytes);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let (bytes, requests) = (bytes.clone(), requests.clone());
            let service = hyper::service::service_fn(move |_: Request<Incoming>| {
                let (release, held) = oneshot::channel();
                drop(requests.send(release));
                let bytes = bytes.clone();
                async move {
                    drop(held.await);
                    Ok::<_, Infallible>(Response::new(Full::new(bytes)))
                }
            });
            tokio::spawn(
                hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service),
            );
        }
    });
    (url, received)
}

/// Replaces a record in Fleet's provider store with one this version of Fleet cannot read,
/// keeping its version.
fn invalidate(directory: &Path, table: &str, name: &str) {
    use redb::ReadableTable as _;
    let database = redb::Database::open(directory.join("data/providers/providers.db")).unwrap();
    let transaction = database.begin_write().unwrap();
    let mut records = transaction
        .open_table(redb::TableDefinition::<&str, (u128, &[u8])>::new(table))
        .unwrap();
    let version = records.get(name).unwrap().unwrap().value().0;
    records
        .insert(name, (version, br#"{ "removed": true }"#.as_slice()))
        .unwrap();
    drop(records);
    transaction.commit().unwrap();
}

/// Creates a directory with the `config`, `cache` and `data` directories of Fleet.
fn temporary_directory() -> PathBuf {
    let directory = std::env::temp_dir().join(format!(
        "fleet-installed-{}",
        crate::oauth::random_value().unwrap()
    ));
    for name in ["config", "cache", "data"] {
        fs::create_dir_all(directory.join(name)).unwrap();
    }
    directory
}

/// Runs a test against Fleet outside the sandbox, with its directories in `directory`.
async fn run_installed(
    config: Config,
    directory: &Path,
    test: impl AsyncFnOnce(&Fleet, &WasmRegistry),
) {
    let _permit = fleet_permit().await;
    let (fleet, providers) = crate::open(
        config,
        &directory.join("config"),
        &directory.join("cache"),
        &directory.join("data"),
    )
    .await
    .unwrap();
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
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

/// Reads a fixture component.
fn component(name: &str) -> Vec<u8> {
    fs::read(plugins().join(format!("{name}.wasm"))).unwrap()
}

fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// Returns the imports of the roles plugin, which also imports `fleet:providers/types@0.0.0`
/// for types alone.
fn roles_imports() -> Value {
    json!([
        "fleet:providers/configuration@0.0.0",
        "fleet:providers/roles@0.0.0"
    ])
}

/// Returns the imports of the test worker, which also imports `fleet:providers/types@0.0.0`
/// and `wasi:clocks/types@0.3.0` for types alone.
fn worker_imports() -> Value {
    json!([
        "fleet:providers/agents@0.0.0",
        "fleet:providers/blobs@0.0.0",
        "fleet:providers/call-state@0.0.0",
        "fleet:providers/configuration@0.0.0",
        "fleet:providers/tool-access@0.0.0",
        "fleet:providers/websockets@0.0.0",
        "fleet:providers/workers@0.0.0",
        "fleet:providers/workspace-access@0.0.0",
        "wasi:clocks/monotonic-clock@0.3.0",
    ])
}

/// Puts a provider, creating it unless a version is given.
async fn put_provider(
    fleet: &Fleet,
    name: &str,
    version: Option<&str>,
    provider: &Value,
) -> (StatusCode, Value) {
    put(fleet, &format!("/providers/{name}"), version, provider).await
}

/// Puts a plugin, installing it unless a version is given.
async fn put_plugin(
    fleet: &Fleet,
    name: &str,
    version: Option<&str>,
    plugin: &Value,
) -> (StatusCode, Value) {
    put(fleet, &format!("/plugins/{name}"), version, plugin).await
}

/// Puts a resource, creating it unless a version is given.
async fn put(
    fleet: &Fleet,
    path: &str,
    version: Option<&str>,
    body: &Value,
) -> (StatusCode, Value) {
    match version {
        Some(version) => {
            let version = format!("\"{version}\"");
            call_with(fleet, "PUT", path, &[("if-match", &version)], Some(body)).await
        }
        None => call_with(fleet, "PUT", path, &[("if-none-match", "*")], Some(body)).await,
    }
}

/// Deletes a resource at a version.
async fn delete(fleet: &Fleet, path: &str, version: &Value) -> (StatusCode, Value) {
    let version = format!("\"{}\"", version.as_str().unwrap());
    call_with(fleet, "DELETE", path, &[("if-match", &version)], None).await
}

/// Replaces a provider at its current version.
async fn replace_provider(fleet: &Fleet, name: &str, provider: &Value) {
    let version = self::provider(fleet, name).await.unwrap()["version"].clone();
    let (status, _) = put_provider(fleet, name, version.as_str(), provider).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
}

/// Returns the first plugin of a name listed by `GET /plugins`.
async fn plugin(fleet: &Fleet, name: &str) -> Option<Value> {
    let (status, plugins) = call(fleet, "GET", "/plugins", None).await;
    assert_eq!(status, StatusCode::OK);
    plugins
        .as_array()
        .unwrap()
        .iter()
        .find(|plugin| plugin["name"] == name)
        .cloned()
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
        tool: ConfiguredTool::Tool(Configured {
            name: format!("{provider}:list_roles").into(),
            config: JsonObject::new(),
        }),
        agent_id: 1.into(),
        call_id: "call".into(),
        role_extensions: JsonObject::new(),
    };
    output(registry, &context, false, &JsonObject::new()).await
}

/// Runs a tool with an input object, as a first attempt unless `is_retry`.
async fn execute(
    registry: &WasmRegistry,
    tool: &str,
    is_retry: bool,
    input: Value,
) -> Result<ToolOutput, WasmError> {
    let context = ToolContext {
        tool: ConfiguredTool::Tool(Configured {
            name: tool.into(),
            config: JsonObject::new(),
        }),
        agent_id: 1.into(),
        call_id: "call".into(),
        role_extensions: JsonObject::new(),
    };
    let Value::Object(input) = input else {
        panic!("input must be an object")
    };
    output(registry, &context, is_retry, &input).await
}

/// Runs a tool and returns its output.
async fn output(
    registry: &WasmRegistry,
    context: &ToolContext,
    is_retry: bool,
    input: &JsonObject,
) -> Result<ToolOutput, WasmError> {
    let mut events = pin!(registry.execute(context, is_retry, input));
    loop {
        match events.next().await.expect("tools end with an output")? {
            ToolEvent::Output(output) => return Ok(output),
            ToolEvent::Detached(_) => {}
            ToolEvent::Suspended(suspension) => panic!("unexpected suspension: {suspension:?}"),
        }
    }
}

/// Returns the text of a tool output with one text block.
fn text(output: &ToolOutput) -> &str {
    let [ContentBlock::Text(text)] = output.content.as_slice() else {
        panic!("output must be one text block")
    };
    text
}

/// Parses the JSON text of a tool output.
fn json_text(output: &ToolOutput) -> Value {
    assert!(!output.is_error, "{}", text(output));
    serde_json::from_str(text(output)).unwrap()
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

/// Creates the fixture and code mode providers and the role `coder`, whose `execute` calls the
/// given tools and the fixture's toolkit `kit`, hidden from the model.
async fn put_coder(fleet: &Fleet, tools: &[(&str, &str)]) {
    let fixture = json!({
        "plugin": "fixture",
        "config": { "tools": ["echo", "image"], "toolkits": { "kit": { "echo": "echo" } } },
        "capabilities": { "workers": true, "blobs": true },
    });
    let (status, _) = put_provider(fleet, "fixture", None, &fixture).await;
    assert_eq!(status, StatusCode::CREATED);
    let codemode = json!({
        "plugin": "codemode",
        "capabilities": { "blobs": true, "tool_access": true },
    });
    let (status, _) = put_provider(fleet, "codemode", None, &codemode).await;
    assert_eq!(status, StatusCode::CREATED);
    let hidden = |name: &str| json!({ "name": name, "hidden": true });
    let mut role_tools = json!({ "execute": { "name": "codemode:execute" } });
    for (alias, name) in tools {
        role_tools[*alias] = hidden(name);
    }
    let role = json!({
        "model": { "name": "sandbox:scripted" },
        "tools": role_tools,
        "toolkits": { "kit": hidden("fixture:kit"), "tasks": { "name": "tasks:default" } },
        "workspace": { "name": "sandbox:default" },
    });
    let (status, _) = put(fleet, "/roles/coder", None, &role).await;
    assert_eq!(status, StatusCode::CREATED);
}

/// Runs each code in an `execute` call of agent 1 with the role `coder` and returns the outputs.
async fn run_code(fleet: &Fleet, codes: &[&str]) -> Vec<Value> {
    let mut steps = codes
        .iter()
        .map(|code| json!({ "tool_calls": [{ "tool": "execute", "input": { "code": code } }] }))
        .collect::<Vec<_>>();
    steps.push(json!({ "text": "Done." }));

    let end = start(fleet, "coder", &json!({ "steps": steps })).await;

    assert_eq!(end.payload, TurnEnd::Completed);
    events(fleet, "1")
        .await
        .into_iter()
        .filter(|event| event["type"] == "tool_result")
        .map(|event| event["output"].clone())
        .collect()
}

/// Stores a skill with only its instructions, described as "About {name}.".
async fn put_skill(fleet: &Fleet, name: &str) {
    let content = format!("---\nname: {name}\ndescription: About {name}.\n---\n\n# {name}\n");
    fleet
        .put_skill_file(
            format!("skill-{name}"),
            name.into(),
            "SKILL.md".into(),
            content.into_bytes(),
            SkillPrecondition::Missing,
        )
        .await
        .unwrap();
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
