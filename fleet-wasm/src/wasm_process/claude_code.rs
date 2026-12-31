//! Test-only workspace with process group cleanup.
#![expect(
    clippy::unused_async_trait_impl,
    reason = "test doubles for the isolated Claude Code fixture"
)]
use crate::{
    Wasm, WasmBlobs, WasmCapabilities, WasmError, WasmMount, WasmRegistry, WasmWorkspaceAccess,
    bindings::process,
};
use core::error::Error;
use fleet_core::{
    Agent, AgentId, Attachment, ClientStore as _, Configured, ContentBlock, ErrorHandler,
    EventPayload, IdleHandler, JsonObject, Message, MessageMode, MessageOrigin, ModelContext,
    ModelContinuation, ModelInput, ModelOutput, ModelProvenance, ModelResponse, ModelResponseChunk,
    ModelUsage, Models as _, ModelsErrorKind, Role, RoleTool, RuntimeStore as _, Tool, ToolCall,
    ToolContext, ToolEvent, ToolKey, ToolName, ToolOutput, ToolResult, Toolkit, ToolkitName, Tools,
    TurnEnd,
};
use fleet_kit::{
    Blobs as _, ProcessEvent, RoleStore as _, WorkspaceAccess, WorkspaceBinding, WorkspaceCommand,
    WorkspaceContext, WorkspaceProcess, WorkspaceWrite, Workspaces as _,
};
use fleet_store::Store;
use futures_util::{Stream, StreamExt as _, TryStreamExt as _, future::BoxFuture, stream};
use serde_json::json;
use std::{collections::BTreeMap, env, fs, io::Read as _, os::unix::net::UnixStream};
use tokio::{
    sync::mpsc,
    time::{Duration, timeout},
};

#[derive(Clone)]
struct Fixed {
    host: WasmRegistry,
    binding: WorkspaceBinding,
    store: Store,
    cancelled: mpsc::UnboundedSender<()>,
}

struct Child {
    child: super::WasmChild,
    store: Store,
}

impl WorkspaceProcess for Child {
    fn send(&self, data: Option<Vec<u8>>) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            if data.as_deref() == Some(b"\n")
                && !std::path::Path::new("crashed").exists()
                && matches!(
                    latest(&self.store).await.as_slice(),
                    [EventPayload::ToolResult(_), EventPayload::ToolResult(_)]
                )
            {
                let mut response = [0];
                UnixStream::connect("restart.sock")
                    .unwrap()
                    .read_exact(&mut response)
                    .unwrap();
                assert_eq!(response, [1]);
                fs::write("crashed", []).unwrap();
            }
            self.child.send(data).await
        })
    }

    fn next(&self) -> BoxFuture<'_, Result<ProcessEvent, String>> {
        self.child.next()
    }
}

async fn latest(store: &Store) -> Vec<EventPayload> {
    store
        .events(42.into(), u128::MAX.into(), None)
        .take(2)
        .map_ok(|e| e.payload)
        .try_collect()
        .await
        .unwrap()
}

impl WorkspaceAccess for Fixed {
    type Error = WasmError;

    async fn open(&self) -> Result<WorkspaceBinding, WasmError> {
        self.host.open(&self.binding.context).await?;
        Ok(self.binding.clone())
    }

    async fn spawn(
        &self,
        binding: &WorkspaceBinding,
        retry: bool,
        command: &WorkspaceCommand,
    ) -> Result<Box<dyn WorkspaceProcess>, WasmError> {
        assert_eq!(binding, &self.binding);
        assert!(!retry && command.pipe_stdin && command.env.is_empty() && command.cwd.is_none());
        assert_eq!(command.program, "node");
        assert_eq!(command.timeout_ms, None);
        let [file] = command.args.as_slice() else {
            panic!("expected one bundle")
        };
        assert!(file.starts_with("fleet-claude-code-") && !file.contains('/'));
        let child = super::Process::spawn_group(process::Command {
            program: command.program.clone(),
            args: command.args.clone(),
            cwd: Some(env::var("HOME").unwrap() + "/private"),
            inherit_env: true,
            env: Vec::new(),
            pipe_stdin: true,
            timeout_ms: command.timeout_ms,
            output_limit: command.output_limit,
        })
        .unwrap();
        Ok(Box::new(Child {
            child,
            store: self.store.clone(),
        }))
    }

