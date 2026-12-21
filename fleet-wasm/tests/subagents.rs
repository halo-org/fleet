//! Exercises the shipped agent and workspace tools through their component interfaces.

#![cfg(test)]

mod common;

use core::{assert_matches, convert::Infallible, future::ready, pin::pin, time::Duration};
use fleet_core::{
    Agent, AgentId, ClientStore as _, Configured, ConfiguredTool, ContentBlock, Error as _,
    JsonObject, Message, MessageMode, MessageOrigin, ModelOutput, ModelProvenance, ModelResponse,
    ModelUsage, Role, RuntimeStore as _, ToolCall, ToolContext, ToolEvent, ToolKey, ToolOutput,
    ToolResult, Tools as _, ToolsErrorKind,
};
use fleet_kit::{
    AgentCollection as _, AgentsFilter, AgentsQuery, Blobs as _, ChildFilter, Queries as _,
    Revision, RoleStore as _, ToolCalls, ToolCallsState, Workspace, WorkspaceCommand,
    WorkspaceContext, WorkspaceName, WorkspaceProcess, WorkspaceResolution, WorkspaceResolvers,
    WorkspaceWrite, Workspaces,
};
use fleet_store::Store;
use fleet_wasm::{
    Wasm, WasmAgents, WasmBlobs, WasmCapabilities, WasmComponent, WasmError, WasmRegistry,
    WasmRoles, WasmToolCalls, WasmWorkspaceAccess,
};
use fleet_workspaces::AgentWorkspaces;
use futures_util::{Stream, StreamExt as _};
use serde_json::json;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, Mutex, OnceLock},
};

const IMAGE: &[u8] = include_bytes!("../../fleet-store/tests/fixtures/image.png");
const AUDIO: &[u8] = include_bytes!("../../fleet-store/tests/fixtures/audio.wav");
const VIDEO: &[u8] = include_bytes!("../../fleet-store/tests/fixtures/video.mp4");

/// Loads the plugins from `FLEET_TEST_WASM`, or builds them if that is unset.
fn components(wasm: &Wasm) -> (WasmComponent, WasmComponent) {
    static MODULES: OnceLock<[Vec<u8>; 2]> = OnceLock::new();
    let modules = MODULES.get_or_init(|| {
        let directory = std::env::var_os("FLEET_TEST_WASM").map_or_else(build, PathBuf::from);
        ["agents", "tools"].map(|plugin| {
            std::fs::read(directory.join(format!("fleet_plugin_{plugin}.wasm"))).unwrap()
        })
    });
    (
        wasm.compile(&modules[0]).unwrap(),
        wasm.compile(&modules[1]).unwrap(),
    )
}

