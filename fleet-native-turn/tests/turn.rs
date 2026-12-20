//! Offline end-to-end tests with Fleet's host and tools plugins.

#![cfg(test)]
#![cfg(unix)]

use core::{assert_matches, error::Error, future, time::Duration};
use fleet_core::{
    Agent, AgentId, ClientStore as _, Configured, ContentBlock, ErrorHandler, Event, EventPayload,
    IdleHandler, JsonObject, Message, MessageMode, MessageOrigin, ModelOutput, ModelProvenance,
    ModelReasoning, ModelResponse, ModelUsage, Role, RoleParameter, RoleParameterTarget, RoleTool,
    RoleToolkit, RuntimeStore as _, ToolCall, ToolKey, TurnEnd,
};
use fleet_kit::{CallState, Extension as _, RoleStore as _, RoleWorkspace};
use fleet_native_turn::Native;
use fleet_store::{Store, StoreError, ToolAccessScope};
use fleet_wasm::{
    Wasm, WasmCallState, WasmCapabilities, WasmComponent, WasmMount, WasmRegistry,
    WasmWorkspaceAccess,
};
use fleet_workspaces::AgentWorkspaces;
use futures_util::TryStreamExt as _;
use serde_json::json;
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::OnceLock,
};
use tempfile::TempDir;

struct Checkpoint(ToolAccessScope);

impl CallState for Checkpoint {
    type Error = StoreError;

    async fn get(&self) -> Result<Option<Vec<u8>>, StoreError> {
        self.0.state().await
    }

    async fn checkpoint(&self, bytes: &[u8]) -> Result<(), StoreError> {
        self.0.checkpoint(bytes, &[], 65_536).await
    }
}

fn plugins() -> &'static (Wasm, WasmComponent, WasmComponent) {
    static PLUGINS: OnceLock<(Wasm, WasmComponent, WasmComponent)> = OnceLock::new();
    PLUGINS.get_or_init(|| {
        let directory = std::env::var_os("FLEET_TEST_WASM").map_or_else(
            || {
                let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
                let target = root.join("target/native-fixture");
                let status = Command::new(env!("CARGO"))
                    .current_dir(root)
                    .args([
                        "build",
                        "--locked",
                        "--target",
                        "wasm32-unknown-unknown",
                        "-p",
                        "fleet-plugin-host",
                        "-p",
                        "fleet-plugin-tools",
                        "--config",
                        "profile.dev.opt-level=1",
                        "--target-dir",
                    ])
                    .arg(&target)
                    .status()
                    .unwrap();
                assert!(status.success());
                target.join("wasm32-unknown-unknown/debug")
            },
            PathBuf::from,
        );
        let wasm = Wasm::new().unwrap();
        let compile = |name| {
            wasm.compile(&fs::read(directory.join(name)).unwrap())
                .unwrap()
        };
        let host = compile("fleet_plugin_host.wasm");
        let tools = compile("fleet_plugin_tools.wasm");
        (wasm, host, tools)
    })
}

struct Idle;

impl IdleHandler for Idle {
    fn on_idle(&self) -> impl Future<Output = ()> + Send {
        future::ready(())
    }
}

struct Errors;

impl ErrorHandler for Errors {
    fn handle_error<E: Error>(&self, error: E) -> impl Future<Output = ()> + Send {
        eprintln!("{error}");
        let mut source = error.source();
        while let Some(cause) = source {
            eprintln!("  {cause}");
            source = cause.source();
        }
        future::ready(())
    }

    fn handle_error_with_backoff<E: Error>(
        &self,
        error: E,
        _: u32,
    ) -> impl Future<Output = ()> + Send {
        let message = format!("unexpected retry: {error}");
        async move { panic!("{message}") }
    }
}

fn message(id: u128, text: &str) -> Message {
    Message {
        id: id.into(),
        origin: MessageOrigin::Client,
        mode: MessageMode::Queue,
        content: vec![ContentBlock::Text(text.into())],
    }
}

fn configured<N: for<'a> From<&'a str>>(name: &str) -> Configured<N> {
    Configured {
        name: name.into(),
        config: JsonObject::new(),
    }
}

struct Fixture {
    store: Store,
    cwd: TempDir,
    state: TempDir,
}