    async fn read(&self, _: &WorkspaceBinding, _: &str, _: u64) -> Result<Vec<u8>, WasmError> {
        panic!("no file access")
    }

    async fn write(
        &self,
        binding: &WorkspaceBinding,
        file: &WorkspaceWrite,
    ) -> Result<(), WasmError> {
        assert_eq!(binding, &self.binding);
        self.host.write(&binding.context, file).await
    }

    async fn cancel(&self, binding: &WorkspaceBinding, id: &str) -> Result<(), WasmError> {
        assert_eq!(binding, &self.binding);
        self.host.cancel(&self.binding.context, id).await?;
        self.cancelled.send(()).unwrap_or_default();
        Ok(())
    }
}

fn providers(store: &Store) -> (WasmRegistry, WasmRegistry, mpsc::UnboundedReceiver<()>) {
    assert_eq!(env::var("ANTHROPIC_API_KEY").unwrap(), "dummy");
    assert!(
        env::var("ANTHROPIC_BASE_URL")
            .unwrap()
            .starts_with("http://127.0.0.1:")
    );
    let network = fs::read_to_string("/proc/net/dev").unwrap();
    assert_eq!(network.lines().skip(2).count(), 1);
    assert!(network.contains("lo:"));
    let home = std::path::PathBuf::from(env::var("HOME").unwrap());
    let wasm = Wasm::new().unwrap();
    let modules = env::var("FLEET_TEST_WASM").unwrap();
    let compile = |name: &str| {
        wasm.compile(&fs::read(format!("{modules}/{name}.wasm")).unwrap())
            .unwrap()
    };
    let path = home.join("private");
    let cwd = path.to_str().unwrap();
    let host = WasmRegistry::new();
    let capabilities = WasmCapabilities {
        filesystem: vec![
            WasmMount {
                host_path: path.clone(),
                guest_path: cwd.into(),
                read_only: false,
            },
            WasmMount {
                host_path: home.join("state"),
                guest_path: "/state".into(),
                read_only: false,
            },
        ],
        ..WasmCapabilities::default()
    };
    let provider = wasm
        .provider(
            &compile("fleet_plugin_host"),
            &JsonObject::new(),
            capabilities,
        )
        .unwrap();
    host.insert("host", provider).unwrap();
    let principal = 999.into();
    let (cancelled, receiver) = mpsc::unbounded_channel();
    let fixed = Fixed {
        cancelled,
        host,
        store: store.clone(),
        binding: WorkspaceBinding {
            context: WorkspaceContext {
                workspace: Configured {
                    name: "host:default".into(),
                    config: json!({"cwd": cwd}).as_object().unwrap().clone(),
                },
                id: 777.into(),
                agent_id: principal,
            },
            directory: None,
        },
    };
    let access = WasmWorkspaceAccess::provider(move || Some(fixed.clone()));
    let component = compile("fleet_plugin_claude_code");
    let config = json!({
        "provider_id": "fixture",
        "models": [{
            "name": "claude-sonnet-4-6",
            "context_window": 200_000,
            "compaction_threshold": 150_000,
        }]
    });
    let registry = |workspace_access| {
        let registry = WasmRegistry::new();
        let capabilities = WasmCapabilities {
            blobs: Some(WasmBlobs::new(store.clone())),
            workspace: workspace_access,
            workers: true,
            ..WasmCapabilities::default()
        };
        let provider = wasm
            .provider(&component, config.as_object().unwrap(), capabilities)
            .unwrap();
        registry.insert("probe", provider).unwrap();
        registry
    };
    (registry(None), registry(Some(access)), receiver)
}

struct Square {
    background: Option<Store>,
}

impl Tools for Square {
    type Error = WasmError;