fn build() -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let target = root.join("target/subagent-fixture");
    let output = Command::new(env!("CARGO"))
        .current_dir(root)
        .args([
            "build",
            "--offline",
            "--locked",
            "-p",
            "fleet-plugin-agents",
            "-p",
            "fleet-plugin-tools",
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

/// Accepts task handles without providing access to other calls.
struct Handles;

type Cancellations = Arc<Mutex<Vec<(WorkspaceContext, String)>>>;

#[derive(Clone)]
struct Providers {
    cancellations: Cancellations,
    registry: WasmRegistry,
    reads: Arc<Mutex<Vec<(WorkspaceContext, String)>>>,
    writes: Arc<Mutex<Vec<(WorkspaceContext, WorkspaceWrite)>>>,
}

impl WorkspaceResolvers for Providers {
    type Error = WasmError;
    fn get(
        &self,
        name: &WorkspaceName,
    ) -> impl Future<Output = Result<Option<Workspace>, Self::Error>> + Send {
        WorkspaceResolvers::get(&self.registry, name)
    }
    fn resolve(
        &self,
        subject: AgentId,
        workspace: &Configured<WorkspaceName>,
    ) -> impl Future<Output = Result<WorkspaceResolution, Self::Error>> + Send {
        self.registry.resolve(subject, workspace)
    }
}

impl Workspaces for Providers {
    type Error = Infallible;
    fn get(
        &self,
        name: &WorkspaceName,
    ) -> impl Future<Output = Result<Option<Workspace>, Self::Error>> + Send {
        ready(Ok(Some(Workspace {
            name: name.clone(),
            extensions: JsonObject::new(),
        })))
    }
    fn open(&self, _: &WorkspaceContext) -> impl Future<Output = Result<(), Self::Error>> + Send {
        ready(Ok(()))
    }
    fn release(
        &self,
        _: &WorkspaceContext,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send {
        ready(Ok(()))
    }
    fn read(
        &self,
        context: &WorkspaceContext,
        path: &str,
        _: u64,
    ) -> impl Future<Output = Result<Vec<u8>, Self::Error>> + Send {
        self.reads
            .lock()
            .unwrap()
            .push((context.clone(), path.into()));
        let bytes = if path == "clip.wav" { AUDIO } else { b"hello" };
        ready(Ok(bytes.to_vec()))
    }
    fn write(
        &self,
        context: &WorkspaceContext,
        write: &WorkspaceWrite,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send {
        self.writes
            .lock()
            .unwrap()
            .push((context.clone(), write.clone()));
        ready(Ok(()))
    }
    fn cancel(
        &self,
        context: &WorkspaceContext,
        id: &str,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send {
        self.cancellations
            .lock()
            .unwrap()
            .push((context.clone(), id.into()));
        ready(Ok(()))
    }

    async fn spawn(
        &self,
        _: &WorkspaceContext,
        is_retry: bool,
        _: &WorkspaceCommand,
    ) -> Result<Box<dyn WorkspaceProcess>, Self::Error> {
        if !is_retry {
            return core::future::pending().await;
        }
        Ok(Box::new(self.clone()))
    }
}

impl WorkspaceProcess for Providers {
    fn send(&self, _: Option<Vec<u8>>) -> futures_util::future::BoxFuture<'_, Result<(), String>> {
        Box::pin(ready(Ok(())))
    }
    fn next(&self) -> futures_util::future::BoxFuture<'_, Result<fleet_kit::ProcessEvent, String>> {
        Box::pin(ready(Ok(fleet_kit::ProcessEvent::Exit(
            fleet_kit::WorkspaceExit::Terminated,
        ))))
    }
}

impl ToolCalls for Handles {
    type Error = Infallible;
    fn bind(&self, _: &str) -> impl Future<Output = Result<(), Self::Error>> + Send {
        ready(Ok(()))
    }
    fn state(
        &self,
        _: Option<Revision>,
        _: &[String],
    ) -> impl Future<Output = Result<ToolCallsState, Self::Error>> + Send {
        core::future::pending()
    }
    fn interrupt(
        &self,
        _: &str,
        _: &[fleet_core::ToolCallId],
    ) -> impl Future<Output = Result<(), Self::Error>> + Send {
        core::future::pending()
    }
}

fn object(value: serde_json::Value) -> JsonObject {
    let serde_json::Value::Object(object) = value else {
        panic!("expected an object")
    };
    object
}
fn configured<N: From<&'static str>>(name: &'static str) -> Configured<N> {
    Configured {
        name: name.into(),
        config: JsonObject::new(),
    }
}
fn context(agent_id: AgentId, tool: &'static str, call: &str) -> ToolContext {
    ToolContext {
        tool: ConfiguredTool::Tool(configured(tool)),
        agent_id,
        call_id: call.into(),
        role_extensions: JsonObject::new(),
    }
}

fn response(output: Vec<ModelOutput>) -> ModelResponse {
    ModelResponse {
        output,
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
    }
}
fn call(id: &str) -> ModelOutput {
    ModelOutput::ToolCall(ToolCall {
        id: id.into(),
        tool: ToolKey::Tool("delegate".into()),
        is_async: true,
        input: JsonObject::new(),
    })
}

fn providers(
    wasm: &Wasm,
    agents_component: &WasmComponent,
    tools_component: &WasmComponent,
    store: &Store,
    reads: &Arc<Mutex<Vec<(WorkspaceContext, String)>>>,
    writes: &Arc<Mutex<Vec<(WorkspaceContext, WorkspaceWrite)>>>,
) -> (WasmRegistry, WasmRegistry, Cancellations) {
    let agent_store = store.clone();
    let role_store = store.clone();
    let blob_store = store.clone();
    let provider = wasm
        .provider(
            agents_component,
            &JsonObject::new(),
            WasmCapabilities {
                agents: Some(WasmAgents::new(move |id, call| {
                    let access = agent_store.agent_access(id);
                    match call {
                        Some(call) => access.for_call(call),
                        None => access,
                    }
                })),
                roles: Some(WasmRoles::new(move |_| role_store.clone()).read_only()),
                blobs: Some(
                    WasmBlobs::new(store.clone())
                        .with_agents(move |id, _| blob_store.agent_blobs(id)),
                ),
                tool_calls: Some(WasmToolCalls::new(|_, _| Handles)),
                ..WasmCapabilities::default()
            },
        )
        .unwrap();
    let registry = WasmRegistry::new();
    registry.insert("renamed", provider.clone()).unwrap();
    registry.insert("alias", provider).unwrap();
    let cancellations = Cancellations::default();
    let providers = Providers {
        cancellations: cancellations.clone(),
        registry: registry.clone(),
        reads: reads.clone(),
        writes: writes.clone(),
    };
    let workspace_store = store.clone();
    let blob_store = store.clone();
    let tools = wasm
        .provider(
            tools_component,
            &JsonObject::new(),
            WasmCapabilities {
                call_state: Some(common::call_state()),
                tool_calls: Some(WasmToolCalls::new(|_, _| Handles)),
                workspace_access: Some(WasmWorkspaceAccess::new(move |agent| {
                    AgentWorkspaces::new(
                        agent,
                        workspace_store.agent_access(agent),
                        workspace_store.clone(),
                        providers.clone(),
                    )
                })),
                blobs: Some(
                    WasmBlobs::new(store.clone())
                        .with_agents(move |id, _| blob_store.agent_blobs(id)),
                ),
                ..WasmCapabilities::default()
            },
        )
        .unwrap();
    let tools_registry = WasmRegistry::new();
    tools_registry.insert("tools", tools).unwrap();

    (registry, tools_registry, cancellations)
}

async fn start(store: &Store) {
    for (name, workspace) in [
        (
            "parent",
            json!({ "name": "native:default", "config": { "cwd": "/repo" } }),
        ),
        (
            "child",
            json!({ "name": "renamed:parent", "config": { "directory": "src" } }),
        ),
    ] {
        let role = Role {
            name: name.into(),
            parameters: BTreeMap::new(),
            model: configured("model"),
            tools: BTreeMap::new(),
            toolkits: BTreeMap::new(),
            system_prompt: String::new(),
            compaction: None,
            extensions: object(json!({ "fleet.workspace": workspace })),
        };
        store.put_role(name, &role, None).await.unwrap();
    }
    store
        .create_agent(
            "create-parent",
            &Agent {
                id: 1.into(),
                role: configured("parent"),
                extensions: JsonObject::new(),
            },
            Some(&Message {
                id: 1.into(),
                origin: MessageOrigin::Client,
                mode: MessageMode::Queue,
                content: vec![],
            }),
        )
        .await
        .unwrap();
    store.consume_messages(1.into(), None, true).await.unwrap();
    store
        .append_model_response(1.into(), 0.into(), true, &response(vec![call("drive")]))
        .await
        .unwrap();
}

async fn queued_child(store: &Store) -> AgentId {
    loop {
        let changed = store.agent_scopes_changed();
        let page = store
            .agents(AgentsQuery {
                filter: AgentsFilter::Children(1.into(), None, ChildFilter::All),
                ..AgentsQuery::default()
            })
            .await
            .unwrap();
        if let Some(child) = page.agents.first() {
            let state = store.agent_state(child.id).await.unwrap().unwrap();
            if state.latest_event.is_none()
                && !store
                    .messages(child.id, None)
                    .await
                    .unwrap()
                    .value
                    .is_empty()
            {
                break child.id;
            }
        }
        changed.await;
    }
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

#[test]
fn bash_repeats_a_detach_if_the_host_did_not_record_it() {
    let wasm = Wasm::new().unwrap();
    let (agents, tools) = components(&wasm);
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let store = Store::memory().unwrap();
            start(&store).await;
            let (_, registry, cancellations) = providers(
                &wasm,
                &agents,
                &tools,
                &store,
                &Arc::default(),
                &Arc::default(),
            );
            let context = context(1.into(), "tools:bash", "drive");
            let input = object(json!({ "command": "sleep 30", "background_after_ms": 0 }));
            let first_event = async |is_retry| {
                let mut events = pin!(registry.execute(&context, is_retry, &input));
                events.next().await.unwrap().unwrap()
            };

            let first = first_event(false).await;
            let mut role = store.role(&"parent".into()).await.unwrap().unwrap();
            role.role.extensions.clear();
            store
                .put_role("edit", &role.role, Some(role.version))
                .await
                .unwrap();
            let retry = first_event(true).await;
            let interrupted = registry.interrupt(&context, &input).await.unwrap();

            assert!(interrupted.is_error);
            let calls = cancellations.lock().unwrap().clone();
            let [(target, id)] = calls.as_slice() else {
                panic!("expected one cancellation");
            };
            assert_eq!(target.workspace.name.as_ref(), "native:default");
            assert_eq!(target.workspace.config["cwd"], "/repo");
            assert_eq!(id, "00000000000000000000000000000001:drive");

            assert!(matches!(first, ToolEvent::Detached(_)));
            assert_eq!(retry, first);
        });
}

#[test]
fn read_resolves_blob_uris_without_workspace_io() {
    let wasm = Wasm::new().unwrap();
    let (agents, tools) = components(&wasm);
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let store = Store::memory().unwrap();
            start(&store).await;
            let reads = Arc::new(Mutex::new(Vec::new()));
            let writes = Arc::new(Mutex::new(Vec::new()));
            let (_, tools, _) = providers(&wasm, &agents, &tools, &store, &reads, &writes);
            let context = context(1.into(), "tools:read", "read");
            let blobs = store.agent_blobs(1.into());
            for (media_type, bytes) in [("video/mp4", VIDEO), ("audio/wav", AUDIO), ("image/png", IMAGE)] {
                let (id, _) = blobs.put(media_type, bytes).await.unwrap();
                let input = object(json!({ "path": fleet_kit::blob_uri(id) }));
                let output = tool_output(tools.execute(&context, false, &input)).await.unwrap();

                assert!(!output.is_error);
                assert_matches!(output.content.as_slice(), [ContentBlock::Text(_), ContentBlock::Attachment(file)]
                    if file.blob_id == id && file.media_type == media_type && file.name.is_none());
            }

            let (id, _) = blobs.put("text/plain", b"blob text").await.unwrap();
            let input = object(json!({ "path": fleet_kit::blob_uri(id) }));
            let output = tool_output(tools.execute(&context, false, &input)).await.unwrap();
            assert_eq!(output.content, [ContentBlock::Text("blob text".into())]);

            let (large, _) = blobs.put("text/plain", &vec![b'x'; 65_537]).await.unwrap();
            for (path, reason) in [
                ("fleet://blob/01", "must be a fleet://blob/<decimal> URI"),
                ("fleet://blob/1?x", "must be a fleet://blob/<decimal> URI"),
                ("fleet://blob/2", "not available to this agent"),
                (&fleet_kit::blob_uri(large), "exceeds the text read limit"),
            ] {
                let input = object(json!({ "path": path }));
                let output = tool_output(tools.execute(&context, false, &input)).await.unwrap();
                assert!(output.is_error);
                assert_matches!(output.content.as_slice(), [ContentBlock::Text(text)] if text.contains(reason));
            }
            assert!(reads.lock().unwrap().is_empty());
            assert!(writes.lock().unwrap().is_empty());
        });
}

