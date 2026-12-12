//! Looks up and executes tools and toolkits through the lists providers return.

#![cfg(test)]
#![expect(
    clippy::significant_drop_tightening,
    reason = "the registry and its providers remain available through the assertions"
)]

use core::{assert_matches, pin::pin, time::Duration};
use fleet_core::{
    Agent, ClientStore as _, Configured, ConfiguredTool, ContentBlock, Error as _, JsonObject,
    Message, MessageMode, MessageOrigin, ModelOutput, ModelProvenance, ModelResponse, ModelUsage,
    RuntimeStore as _, Tool, ToolCall, ToolContext, ToolDetach, ToolEvent, ToolKey, ToolOutput,
    ToolSuspension, Tools, ToolsErrorKind,
};
use fleet_kit::{MessageRecord, Queries as _};
use fleet_store::Store;
use fleet_wasm::{
    Wasm, WasmAgents, WasmCapabilities, WasmComponent, WasmError, WasmProvider, WasmRegistry,
};
use futures_util::{FutureExt as _, Stream, StreamExt as _, future};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    process::Command,
    sync::OnceLock,
};

/// Loads the test worker from `FLEET_TEST_WASM`, or builds it if that is unset.
fn component(wasm: &Wasm) -> WasmComponent {
    static BYTES: OnceLock<Vec<u8>> = OnceLock::new();
    let bytes = BYTES.get_or_init(|| {
        let directory = std::env::var_os("FLEET_TEST_WASM").map_or_else(build, PathBuf::from);
        std::fs::read(directory.join("fleet_wasm_test_worker.wasm")).unwrap()
    });
    wasm.compile(bytes).unwrap()
}

fn build() -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let target = root.join("target/worker-fixture");
    let output = Command::new(env!("CARGO"))
        .current_dir(root)
        .args([
            "build",
            "--offline",
            "--locked",
            "-p",
            "fleet-wasm-test-worker",
            "--target",
            "wasm32-unknown-unknown",
            "--config",
            "profile.dev.opt-level=1",
        ])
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

fn run(test: impl AsyncFnOnce(&Wasm, &WasmComponent)) {
    let wasm = Wasm::new().unwrap();
    let component = component(&wasm);
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(test(&wasm, &component));
}

/// Returns a provider of the test worker that lists the tools and toolkits its config describes.
fn provider(wasm: &Wasm, component: &WasmComponent, config: Value) -> WasmProvider {
    let Value::Object(config) = config else {
        panic!("config must be an object")
    };
    wasm.provider(
        component,
        &config,
        WasmCapabilities {
            workers: true,
            ..WasmCapabilities::default()
        },
    )
    .unwrap()
}