    async fn load(
        &self,
        names: &[ToolName],
        _: &[ToolkitName],
    ) -> Result<(Vec<Tool>, Vec<Toolkit>), WasmError> {
        assert_eq!(names, &[ToolName::from("square")]);
        let tool = Tool {
            name: "square".into(),
            description: Some("Square an integer".into()),
            is_async: self.background.is_some(),
            input_schema: json!({
                "type": "object",
                "properties": {"n": {"type": "integer"}},
                "required": ["n"],
            })
            .as_object()
            .unwrap()
            .clone(),
            output_schema: Some(json!({"type": "object"}).as_object().unwrap().clone()),
            extensions: JsonObject::new(),
        };
        Ok((vec![tool], vec![]))
    }

    fn execute(
        &self,
        context: &ToolContext,
        retry: bool,
        input: &JsonObject,
    ) -> impl Stream<Item = Result<ToolEvent, WasmError>> + Send {
        assert!(!retry);
        let n = input["n"].as_u64().unwrap();
        let value = json!({"square":n.checked_mul(n).unwrap()});
        stream::once(async move {
            if let Some(store) = &self.background {
                let queue = Message {
                    id: 2.into(),
                    origin: MessageOrigin::Client,
                    mode: MessageMode::Queue,
                    content: vec![ContentBlock::Text("Queued question".into())],
                };
                store
                    .send_message("queue", context.agent_id, &queue)
                    .await
                    .unwrap();
                while !matches!(
                    latest(store).await.as_slice(),
                    [EventPayload::TurnEnd(TurnEnd::Completed), EventPayload::ModelResponse(r)]
                        if r.output == [ModelOutput::Text("QUEUED".into())]
                ) {
                    tokio::time::sleep(core::time::Duration::from_millis(20)).await;
                }
                let mut role = store.role(&"probe".into()).await.unwrap().unwrap();
                role.role.system_prompt = "Changed after queue".into();
                store
                    .put_role("change", &role.role, Some(role.version))
                    .await
                    .unwrap();
            }
            Ok(ToolEvent::Output(ToolOutput {
                content: vec![],
                structured_content: Some(value),
                is_error: false,
            }))
        })
    }

    async fn interrupt(&self, _: &ToolContext, _: &JsonObject) -> Result<ToolOutput, WasmError> {
        panic!("unexpected interrupt")
    }
    async fn unknown_tool_output(&self, _: AgentId, _: &ToolCall) -> Result<ToolOutput, WasmError> {
        panic!("unexpected tool")
    }
}

struct Check;
impl IdleHandler for Check {
    async fn on_idle(&self) {}
}
impl ErrorHandler for Check {
    fn handle_error<E: Error>(&self, error: E) -> impl Future<Output = ()> + Send {
        let message = format!("{error:?}");
        async move { panic!("{message}") }
    }
    fn handle_error_with_backoff<E: Error>(
        &self,
        error: E,
        retries: u32,
    ) -> impl Future<Output = ()> + Send {
        let message = format!("{error:?}");
        async move {
            assert!(
                message.contains("send Claude request")
                    || message.contains("Claude adapter exited"),
                "{message}"
            );
            assert_eq!(retries, 0);
        }
    }
}