#[test]
fn parent_workspace_on_root_returns_tool_errors() {
    let wasm = Wasm::new().unwrap();
    let (agents_component, tools_component) = components(&wasm);
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let store = Store::memory().unwrap();
            start(&store).await;
            store
                .create_agent(
                    "create-root",
                    &Agent {
                        id: 2.into(),
                        role: configured("child"),
                        extensions: JsonObject::new(),
                    },
                    None,
                )
                .await
                .unwrap();
            let reads = Arc::new(Mutex::new(Vec::new()));
            let writes = Arc::new(Mutex::new(Vec::new()));
            let (_, tools, _) = providers(&wasm, &agents_component, &tools_component, &store, &reads, &writes);

            let (id, _) = store.agent_blobs(1.into()).put("video/mp4", VIDEO).await.unwrap();
            let context = context(2.into(), "tools:read", "video");
            let input = object(json!({ "path": fleet_kit::blob_uri(id) }));
            let output = tool_output(tools.execute(&context, false, &input)).await.unwrap();
            assert_matches!(output.content.as_slice(), [_, ContentBlock::Attachment(file)] if file.blob_id == id);

            for (name, input) in [
                ("tools:bash", json!({ "command": "pwd" })),
                ("tools:read", json!({ "path": "file" })),
                ("tools:write", json!({ "path": "file", "content": "hello" })),
                (
                    "tools:edit",
                    json!({
                        "path": "file",
                        "edits": [{ "old": "hello", "new": "world" }],
                    }),
                ),
            ] {
                let context = self::context(2.into(), name, name);
                let output = tool_output(tools.execute(&context, false, &object(input)))
                    .await
                    .unwrap();

                assert!(output.is_error);
                assert_eq!(
                    output.content,
                    [ContentBlock::Text(
                        concat!(
                            "No workspace is available for this agent, so tools that require a workspace cannot run.\n\n",
                            "Details: could not resolve workspace: agent has no parent"
                        )
                        .into()
                    )]
                );
            }
            assert!(reads.lock().unwrap().is_empty());
        });
}