impl Fixture {
    async fn new(mode: &str) -> Self {
        let store = Store::memory().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let mut extensions = JsonObject::new();
        RoleWorkspace {
            name: "host:default".into(),
            config: json!({"cwd": cwd.path()}).as_object().unwrap().clone(),
            id: None,
        }
        .insert(&mut extensions)
        .unwrap();
        let role = Role {
            name: "tester".into(),
            system_prompt: "Work locally.".into(),
            model: configured("native:sim"),
            compaction: None,
            parameters: BTreeMap::from([(
                "length".into(),
                RoleParameter {
                    target: RoleParameterTarget::Tool("limited".into(), vec!["read_limit".into()]),
                    extensions: JsonObject::new(),
                },
            )]),
            tools: BTreeMap::from([
                (
                    "limited".into(),
                    RoleTool {
                        tool: configured("tools:read"),
                        is_hidden: false,
                    },
                ),
                (
                    "secret".into(),
                    RoleTool {
                        tool: configured("tools:write"),
                        is_hidden: true,
                    },
                ),
            ]),
            toolkits: BTreeMap::from([(
                "files".into(),
                RoleToolkit {
                    toolkit: configured("tools:default"),
                    is_hidden: false,
                },
            )]),
            extensions,
        };
        let agent = Agent {
            id: 1.into(),
            role: Configured {
                name: role.name.clone(),
                config: json!({"length": 2}).as_object().unwrap().clone(),
            },
            extensions: JsonObject::new(),
        };
        store.put_role("role", &role, None).await.unwrap();
        store
            .create_agent("create", &agent, Some(&message(1, mode)))
            .await
            .unwrap();
        Self {
            store,
            cwd,
            state: tempfile::tempdir().unwrap(),
        }
    }

    async fn run(&self, approved: &Path) -> Vec<EventPayload> {
        let (wasm, host, tools) = plugins();
        let hosts = WasmRegistry::new();
        let filesystem = vec![
            WasmMount {
                host_path: self.cwd.path().into(),
                guest_path: self.cwd.path().to_str().unwrap().into(),
                read_only: false,
            },
            WasmMount {
                host_path: self.state.path().into(),
                guest_path: "/state".into(),
                read_only: false,
            },
        ];
        let provider = wasm
            .provider(
                host,
                &JsonObject::new(),
                WasmCapabilities {
                    filesystem,
                    ..WasmCapabilities::default()
                },
            )
            .unwrap();
        hosts.insert("host", provider).unwrap();
        let store = self.store.clone();
        let workspaces = move |agent: AgentId| {
            AgentWorkspaces::new(
                agent,
                store.agent_access(agent),
                store.clone(),
                hosts.clone(),
            )
        };
        let checkpoints = self.store.clone();
        let registry = WasmRegistry::new();
        let provider = wasm
            .provider(
                tools,
                &JsonObject::new(),
                WasmCapabilities {
                    workspace_access: Some(WasmWorkspaceAccess::new(workspaces.clone())),
                    call_state: Some(WasmCallState::new(move |agent, call| {
                        Checkpoint(checkpoints.tool_access_scope(agent, call))
                    })),
                    ..WasmCapabilities::default()
                },
            )
            .unwrap();
        registry.insert("tools", provider).unwrap();
        let driver = Native {
            program: std::env::var_os("FLEET_TEST_PYTHON")
                .map_or_else(|| PathBuf::from("/usr/bin/python3"), PathBuf::from),
            args: vec![
                "-I".into(),
                concat!(env!("CARGO_MANIFEST_DIR"), "/tests/harness.py").into(),
            ],
            cwd: approved.into(),
            workspaces,
        };
        let run = fleet_core::run_with_driver(
            Idle,
            Errors,
            &self.store,
            &self.store,
            &registry,
            &registry,
            driver,
        );
        tokio::time::timeout(Duration::from_secs(15), run)
            .await
            .unwrap();
        registry.shutdown().await;
        drop(registry);
        let state = self.store.agent_state(1.into()).await.unwrap().unwrap();
        let mut events: Vec<Event> = self
            .store
            .events(1.into(), state.latest_event.unwrap(), None)
            .try_collect()
            .await
            .unwrap();
        events.reverse();
        events.into_iter().map(|event| event.payload).collect()
    }
}

#[tokio::test]
async fn calls_are_committed_in_order_and_the_next_turn_replays_them() {
    let f = Fixture::new("work").await;
    f.store
        .send_message("next", 1.into(), &message(2, "follow"))
        .await
        .unwrap();
    let events = f.run(f.cwd.path()).await;
    let [
        EventPayload::Input(..),
        EventPayload::ModelResponse(write),
        EventPayload::ToolResult(saved),
        EventPayload::ModelResponse(limited),
        EventPayload::ToolResult(short),
        EventPayload::ModelResponse(_),
        EventPayload::ToolResult(read),
        EventPayload::ModelResponse(reply),
        EventPayload::TurnEnd(TurnEnd::Completed),
        EventPayload::Input(..),
        EventPayload::ModelResponse(next),
        EventPayload::TurnEnd(TurnEnd::Completed),
    ] = events.as_slice()
    else {
        panic!("{events:?}")
    };
    let [ModelOutput::Text(text), ModelOutput::ToolCall(call)] = write.output.as_slice() else {
        panic!()
    };
    assert_eq!(text, "Writing");
    assert_eq!(call.id, saved.call_id);
    assert_eq!(call.tool, ToolKey::Toolkit("files".into(), "write".into()));
    assert_eq!(call.input["content"], "hello");
    assert_eq!(limited.provenance.provider_id, "native");
    assert!(short.output.is_error);
    assert_eq!(read.output.content, [ContentBlock::Text("hello".into())]);
    assert_eq!(reply.output, [ModelOutput::Text("hello".into())]);
    assert_eq!(next.output, [ModelOutput::Text("remembered".into())]);
}