async fn setup(store: &Store) -> (ModelContext, ModelInput) {
    let role = Role {
        name: "probe".into(),
        parameters: BTreeMap::new(),
        model: Configured {
            name: "probe:claude-sonnet-4-6".into(),
            config: JsonObject::new(),
        },
        tools: BTreeMap::from([(
            "square".into(),
            RoleTool {
                tool: Configured {
                    name: "square".into(),
                    config: JsonObject::new(),
                },
                is_hidden: false,
            },
        )]),
        toolkits: BTreeMap::new(),
        system_prompt: "Probe".into(),
        compaction: None,
        extensions: JsonObject::new(),
    };
    store.put_role("role", &role, None).await.unwrap();
    let agent = Agent {
        id: 42.into(),
        role: Configured {
            name: role.name,
            config: JsonObject::new(),
        },
        extensions: JsonObject::new(),
    };
    let message = Message {
        id: 1.into(),
        origin: MessageOrigin::Client,
        mode: MessageMode::Steer,
        content: vec![ContentBlock::Text(
            "Square\u{2028}the chosen\u{2029}number".into(),
        )],
    };
    store
        .create_agent("create", &agent, Some(&message))
        .await
        .unwrap();
    let context = ModelContext {
        model: role.model,
        agent_id: agent.id,
        system_prompt: role.system_prompt,
        tools: vec![fleet_core::ModelTool {
            key: fleet_core::ToolKey::Toolkit("math".into(), "square".into()),
            description: None,
            is_async: true,
            input_schema: json!({"type": "object"}).as_object().unwrap().clone(),
        }],
        role_extensions: JsonObject::new(),
    };
    (context, ModelInput::User(message.origin, message.content))
}

#[tokio::test]
#[ignore = "run fleet-plugin-claude-code/tests/isolated.sh with loopback only"]
async fn committed_result() {
    let store = Store::memory().unwrap();
    let (unbound, models, _) = providers(&store);
    let (context, input) = setup(&store).await;
    let denied = unbound
        .generate(&context, None, core::slice::from_ref(&input))
        .try_collect::<Vec<_>>()
        .await
        .unwrap_err();
    assert!(
        denied.to_string().contains("not granted workspace access"),
        "{denied}"
    );
    let square = Square { background: None };
    fleet_core::run(Check, Check, &store, &store, &models, square).await;
    let history = store
        .events(context.agent_id, u128::MAX.into(), None)
        .map_ok(|e| e.payload)
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    let [
        EventPayload::TurnEnd(TurnEnd::Completed),
        EventPayload::ModelResponse(answer),
        EventPayload::ToolResult(a),
        EventPayload::ToolResult(b),
        EventPayload::ModelResponse(batch),
        EventPayload::ToolResult(result),
        EventPayload::ModelResponse(proposal),
        EventPayload::Input(..),
    ] = history.as_slice()
    else {
        panic!("unexpected history {history:?}")
    };
    let [ModelOutput::ToolCall(call)] = proposal.output.as_slice() else {
        panic!("expected a proposal")
    };
    assert_eq!(result.call_id, call.id);
    let checkpoint = |response: &fleet_core::ModelResponse| {
        let token = response.continuation_token.as_ref().unwrap();
        serde_json::from_str::<serde_json::Value>(token).unwrap()["checkpoint"].clone()
    };
    assert_eq!(
        checkpoint(proposal)["session"],
        checkpoint(batch)["session"]
    );
    assert_ne!(checkpoint(batch)["session"], checkpoint(answer)["session"]);
    assert_eq!(batch.usage.context, 75);
    assert_eq!(batch.output.len(), 2);
    assert_ne!(a.call_id, b.call_id);
    assert!(result.output.structured_content.is_some() && result.output.content.is_empty());
    assert_eq!(answer.provenance.provider_id, "claude:fixture");
    assert_eq!(answer.output, [ModelOutput::Text("DONE".into())]);
    assert_eq!(answer.usage.context, 75);
    assert_eq!(answer.usage.cache_read, 17);
    assert_eq!(answer.usage.cache_write, 13);
    let previous = ModelContinuation {
        token: answer.continuation_token.clone().unwrap(),
        provenance: answer.provenance.clone(),
    };
    let history = vec![
        input,
        ModelInput::Assistant(proposal.provenance.clone(), proposal.output.clone()),
        ModelInput::ToolResult(result.clone()),
        ModelInput::Assistant(batch.provenance.clone(), batch.output.clone()),
        ModelInput::ToolResult(b.clone()),
        ModelInput::ToolResult(a.clone()),
        ModelInput::Assistant(answer.provenance.clone(), answer.output.clone()),
    ];
    compact(&store, &models, &context, previous, history).await;
    models.shutdown().await;
}