#[test]
fn workspace_agent_lookup_failures_remain_provider_errors() {
    let wasm = Wasm::new().unwrap();
    let (agents_component, tools_component) = components(&wasm);
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let store = Store::memory().unwrap();
            let reads = Arc::new(Mutex::new(Vec::new()));
            let writes = Arc::new(Mutex::new(Vec::new()));
            let (_, tools, _) = providers(
                &wasm,
                &agents_component,
                &tools_component,
                &store,
                &reads,
                &writes,
            );
            let context = self::context(1.into(), "tools:read", "read");

            let error =
                tool_output(tools.execute(&context, false, &object(json!({ "path": "file" }))))
                    .await
                    .unwrap_err();
            let kind: ToolsErrorKind = error.kind();

            assert_eq!(kind, ToolsErrorKind::Other);
            assert!(error.to_string().contains("could not read workspace agent"));
            assert!(reads.lock().unwrap().is_empty());
        });
}

/// Hold the store and child fixed and vary only the number of live, waiting executions.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "local RSS probe"]
fn live_owner_cost() {
    fn rss() -> u64 {
        std::fs::read_to_string("/proc/self/smaps_rollup")
            .unwrap()
            .lines()
            .find(|line| line.starts_with("Rss:"))
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap()
    }
    let wasm = Wasm::new().unwrap();
    let (agents, tools) = components(&wasm);
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let store = Store::memory().unwrap();
            start(&store).await;
            let (registry, _, _) = providers(
                &wasm,
                &agents,
                &tools,
                &store,
                &Arc::default(),
                &Arc::default(),
            );
            let mut attempts = Vec::new();
            for n in [1, 32, 128] {
                while attempts.len() < n {
                    let registry = registry.clone();
                    attempts.push(tokio::spawn(async move {
                        let ctx = context(1.into(), "renamed:oneshot_agent_async", "drive");
                        let input = object(json!({ "role": "child", "prompt": "Wait" }));
                        tool_output(registry.execute(&ctx, true, &input))
                            .await
                            .unwrap()
                    }));
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
                assert!(attempts.iter().all(|attempt| !attempt.is_finished()));
                eprintln!("{n} waiting: {} KiB", rss());
            }
            let child = queued_child(&store).await;
            store.consume_messages(child, None, true).await.unwrap();
            store
                .append_model_response(
                    child,
                    0.into(),
                    true,
                    &response(vec![ModelOutput::Text("done".into())]),
                )
                .await
                .unwrap();
            for attempt in attempts {
                assert_eq!(
                    attempt.await.unwrap().content,
                    [ContentBlock::Text("done".into())]
                );
            }
            eprintln!("released: {} KiB", rss());
        });
}