#[tokio::test]
async fn failed_exit_stalls_then_a_new_runtime_resumes_after_the_write() {
    let f = Fixture::new("crash").await;
    let first = f.run(f.cwd.path()).await;
    assert_matches!(
        first.as_slice(),
        [
            EventPayload::Input(..),
            EventPayload::ModelResponse(_),
            EventPayload::ToolResult(_)
        ]
    );
    assert!(
        f.store
            .agent_state(1.into())
            .await
            .unwrap()
            .unwrap()
            .is_stalled
    );
    let path = f.cwd.path().join("note");
    assert_eq!(fs::read_to_string(&path).unwrap(), "once");
    fs::write(&path, "changed").unwrap();
    f.store.resume_agent("resume", 1.into()).await.unwrap();
    let resumed = f.run(f.cwd.path()).await;
    assert_eq!(&resumed[..3], first);
    assert_matches!(&resumed[3..], [EventPayload::ModelResponse(response), EventPayload::TurnEnd(TurnEnd::Completed)] if response.output == [ModelOutput::Text("recovered".into())]);
    assert_eq!(fs::read_to_string(path).unwrap(), "changed");
}

#[tokio::test]
async fn malformed_output_and_unapproved_workspaces_do_not_complete_turns() {
    for mode in ["malformed", "work"] {
        let f = Fixture::new(mode).await;
        let approved = if mode == "work" {
            f.state.path()
        } else {
            f.cwd.path()
        };
        let events = f.run(approved).await;
        assert_matches!(events.as_slice(), [EventPayload::Input(..)]);
        assert!(
            f.store
                .agent_state(1.into())
                .await
                .unwrap()
                .unwrap()
                .is_stalled
        );
        assert!(!f.cwd.path().join("note").exists());
    }
}

#[tokio::test]
async fn a_prepared_write_from_another_provider_reconciles_before_launch() {
    let f = Fixture::new("switch").await;
    fs::write(f.cwd.path().join("note"), "kept").unwrap();
    let response = ModelResponse {
        output: vec![
            ModelOutput::Reasoning(ModelReasoning {
                content: None,
                redacted_content: Some("opaque".into()),
                attestation: None,
            }),
            ModelOutput::Text("writing".into()),
            ModelOutput::ToolCall(ToolCall {
                id: "native-2".into(),
                tool: ToolKey::Toolkit("files".into(), "write".into()),
                input: json!({"path": "note", "content": "overwrite"})
                    .as_object()
                    .unwrap()
                    .clone(),
                is_async: false,
            }),
        ],
        provenance: ModelProvenance {
            provider_id: "previous".into(),
            model_id: "old".into(),
        },
        usage: ModelUsage {
            input: 1,
            output: 1,
            cache_read: 0,
            cache_write: 0,
            context: 2,
        },
        continuation_token: Some("opaque".into()),
    };
    f.store
        .consume_messages(1.into(), None, true)
        .await
        .unwrap();
    f.store
        .append_model_response(1.into(), 0.into(), false, &response)
        .await
        .unwrap();
    f.store
        .prepare_tool_call(1.into(), &"native-2".into())
        .await
        .unwrap();

    let events = f.run(f.cwd.path()).await;
    assert_eq!(events[1], EventPayload::ModelResponse(response));
    assert_matches!(&events[2], EventPayload::ToolResult(result) if result.output.is_error);
    assert_matches!(&events[5], EventPayload::ModelResponse(response) if response.output == [ModelOutput::Text("kept".into())]);
    assert_eq!(events[6], EventPayload::TurnEnd(TurnEnd::Completed));
}

#[tokio::test]
async fn an_interrupt_drops_the_waiting_process() {
    plugins();
    let f = Fixture::new("interrupt").await;
    let interrupt = async {
        while !f.cwd.path().join("waiting").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        f.store
            .interrupt_agent("stop", 1.into(), false, None)
            .await
            .unwrap();
    };
    let (events, ()) = tokio::time::timeout(Duration::from_secs(25), async {
        tokio::join!(f.run(f.cwd.path()), interrupt)
    })
    .await
    .unwrap();
    assert_matches!(
        events.as_slice(),
        [
            EventPayload::Input(..),
            EventPayload::TurnEnd(TurnEnd::Interrupted)
        ]
    );
}