async fn compact(
    store: &Store,
    models: &WasmRegistry,
    context: &ModelContext,
    previous: ModelContinuation,
    mut input: Vec<ModelInput>,
) {
    let error = models
        .compact(context, Some(&previous), &[], None)
        .await
        .unwrap_err();
    assert_eq!(
        fleet_core::Error::<ModelsErrorKind>::kind(&error),
        ModelsErrorKind::InvalidContinuation
    );
    let image = include_bytes!("../../../fleet-store/tests/fixtures/image.png");
    let (blob_id, info) = store
        .agent_blobs(context.agent_id)
        .put("image/png", image)
        .await
        .unwrap();
    let latest = ModelInput::User(
        MessageOrigin::Client,
        vec![
            ContentBlock::Text("Next".into()),
            ContentBlock::Attachment(Attachment {
                blob_id,
                media_type: info.media_type,
                name: None,
            }),
        ],
    );
    input.push(latest.clone());
    let summary = models
        .compact(context, None, &input, Some("Retain numbers"))
        .await
        .unwrap();
    let [ModelInput::Compaction(_, checkpoint), tail] = summary.input.as_slice() else {
        panic!("expected a summary and the latest client request")
    };
    assert_eq!(checkpoint.content.as_deref(), Some("SUMMARY"));
    assert_eq!(tail, &latest);
    let chunks = models
        .generate(context, None, &summary.input)
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    core::assert_matches!(chunks.as_slice(), [
        ModelResponseChunk::ReasoningStart(0),
        ModelResponseChunk::ReasoningDelta(0, thinking),
        ModelResponseChunk::OutputEnd(0, ModelOutput::Reasoning(reasoning)),
        ModelResponseChunk::TextStart(1),
        ModelResponseChunk::TextDelta(1, text),
        ModelResponseChunk::OutputEnd(1, _),
        ModelResponseChunk::ResponseEnd(_),
    ] if thinking == "test" && reasoning.attestation.as_deref() == Some("c2ln") && text == "FIRST");
}

#[tokio::test]
#[ignore = "run fleet-plugin-claude-code/tests/isolated.sh with loopback only"]
async fn web_search() {
    let store = Store::memory().unwrap();
    let (_, models, _) = providers(&store);
    let (mut context, input) = setup(&store).await;
    context
        .model
        .config
        .insert("tools".into(), json!([{"type": "web_search"}]));
    let chunks = models
        .generate(&context, None, core::slice::from_ref(&input))
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    let [
        ModelResponseChunk::ProviderToolCallStart(0, id, name),
        ModelResponseChunk::OutputEnd(0, ModelOutput::ProviderToolCall(search)),
        ModelResponseChunk::TextStart(1),
        ModelResponseChunk::TextDelta(1, _),
        ModelResponseChunk::OutputEnd(1, _),
        ModelResponseChunk::ResponseEnd(answer),
    ] = chunks.as_slice()
    else {
        panic!("unexpected search response {chunks:?}")
    };
    assert_eq!(search.call_id, *id);
    assert_eq!(search.name, *name);
    assert_eq!(search.name, "WebSearch".into());
    assert_eq!(search.content.as_deref(), Some("Search: squares"));
    assert_eq!(answer.usage.input, 120);
    assert_eq!(answer.usage.output, 105);
    assert_eq!(answer.usage.context, 75);
    assert!(answer.continuation_token.is_some());
    models
        .compact(&context, None, &[input], None)
        .await
        .unwrap();
    models.shutdown().await;
}