#[test]
fn delegation_retries_and_parent_resolution_ignore_provider_names() {
    let wasm = Wasm::new().unwrap();
    let (agents_component, tools_component) = components(&wasm);
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            tokio::time::timeout(Duration::from_secs(15), async {
                let store = Store::memory().unwrap();
                start(&store).await;
                let reads = Arc::new(Mutex::new(Vec::new()));
                let writes = Arc::new(Mutex::new(Vec::new()));
                let (registry, tools_registry, _) = providers(
                    &wasm,
                    &agents_component,
                    &tools_component,
                    &store,
                    &reads,
                    &writes,
                );
                let context = self::context(1.into(), "renamed:oneshot_agent", "drive");
                let input = object(json!({ "role": "child", "prompt": "Read the file" }));
                let (output, child) = futures_util::future::join(
                    tool_output(registry.execute(&context, false, &input)),
                    async {
                        let child = queued_child(&store).await;
                        let context = self::context(child, "tools:read", "read");
                        let output = tool_output(tools_registry.execute(
                            &context,
                            false,
                            &object(json!({ "path": "file" })),
                        ))
                        .await
                        .unwrap();
                        assert!(!output.is_error);
                        store.consume_messages(child, None, true).await.unwrap();
                        store
                            .append_model_response(
                                child,
                                0.into(),
                                true,
                                &response(vec![call("server"), ModelOutput::Text("Done".into())]),
                            )
                            .await
                            .unwrap();
                        child
                    },
                )
                .await;
                let output = output.unwrap();
                assert_eq!(output.content, [ContentBlock::Text("Done".into())]);
                assert_eq!(output.structured_content, None);
                let retry = tool_output(registry.execute(
                    &ToolContext {
                        tool: ConfiguredTool::Tool(configured("alias:oneshot_agent")),
                        ..context
                    },
                    true,
                    &input,
                ))
                .await
                .unwrap();
                assert_eq!(retry, output);
                let (workspace, path) = reads.lock().unwrap().first().unwrap().clone();
                assert_eq!(workspace.agent_id, child);
                assert_eq!(workspace.id, 1.into());
                assert_eq!(
                    workspace.workspace.config,
                    object(json!({ "cwd": "/repo" }))
                );
                assert_eq!(path, "src/file");
                store
                    .append_tool_result(
                        1.into(),
                        &ToolResult {
                            call_id: "drive".into(),
                            output,
                        },
                    )
                    .await
                    .unwrap();
                store.reconcile_agent_scopes().await.unwrap();
                let state = store.agent_state(child).await.unwrap().unwrap();
                assert!(state.interrupt_intent);
            })
            .await
            .unwrap();
        });
}

