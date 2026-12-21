//! Local tools → host component, with two persistence strategies and a process boundary.

use crate::{module, run, sealed::Sealed};
use core::assert_matches;
use fleet_core::{
    Agent, ClientStore as _, Configured, ConfiguredTool, ContentBlock, JsonObject, Message,
    MessageMode, MessageOrigin, ModelOutput, ModelProvenance, ModelResponse, ModelUsage, Role,
    RuntimeStore as _, ToolCall, ToolContext, ToolEvent, ToolKey, ToolOutput, Tools as _,
};
use fleet_kit::{InvocationState as _, RoleStore as _};
use fleet_store::Store;
use fleet_wasm::{
    Wasm, WasmCapabilities, WasmComponent, WasmError, WasmMount, WasmProcessAccess, WasmRegistry,
    WasmWorkspaceAccess,
};
use fleet_workspaces::AgentWorkspaces;
use futures_util::StreamExt as _;
use serde_json::json;
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::Command,
};

const FIXTURE_KEY: [u8; 32] = [7; 32];
const CALLS: [&str; 2] = ["metadata", "sealed"];

fn input() -> JsonObject {
    JsonObject::from_iter([("command".into(), "printf x >> ran".into())])
}

async fn start(store: &Store, root: &Path) {
    let role = Role {
        name: "local".into(),
        parameters: BTreeMap::new(),
        model: Configured {
            name: "fixture".into(),
            config: JsonObject::new(),
        },
        tools: BTreeMap::new(),
        toolkits: BTreeMap::new(),
        system_prompt: String::new(),
        compaction: None,
        extensions: JsonObject::from_iter([(
            "fleet.workspace".into(),
            json!({
                "name": "dev:default",
                "config": {"cwd": root},
            }),
        )]),
    };
    store.put_role("create-role", &role, None).await.unwrap();
    let agent = Agent {
        id: 1.into(),
        role: Configured {
            name: role.name,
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
    store
        .create_agent("create", &agent, Some(&message))
        .await
        .unwrap();
    store.consume_messages(agent.id, None, true).await.unwrap();
    let response = ModelResponse {
        output: CALLS
            .into_iter()
            .map(|call| {
                ModelOutput::ToolCall(ToolCall {
                    id: call.into(),
                    tool: ToolKey::Tool("bash".into()),
                    is_async: true,
                    input: input(),
                })
            })
            .collect(),
        usage: ModelUsage {
            input: 1,
            output: 1,
            cache_read: 0,
            cache_write: 0,
            context: 2,
        },
        provenance: ModelProvenance {
            provider_id: "fixture".into(),
            model_id: "fixture".into(),
        },
        continuation_token: None,
    };
    store
        .append_model_response(agent.id, 0.into(), true, &response)
        .await
        .unwrap();
}

fn context(call: &str) -> ToolContext {
    ToolContext {
        tool: ConfiguredTool::Tool(Configured {
            name: format!("{call}:bash").into(),
            config: JsonObject::new(),
        }),
        agent_id: 1.into(),
        call_id: call.into(),
        role_extensions: JsonObject::new(),
    }
}

struct Components {
    wasm: Wasm,
    tools: WasmComponent,
    host: WasmComponent,
}

impl Components {
    fn new() -> Self {
        let wasm = Wasm::new().unwrap();
        let tools = module(&wasm, "fleet_plugin_tools");
        let host = module(&wasm, "fleet_plugin_host");
        Self { wasm, tools, host }
    }

    fn registry(
        &self,
        store: &Store,
        root: &Path,
        backend: Option<&str>,
        consumer: &str,
    ) -> WasmRegistry {
        let workspaces = WasmRegistry::new();
        let mut publications = BTreeMap::new();
        if let Some(version) = backend {
            let capabilities = WasmCapabilities {
                filesystem: vec![
                    WasmMount {
                        host_path: root.into(),
                        guest_path: root.to_str().unwrap().into(),
                        read_only: false,
                    },
                    WasmMount {
                        host_path: root.join(version),
                        guest_path: "/state".into(),
                        read_only: false,
                    },
                ],
                process: WasmProcessAccess::Any,
                ..WasmCapabilities::default()
            };
            let provider = self
                .wasm
                .provider(&self.host, &JsonObject::new(), capabilities)
                .unwrap()
                .with_publication(version.into());
            publications.insert("dev".into(), provider.publication().unwrap().to_owned());
            workspaces.insert("dev", provider).unwrap();
        }
        let registry = WasmRegistry::new();
        for name in CALLS {
            let store_for_state = store.clone();
            let store = store.clone();
            let workspaces = workspaces.clone();
            let publications = publications.clone();
            let live = move |agent| {
                AgentWorkspaces::new(
                    agent,
                    store.agent_access(agent),
                    store.clone(),
                    workspaces.clone(),
                )
            };
            let store = store_for_state;
            let access = if name == "sealed" {
                WasmWorkspaceAccess::tools(move |agent, call, tool, executing| {
                    live(agent).invocation(
                        Sealed::new(&store, agent, call, vec![], &FIXTURE_KEY),
                        executing,
                        tool.into(),
                        publications.clone(),
                    )
                })
            } else {
                WasmWorkspaceAccess::tools(move |agent, call, tool, executing| {
                    live(agent).invocation(
                        store.tool_access_scope(agent, call).invocation(4096),
                        executing,
                        tool.into(),
                        publications.clone(),
                    )
                })
            };
            let capabilities = WasmCapabilities {
                workspace_access: Some(access),
                ..WasmCapabilities::default()
            };
            let provider = self
                .wasm
                .provider(&self.tools, &JsonObject::new(), capabilities)
                .unwrap();
            registry
                .insert(
                    name,
                    provider.with_publication(format!("{name}:{consumer}")),
                )
                .unwrap();
        }
        registry
    }
}

async fn execute(
    registry: &WasmRegistry,
    call: &str,
    retry: bool,
) -> Result<ToolOutput, WasmError> {
    let event = registry
        .execute(&context(call), retry, &input())
        .boxed()
        .next()
        .await
        .unwrap()?;
    let ToolEvent::Output(output) = event else {
        panic!("expected foreground output")
    };
    Ok(output)
}

async fn interrupt_grants(components: &Components, root: &Path) {
    let store = Store::memory().unwrap();
    start(&store, root).await;
    let host = components
        .wasm
        .provider(
            &components.host,
            &JsonObject::new(),
            WasmCapabilities {
                filesystem: vec![
                    WasmMount {
                        host_path: root.into(),
                        guest_path: root.to_str().unwrap().into(),
                        read_only: false,
                    },
                    WasmMount {
                        host_path: root.join("original"),
                        guest_path: "/state".into(),
                        read_only: false,
                    },
                ],
                ..WasmCapabilities::default()
            },
        )
        .unwrap();
    let workspaces = WasmRegistry::new();
    workspaces.insert("dev", host).unwrap();
    let access = WasmWorkspaceAccess::tools(move |agent, call, tool, executing| {
        AgentWorkspaces::new(
            agent,
            store.agent_access(agent),
            store.clone(),
            workspaces.clone(),
        )
        .invocation(
            store.tool_access_scope(agent, call).invocation(4096),
            executing,
            tool.into(),
            BTreeMap::from([("dev".into(), "original".into())]),
        )
    });
    let worker = module(&components.wasm, "fleet_wasm_test_worker");
    let config = JsonObject::from_iter([("tools".into(), json!(["workspace-probe"]))]);
    let capabilities = WasmCapabilities {
        workspace_access: Some(access),
        workers: true,
        ..WasmCapabilities::default()
    };
    let provider = components
        .wasm
        .provider(&worker, &config, capabilities)
        .unwrap();
    let registry = WasmRegistry::new();
    assert!(registry.insert("fixture", provider.clone()).is_err());
    registry
        .insert("fixture", provider.with_publication("fixture:1".into()))
        .unwrap();
    let mut context = context("metadata");
    context.tool = ConfiguredTool::Tool(Configured {
        name: "fixture:workspace-probe".into(),
        config: JsonObject::new(),
    });
    let input = JsonObject::new();
    let before = registry.interrupt(&context, &input).await.unwrap();
    assert_eq!(before.content, [ContentBlock::Text("no grant".into())]);
    let output = registry
        .execute(&context, false, &input)
        .boxed()
        .next()
        .await
        .unwrap()
        .unwrap();
    assert_matches!(output, ToolEvent::Output(_));
    let after = registry.interrupt(&context, &input).await.unwrap();
    assert_eq!(after.content, [ContentBlock::Text("cancel only".into())]);
    registry.shutdown().await;
}

async fn first_process(root: &Path) {
    let store = Store::open(root.join("fleet.db")).unwrap();
    start(&store, root).await;
    let components = Components::new();
    interrupt_grants(&components, root).await;
    let registry = components.registry(&store, root, Some("original"), "v1");
    for call in CALLS {
        let output = execute(&registry, call, false).await.unwrap();
        assert!(!output.is_error, "{output:?}");
        let raw = store
            .tool_checkpoint(1.into(), &call.into())
            .await
            .unwrap()
            .unwrap();
        assert!(!String::from_utf8_lossy(&raw).contains("dev:default"));
    }
    let mut stored = store.role(&"local".into()).await.unwrap().unwrap();
    stored.role.extensions.clear();
    store
        .put_role("edit", &stored.role, Some(stored.version))
        .await
        .unwrap();
    // Lose both tool results before Fleet records them. A new backend open would recreate this.
    fs::remove_file(root.join("original").join(format!("{:032x}", 1))).unwrap();
}

async fn restart(root: &Path) {
    let store = Store::open(root.join("fleet.db")).unwrap();
    let components = Components::new();
    let original = components.registry(&store, root, Some("original"), "v1");
    let denied = [
        components.registry(&store, root, Some("replacement"), "v1"),
        components.registry(&store, root, None, "v1"),
        components.registry(&store, root, Some("original"), "v2"),
    ];
    for call in CALLS {
        for registry in &denied {
            let error = execute(registry, call, true).await.unwrap_err();
            assert!(error.to_string().contains("publication"), "{error}");
        }
        let unsafe_retry = execute(&original, call, true).await.unwrap();
        assert!(unsafe_retry.is_error);
        assert_matches!(unsafe_retry.content.as_slice(), [ContentBlock::Text(text)] if text.contains("interrupted"));
        store
            .interrupt_tool_calls(call, 1.into(), &[call.into()])
            .await
            .unwrap();
        for registry in &denied {
            let error = registry
                .interrupt(&context(call), &input())
                .await
                .unwrap_err();
            assert!(error.to_string().contains("publication"), "{error}");
        }
        for _ in 0..2 {
            let interrupted = original.interrupt(&context(call), &input()).await.unwrap();
            assert_eq!(interrupted, unsafe_retry);
        }
    }
    for dir in ["original", "replacement"] {
        assert_eq!(fs::read_dir(root.join(dir)).unwrap().count(), 0);
    }
    assert_eq!(fs::read(root.join("ran")).unwrap(), b"xx");
}

#[test]
fn process_restart() {
    const CHILD: &str = "FLEET_WORKSPACE_RESTART_FIXTURE";
    if let Some(path) = std::env::var_os(CHILD) {
        run(first_process(&PathBuf::from(path)));
        return;
    }
    let root = std::env::temp_dir().join(format!("fleet-recovery-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    for dir in ["original", "replacement"] {
        fs::create_dir(root.join(dir)).unwrap();
    }
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "recovery::process_restart"])
        .env(CHILD, &root)
        .status()
        .unwrap();
    assert!(status.success());
    run(restart(&root));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn copied_or_modified_envelopes_are_not_authority() {
    run(async {
        let store = Store::memory().unwrap();
        start(&store, Path::new("/unused")).await;
        let scope = store.tool_access_scope(1.into(), "sealed".into());
        let state = |generation, secret| {
            Sealed::new(
                &store,
                1.into(),
                "sealed".into(),
                vec![(generation, "job".into())],
                secret,
            )
        };
        let first = state(0, &FIXTURE_KEY);
        first.save(b"guest", b"authority").await.unwrap();
        let slot = |generation| scope.clone().nested(vec![(generation, "job".into())]);
        let mut raw = slot(0).state().await.unwrap().unwrap();
        slot(1).checkpoint(&raw, &[], 4096).await.unwrap();
        assert!(state(1, &FIXTURE_KEY).load().await.is_err());
        assert!(state(0, &[8; 32]).load().await.is_err());
        first.save(b"newer", &[]).await.unwrap();
        assert_eq!(first.load().await.unwrap().unwrap().metadata, b"authority");
        slot(0).checkpoint(&raw, &[], 4096).await.unwrap();
        assert_eq!(first.load().await.unwrap().unwrap().state, b"guest");
        *raw.last_mut().unwrap() ^= 1;
        slot(0).checkpoint(&raw, &[], 4096).await.unwrap();
        assert!(first.load().await.is_err());
    });
}