#[tokio::test]
#[ignore = "run fleet-plugin-claude-code/tests/isolated.sh with loopback only"]
async fn oversized_foreign_history() {
    let store = Store::memory().unwrap();
    let (_, models, _) = providers(&store);
    let (context, _) = setup(&store).await;
    let agent = context.agent_id;
    store.consume_messages(agent, None, true).await.unwrap();
    let response = ModelResponse {
        output: vec![ModelOutput::ToolCall(ToolCall {
            id: "old".into(),
            tool: ToolKey::Tool("square".into()),
            is_async: false,
            input: JsonObject::new(),
        })],
        usage: ModelUsage {
            input: 150_000,
            output: 10,
            cache_read: 0,
            cache_write: 0,
            context: 150_010,
        },
        provenance: ModelProvenance {
            provider_id: "openai".into(),
            model_id: "other".into(),
        },
        continuation_token: Some("foreign".into()),
    };
    store
        .append_model_response(agent, 0.into(), false, &response)
        .await
        .unwrap();
    let result = ToolResult {
        call_id: "old".into(),
        output: ToolOutput {
            content: vec![ContentBlock::Text("tok ".repeat(1_500_000) + "answer: 289")],
            structured_content: None,
            is_error: false,
        },
    };
    store.append_tool_result(agent, &result).await.unwrap();

    let square = Square { background: None };
    fleet_core::run(Check, Check, &store, &store, &models, square).await;
    models.shutdown().await;
    let history = store
        .events(agent, u128::MAX.into(), None)
        .map_ok(|e| e.payload)
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    core::assert_matches!(history.as_slice(), [
        EventPayload::TurnEnd(TurnEnd::Completed),
        EventPayload::ModelResponse(_),
        EventPayload::Compaction(_),
        EventPayload::ToolResult(original),
        EventPayload::ModelResponse(_),
        EventPayload::Input(..),
    ] if *original == result);
}

#[tokio::test]
#[ignore = "run fleet-plugin-claude-code/tests/isolated.sh with loopback only"]
async fn lease_and_disconnect() {
    let store = Store::memory().unwrap();
    let (_, models, mut cancelled) = providers(&store);
    let (mut context, input) = setup(&store).await;
    context.system_prompt = "x".repeat(80_000);
    let proposal = models
        .generate(&context, None, &[input])
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    let Some(ModelResponseChunk::ResponseEnd(response)) = proposal.last() else {
        panic!("missing proposal")
    };
    let token = ModelContinuation {
        token: response.continuation_token.clone().unwrap(),
        provenance: response.provenance.clone(),
    };
    let result = [ModelInput::ToolResult(ToolResult {
        call_id: "toolu_square".into(),
        output: ToolOutput {
            content: vec![ContentBlock::Text("once".into())],
            structured_content: None,
            is_error: false,
        },
    })];
    timeout(Duration::from_secs(40), cancelled.recv())
        .await
        .unwrap()
        .unwrap();
    let resume = || models.generate(&context, Some(&token), &result);
    let preview = resume().take(1).try_collect::<Vec<_>>().await.unwrap();
    assert_eq!(preview, [ModelResponseChunk::TextStart(0)]);
    timeout(Duration::from_secs(5), cancelled.recv())
        .await
        .unwrap()
        .unwrap();
    let retry = resume().try_collect::<Vec<_>>().await.unwrap();
    core::assert_matches!(retry.last(), Some(ModelResponseChunk::ResponseEnd(response))
        if response.output == [ModelOutput::Text("recovered".into())]);
    models.shutdown().await;
    cancelled.try_recv().unwrap();
}

#[tokio::test]
#[ignore = "run fleet-plugin-claude-code/tests/isolated.sh with loopback only"]
async fn async_queue() {
    let store = Store::memory().unwrap();
    let (_, models, _) = providers(&store);
    let (context, _) = setup(&store).await;
    let square = Square {
        background: Some(store.clone()),
    };
    fleet_core::run(Check, Check, &store, &store, &models, square).await;
    models.shutdown().await;
    let history = store
        .events(context.agent_id, u128::MAX.into(), None)
        .map_ok(|e| e.payload)
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    core::assert_matches!(
        history.as_slice(),
        [
            EventPayload::TurnEnd(TurnEnd::Completed),
            EventPayload::ModelResponse(_),
            EventPayload::ToolResult(_),
            EventPayload::TurnEnd(TurnEnd::Completed),
            EventPayload::ModelResponse(_),
            EventPayload::Input(..),
            EventPayload::TurnEnd(TurnEnd::Completed),
            EventPayload::ModelResponse(_),
            EventPayload::Input(..),
        ]
    );
}