async fn read_audio(registry: &WasmRegistry) -> fleet_core::BlobId {
    let context = context(1.into(), "tools:read", "read");
    let input = object(json!({ "path": "clip.wav" }));
    let output = tool_output(registry.execute(&context, false, &input))
        .await
        .unwrap();
    let [ContentBlock::Text(_), ContentBlock::Attachment(clip)] = output.content.as_slice() else {
        panic!("expected a recording: {output:?}");
    };
    assert_eq!(clip.media_type, "audio/wav");
    assert_eq!(clip.name.as_deref(), Some("clip.wav"));
    clip.blob_id
}

#[test]
fn delegation_attaches_explicit_media_and_returns_text() {
    let wasm = Wasm::new().unwrap();
    let (agents_component, tools_component) = components(&wasm);
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            tokio::time::timeout(Duration::from_secs(15), async {
                let store = Store::memory().unwrap();
                start(&store).await;
                let (id, _) = store
                    .agent_blobs(1.into())
                    .put("image/png", IMAGE)
                    .await
                    .unwrap();
                let uri = fleet_kit::blob_uri(id);
                let reads = Arc::new(Mutex::new(Vec::new()));
                let writes = Arc::new(Mutex::new(Vec::new()));
                let (registry, tools_registry, _) = providers(
                    &wasm,
                    &agents_component,
                    &tools_component,
                    &store,
                    &reads,
                    &writes,
                );
                let clip = read_audio(&tools_registry).await;
                let context = self::context(1.into(), "renamed:oneshot_agent", "drive");
                let input = object(json!({
                    "role": "child",
                    "prompt": "Crop the image",
                    "attachments": [uri, fleet_kit::blob_uri(clip)],
                }));
                let text = format!("Cropped: ![result]({uri}). Also {id}.");

                let (output, ()) = futures_util::future::join(
                    tool_output(registry.execute(&context, false, &input)),
                    async {
                        let child = queued_child(&store).await;
                        let messages = store.messages(child, None).await.unwrap().value;
                        let expected = [
                            ContentBlock::Text("Crop the image".into()),
                            ContentBlock::Attachment(fleet_core::Attachment {
                                blob_id: id,
                                media_type: "image/png".into(),
                                name: None,
                            }),
                            ContentBlock::Attachment(fleet_core::Attachment {
                                blob_id: clip,
                                media_type: "audio/wav".into(),
                                name: None,
                            }),
                        ];
                        assert_matches!(messages.as_slice(), [fleet_kit::MessageRecord::Pending { message, .. }]
                            if message.content == expected);
                        let context = self::context(child, "tools:write", "write");
                        let bare = object(json!({ "path": "image.png", "blob": id.to_string() }));
                        assert!(
                            tool_output(tools_registry.execute(&context, false, &bare))
                                .await
                                .unwrap()
                                .is_error
                        );
                        let input = object(json!({ "path": "image.png", "blob": uri }));
                        let events = tools_registry.execute(&context, false, &input);
                        let output = tool_output(events).await.unwrap();
                        assert!(!output.is_error);
                        let (workspace, write) = writes.lock().unwrap().first().unwrap().clone();
                        assert_eq!(workspace.agent_id, child);
                        assert_eq!(
                            write,
                            WorkspaceWrite {
                                path: "src/image.png".into(),
                                content: IMAGE.to_vec(),
                                expected: None,
                                create_parents: true,
                            }
                        );
                        store.consume_messages(child, None, true).await.unwrap();
                        store
                            .append_model_response(
                                child,
                                0.into(),
                                true,
                                &response(vec![ModelOutput::Text(text.clone())]),
                            )
                            .await
                            .unwrap();
                    },
                )
                .await;

                assert_eq!(output.unwrap().content, [ContentBlock::Text(text)]);
            })
            .await
            .unwrap();
        });
}