fn registry(providers: impl IntoIterator<Item = (&'static str, WasmProvider)>) -> WasmRegistry {
    let registry = WasmRegistry::new();
    for (namespace, provider) in providers {
        registry.insert(namespace, provider).unwrap();
    }
    registry
}

/// Loads tools and toolkits and describes them, or the error, as JSON.
async fn load(registry: &WasmRegistry, tools: &[&str], toolkits: &[&str]) -> Value {
    let tools = tools.iter().map(|&name| name.into()).collect::<Vec<_>>();
    let toolkits = toolkits.iter().map(|&name| name.into()).collect::<Vec<_>>();
    let (tools, toolkits) = match Tools::load(registry, &tools, &toolkits).await {
        Ok(loaded) => loaded,
        Err(error) => return error_json(&error),
    };
    json!({
        "tools": tools.iter().map(tool_json).collect::<Vec<_>>(),
        "toolkits": toolkits
            .iter()
            .map(|toolkit| {
                json!({
                    "name": toolkit.name.to_string(),
                    "tools": toolkit
                        .tools
                        .iter()
                        .map(|(alias, tool)| (alias.to_string(), tool_json(tool)))
                        .collect::<serde_json::Map<_, _>>(),
                })
            })
            .collect::<Vec<_>>(),
    })
}

/// Returns how often a provider had been listed when a tool's definition was listed.
async fn listed(registry: &WasmRegistry, tool: &str) -> Value {
    load(registry, &[tool], &[]).await["tools"][0]["description"].clone()
}

fn tool_json(tool: &Tool) -> Value {
    json!({
        "name": tool.name.to_string(),
        "description": tool.description,
    })
}

fn error_json(error: &WasmError) -> Value {
    let kind: ToolsErrorKind = error.kind();
    json!({
        "error": error.to_string(),
        "source": core::error::Error::source(error).map(ToString::to_string),
        "kind": format!("{kind:?}"),
    })
}

fn config(config: &Value) -> JsonObject {
    config.as_object().unwrap().clone()
}

fn tool(name: &str) -> ConfiguredTool {
    ConfiguredTool::Tool(Configured {
        name: name.into(),
        config: config(&json!({ "limit": 1 })),
    })
}

fn toolkit(name: &str, alias: &str) -> ConfiguredTool {
    ConfiguredTool::Toolkit(
        Configured {
            name: name.into(),
            config: config(&json!({ "team": "fleet" })),
        },
        alias.into(),
    )
}

fn context(tool: ConfiguredTool) -> ToolContext {
    ToolContext {
        tool,
        agent_id: 1.into(),
        call_id: "call".into(),
        role_extensions: JsonObject::new(),
    }
}

/// Executes a tool and describes its output.
async fn execute(registry: &WasmRegistry, tool: ConfiguredTool) -> Value {
    let output =
        tool_output(registry.execute(&context(tool), false, None, &JsonObject::new())).await;
    text(output)
}

/// Returns the output that ends a tool's execution.
async fn tool_output(
    events: impl Stream<Item = Result<ToolEvent, WasmError>>,
) -> Result<ToolOutput, WasmError> {
    let mut events = pin!(events);
    loop {
        match events.next().await.expect("tools end with an output")? {
            ToolEvent::Output(output) => return Ok(output),
            ToolEvent::Detached(_) => {}
            ToolEvent::Suspended(suspension) => panic!("unexpected suspension: {suspension:?}"),
        }
    }
}

/// Asks for a tool's interrupted output and describes it.
async fn interrupted_output(registry: &WasmRegistry, tool: ConfiguredTool) -> Value {
    let output = registry
        .interrupted_output(&context(tool), None, &JsonObject::new())
        .await;
    text(output)
}

/// Describes an output by its JSON text, or an error output by its text.
fn text(output: Result<ToolOutput, WasmError>) -> Value {
    let output = match output {
        Ok(output) => output,
        Err(error) => return error_json(&error),
    };
    let [ContentBlock::Text(text)] = output.content.as_slice() else {
        panic!("expected text")
    };
    if output.is_error {
        return json!({ "error_output": text });
    }
    serde_json::from_str(text).unwrap()
}

#[test]
fn names_are_looked_up_in_their_providers_lists() {
    run(async |wasm, component| {
        let test = json!({
            "tools": ["read", "write", "list"],
            "toolkits": {
                "default": { "read": "read", "write": "write", "list": "list" },
                "files": { "load": "read", "save": "write" },
                "empty": {},
            },
        });
        let other = json!({ "tools": ["read"], "toolkits": { "default": { "read": "read" } } });
        let registry = registry([
            ("test", provider(wasm, component, test)),
            ("other", provider(wasm, component, other)),
        ]);

        let loaded = load(
            &registry,
            &[
                "test:read",
                "test:read",
                "other:read",
                "test:files",
                "test:*",
                "missing:read",
                "read",
            ],
            &[
                "test:files",
                "test:default",
                "test:empty",
                "other:default",
                "test:read",
                "test:*",
                "missing:default",
            ],
        )
        .await;

        let tool = |name: &str| {
            json!({
                "name": name,
                "description": "Listed 1 times",
            })
        };
        assert_eq!(
            loaded,
            json!({
                "tools": [tool("other:read"), tool("test:read")],
                "toolkits": [
                    { "name": "other:default", "tools": { "read": tool("other:read") } },
                    {
                        "name": "test:default",
                        "tools": {
                            "list": tool("test:list"),
                            "read": tool("test:read"),
                            "write": tool("test:write"),
                        },
                    },
                    { "name": "test:empty", "tools": {} },
                    {
                        "name": "test:files",
                        "tools": { "load": tool("test:read"), "save": tool("test:write") },
                    },
                ],
            })
        );
    });
}

#[test]
fn missing_names_are_looked_for_again_once_per_interval() {
    run(async |wasm, component| {
        let tools = json!({ "tools": ["read"], "toolkits": { "default": {} } });
        let registry = registry([("test", provider(wasm, component, tools))]);
        tokio::time::pause();

        let found = load(&registry, &["test:read"], &["test:default"]).await;
        let missing = load(&registry, &["test:write"], &["test:files"]).await;
        let first = listed(&registry, "test:read").await;
        tokio::time::advance(Duration::from_secs(10)).await;
        load(&registry, &["test:write"], &["test:files"]).await;
        load(&registry, &[], &["test:files"]).await;
        let second = listed(&registry, "test:read").await;

        assert_eq!(found["tools"][0]["description"], "Listed 1 times");
        assert_eq!(
            found["toolkits"],
            json!([{ "name": "test:default", "tools": {} }])
        );
        assert_eq!(missing, json!({ "tools": [], "toolkits": [] }));
        assert_eq!(first, "Listed 1 times");
        assert_eq!(second, "Listed 2 times");
    });
}

#[test]
fn lists_are_reused_for_their_max_age() {
    run(async |wasm, component| {
        let registry = registry([
            (
                "minute",
                provider(
                    wasm,
                    component,
                    json!({ "tools": ["read"], "max_age_ms": 60_000 }),
                ),
            ),
            (
                "zero",
                provider(
                    wasm,
                    component,
                    json!({ "tools": ["read"], "max_age_ms": 0 }),
                ),
            ),
        ]);
        tokio::time::pause();

        let first = listed(&registry, "minute:read").await;
        tokio::time::advance(Duration::from_secs(59)).await;
        let reused = listed(&registry, "minute:read").await;
        tokio::time::advance(Duration::from_secs(1)).await;
        let expired = listed(&registry, "minute:read").await;
        let zero = [
            listed(&registry, "zero:read").await,
            listed(&registry, "zero:read").await,
        ];

        assert_eq!(first, "Listed 1 times");
        assert_eq!(reused, "Listed 1 times");
        assert_eq!(expired, "Listed 2 times");
        assert_eq!(zero, ["Listed 1 times", "Listed 2 times"]);
    });
}

#[test]
fn lists_are_reused_until_their_provider_changes() {
    run(async |wasm, component| {
        let registry = registry([(
            "test",
            provider(wasm, component, json!({ "tools": ["read", "write"] })),
        )]);

        let first = listed(&registry, "test:read").await;
        let reused = listed(&registry, "test:write").await;
        registry.forget_tool_list("test");
        let forgotten = listed(&registry, "test:read").await;
        let replacement = provider(wasm, component, json!({ "tools": ["read"] }));
        registry.insert("test", replacement).unwrap();
        let replaced = listed(&registry, "test:read").await;
        let removed_provider = registry.remove("test").unwrap();
        let removed = load(&registry, &["test:read"], &[]).await;
        registry.insert("test", removed_provider).unwrap();
        let reinserted = listed(&registry, "test:read").await;

        assert_eq!(first, "Listed 1 times");
        assert_eq!(reused, "Listed 1 times");
        assert_eq!(forgotten, "Listed 2 times");
        assert_eq!(replaced, "Listed 1 times");
        assert_eq!(removed, json!({ "tools": [], "toolkits": [] }));
        assert_eq!(reinserted, "Listed 2 times");
    });
}

#[test]
fn concurrent_lookups_share_one_list() {
    run(async |wasm, component| {
        let tools = json!({
            "tools": ["read"],
            "toolkits": { "default": { "read": "read" } },
            "max_age_ms": 0,
        });
        let registry = registry([("test", provider(wasm, component, tools))]);

        let (first, second) = future::join(
            load(&registry, &["test:read"], &[]),
            load(&registry, &[], &["test:default"]),
        )
        .await;
        let third = listed(&registry, "test:read").await;

        assert_eq!(first["tools"][0]["description"], "Listed 1 times");
        assert_eq!(
            second["toolkits"][0]["tools"]["read"]["description"],
            "Listed 1 times"
        );
        assert_eq!(third, "Listed 2 times");
    });
}

#[test]
fn failed_lists_fall_back_to_an_earlier_list() {
    run(async |wasm, component| {
        let failing = json!({ "tools": ["read"], "fail_after": 0 });
        let flaky = json!({ "tools": ["read"], "fail_after": 1, "max_age_ms": 0 });
        let invalid = json!({ "tools": ["read"], "toolkits": { "kit": { "write": "write" } } });
        let registry = registry([
            ("failing", provider(wasm, component, failing)),
            ("flaky", provider(wasm, component, flaky)),
            ("invalid", provider(wasm, component, invalid)),
        ]);

        let first = listed(&registry, "flaky:read").await;
        let failed = load(
            &registry,
            &["failing:read", "flaky:read"],
            &["failing:default"],
        )
        .await;
        let invalid = load(&registry, &[], &["invalid:kit"]).await;
        let earlier = listed(&registry, "flaky:read").await;

        assert_eq!(
            failed,
            json!({
                "error": "could not list the tools of provider failing",
                "source": "fixture list failure",
                "kind": "Other",
            })
        );
        assert_eq!(
            invalid,
            json!({
                "error": "could not list the tools of provider invalid",
                "source": "invalid tool list: toolkit kit names unlisted tool write",
                "kind": "Other",
            })
        );
        assert_eq!([first, earlier], ["Listed 1 times", "Listed 1 times"]);
    });
}

#[test]
fn executed_tools_receive_their_listed_definitions() {
    run(async |wasm, component| {
        let tools = json!({
            "tools": ["read", "write"],
            "toolkits": { "files": { "load": "read" } },
            "max_age_ms": 0,
        });
        let failing = json!({
            "tools": ["read"],
            "toolkits": { "kit": { "read": "read" } },
            "fail_after": 0,
        });
        let registry = registry([
            ("test", provider(wasm, component, tools)),
            ("failing", provider(wasm, component, failing)),
        ]);

        let plain = execute(&registry, tool("test:read")).await;
        let member = execute(&registry, toolkit("test:files", "load")).await;
        let interrupted = interrupted_output(&registry, toolkit("test:files", "load")).await;
        let relisted = listed(&registry, "test:read").await;
        let unknown = [
            execute(&registry, toolkit("missing:files", "load")).await,
            execute(&registry, toolkit("test:kit", "load")).await,
            execute(&registry, toolkit("test:files", "read")).await,
            interrupted_output(&registry, toolkit("test:files", "save")).await,
        ];
        let unavailable = [
            execute(&registry, toolkit("failing:kit", "read")).await,
            interrupted_output(&registry, toolkit("failing:kit", "read")).await,
        ];
        let without_definition = execute(&registry, tool("failing:read")).await;

        let definition = json!({
            "name": "read",
            "description": "Listed 1 times",
            "input_schema": { "type": "object" },
        });
        assert_eq!(
            [plain, member, interrupted],
            [
                json!({
                    "executed": "read",
                    "config": { "limit": 1 },
                    "definition": definition,
                }),
                json!({
                    "executed": "read",
                    "config": { "team": "fleet" },
                    "definition": definition,
                }),
                json!({
                    "interrupted": "read",
                    "config": { "team": "fleet" },
                    "definition": definition,
                }),
            ]
        );
        assert_eq!(relisted, "Listed 2 times");
        assert_eq!(
            unknown,
            [
                "Unknown tool: load in toolkit missing:files",
                "Unknown tool: load in toolkit test:kit",
                "Unknown tool: read in toolkit test:files",
                "Unknown tool: save in toolkit test:files",
            ]
            .map(|text| json!({ "error_output": text }))
        );
        let error = json!({
            "error": "could not resolve toolkit failing:kit",
            "source": "fixture list failure",
            "kind": "Other",
        });
        assert_eq!(unavailable, [error.clone(), error]);
        assert_eq!(
            without_definition,
            json!({
                "executed": "read",
                "config": { "limit": 1 },
                "definition": null,
            })
        );
    });
}

#[test]
fn executions_stream_detaches_and_interruptions_receive_resume_values() {
    run(async |wasm, component| {
        let registry = registry([(
            "test",
            provider(wasm, component, json!({ "tools": ["detach"] })),
        )]);
        let context = context(tool("test:detach"));
        let input = JsonObject::new();

        let mut events = pin!(registry.execute(&context, false, None, &input));
        let detached = events.next().await.unwrap().unwrap();
        let running = events.next().now_or_never();
        let interrupted = registry
            .interrupted_output(&context, Some("task call"), &input)
            .await
            .unwrap();

        assert_eq!(
            detached,
            ToolEvent::Detached(ToolDetach {
                output: ToolOutput {
                    content: vec![ContentBlock::Text("Running in the background.".into())],
                    structured_content: None,
                    is_error: false,
                },
                resume: Some("task call".into()),
            })
        );
        assert!(running.is_none());
        assert_eq!(
            interrupted.content,
            [ContentBlock::Text("Stopped task call.".into())]
        );
    });
}

#[test]
fn executions_end_with_suspensions_and_resume_after_them() {
    run(async |wasm, component| {
        let registry = registry([(
            "test",
            provider(wasm, component, json!({ "tools": ["suspend"] })),
        )]);
        let context = context(tool("test:suspend"));
        let input = config(&json!({ "until": 1_000 }));

        let suspended = registry
            .execute(&context, false, None, &input)
            .map(Result::unwrap)
            .collect::<Vec<_>>()
            .await;
        let woken = tool_output(registry.execute(&context, false, Some("wake call"), &input))
            .await
            .unwrap();

        assert_eq!(
            suspended,
            [ToolEvent::Suspended(ToolSuspension {
                until: 1_000.into(),
                resume: Some("wake call".into()),
            })]
        );
        assert_eq!(
            woken.content,
            [ContentBlock::Text("Woke from wake call.".into())]
        );
    });
}

#[test]
fn executions_send_edit_and_withdraw_messages_to_their_agent() {
    run(async |wasm, component| {
        let store = Store::memory().unwrap();
        let agent = Agent {
            id: 1.into(),
            role: Configured {
                name: "assistant".into(),
                config: JsonObject::new(),
            },
            extensions: JsonObject::new(),
        };
        let message = Message {
            id: 1.into(),
            origin: MessageOrigin::Client,
            mode: MessageMode::Queue,
            content: vec![],
        };
        let response = ModelResponse {
            output: vec![ModelOutput::ToolCall(ToolCall {
                id: "call".into(),
                tool: ToolKey::Tool("message".into()),
                is_async: true,
                input: JsonObject::new(),
            })],
            usage: ModelUsage {
                input: 1,
                output: 1,
                cache_read: 0,
                cache_write: 0,
                context: 2,
            },
            provenance: ModelProvenance {
                provider_id: "test".into(),
                model_id: "test".into(),
            },
            continuation_token: None,
        };
        store
            .create_agent("create", &agent, Some(&message))
            .await
            .unwrap();
        store.consume_messages(agent.id, None, true).await.unwrap();
        store
            .append_model_response(agent.id, 0.into(), true, &response)
            .await
            .unwrap();
        let access = store.clone();
        let provider = wasm
            .provider(
                component,
                &config(&json!({ "tools": ["message"] })),
                WasmCapabilities {
                    workers: true,
                    agents: Some(WasmAgents::new(move |agent, call| {
                        let access = access.agent_access(agent);
                        match call {
                            Some(call) => access.for_call(call),
                            None => access,
                        }
                    })),
                    ..WasmCapabilities::default()
                },
            )
            .unwrap();
        let registry = registry([("test", provider)]);
        let context = context(tool("test:message"));
        let input = config(&json!({
            "steps": [
                { "send": ["tick", "Tick"] },
                { "send": ["tock", "Tock"] },
                { "edit": ["edit", 0, "Tick again"] },
                { "withdraw": ["withdraw", 1] },
                { "withdraw": ["withdraw again", 1] },
            ],
        }));

        let output = text(tool_output(registry.execute(&context, false, None, &input)).await);
        let retry = text(tool_output(registry.execute(&context, true, None, &input)).await);

        assert_eq!(
            output.as_array().unwrap()[2..],
            [Value::Null, Value::Null, json!({ "error": "not-pending" })]
        );
        assert_eq!(retry, output);
        let tick = output[0].as_str().unwrap().parse::<u128>().unwrap();
        let messages = store.messages(agent.id, None).await.unwrap().value;
        assert_matches!(
            messages.as_slice(),
            [MessageRecord::Pending { message, .. }] if *message == Message {
                id: tick.into(),
                origin: MessageOrigin::ToolCall("call".into()),
                mode: MessageMode::Queue,
                content: vec![ContentBlock::Text("Tick again".into())],
            }
        );
    });
}