#[test]
fn delegation_rejects_unavailable_images() {
    let wasm = Wasm::new().unwrap();
    let (agents_component, tools_component) = components(&wasm);
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let store = Store::memory().unwrap();
            start(&store).await;
            let (id, _) = store
                .agent_blobs(1.into())
                .put("text/plain", b"text")
                .await
                .unwrap();
            let reads = Arc::new(Mutex::new(Vec::new()));
            let writes = Arc::new(Mutex::new(Vec::new()));
            let (registry, _, _) = providers(
                &wasm,
                &agents_component,
                &tools_component,
                &store,
                &reads,
                &writes,
            );
            let context = self::context(1.into(), "renamed:oneshot_agent", "drive");

            let (image, _) = store
                .agent_blobs(1.into())
                .put("image/png", IMAGE)
                .await
                .unwrap();
            for reference in [
                &image.to_string(),
                "fleet://blob/2",
                "image",
                &fleet_kit::blob_uri(id),
            ] {
                let input = object(json!({
                    "role": "child",
                    "prompt": "Crop the image",
                    "images": [reference],
                }));
                let output = tool_output(registry.execute(&context, false, &input))
                    .await
                    .unwrap();

                assert!(output.is_error);
                assert_eq!(
                    output.content,
                    [ContentBlock::Text(format!(
                        "Attachment {reference} is unavailable."
                    ))]
                );
            }
        });
}
