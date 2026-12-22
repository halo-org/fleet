//! Test-only wiring. No agent workspace resolver or production model grant.
#![expect(
    clippy::unused_async_trait_impl,
    reason = "test doubles for the isolated agy fixture"
)]
use crate::{
    Wasm, WasmCapabilities, WasmCommand, WasmError, WasmMount, WasmProcessAccess, WasmRegistry,
    WasmWorkspaceAccess,
};
use core::error::Error;
use fleet_core::{
    Agent, AgentId, ClientStore as _, Configured, ContentBlock, ErrorHandler, EventPayload,
    IdleHandler, JsonObject, Message, MessageMode, MessageOrigin, ModelContext, ModelContinuation,
    ModelInput, ModelOutput, ModelResponseChunk, ModelTool, Models as _, Role, RoleTool,
    RuntimeStore as _, Tool, ToolCall, ToolContext, ToolEvent, ToolKey, ToolName, ToolOutput,
    Toolkit, ToolkitName, Tools, TurnEnd,
};
use fleet_kit::{
    RoleStore as _, WorkspaceAccess, WorkspaceBinding, WorkspaceCommand, WorkspaceContext,
    WorkspaceProcess, WorkspaceWrite, Workspaces as _,
};
use fleet_store::Store;
use futures_util::{Stream, TryStreamExt as _, stream};
use serde_json::json;
use std::{collections::BTreeMap, env, fs};

const OFFLINE: &str = include_str!("../../../fleet-plugin-agy/tests/offline.py");

#[derive(Clone)]
struct Fixed {
    host: WasmRegistry,
    binding: WorkspaceBinding,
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
        assert!(!retry && command.pipe_stdin && command.cwd.is_none());
        let mut command = command.clone();
        if command.env.is_empty() {
            command.args[4].insert_str(0, OFFLINE);
        }
        self.host
            .spawn(&self.binding.context, retry, &command)
            .await
    }

    async fn read(&self, _: &WorkspaceBinding, _: &str, _: u64) -> Result<Vec<u8>, WasmError> {
        panic!("no file access")
    }

    async fn write(&self, _: &WorkspaceBinding, _: &WorkspaceWrite) -> Result<(), WasmError> {
        panic!("no file access")
    }

    async fn cancel(&self, binding: &WorkspaceBinding, id: &str) -> Result<(), WasmError> {
        assert_eq!(binding, &self.binding);
        self.host.cancel(&self.binding.context, id).await
    }
}

fn providers() -> (WasmRegistry, impl Fn() -> WasmRegistry) {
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
    let python = |script: String, env| WasmCommand {
        program: "python3".into(),
        args: vec!["-I".into(), "-B".into(), "-S".into(), "-c".into(), script],
        cwd: Some(cwd.into()),
        inherit_env: true,
        env,
    };
    let capabilities = WasmCapabilities {
        filesystem: vec![
            WasmMount {
                host_path: path.clone(),
                guest_path: cwd.into(),
                read_only: true,
            },
            WasmMount {
                host_path: home.join("state"),
                guest_path: "/state".into(),
                read_only: false,
            },
        ],
        process: WasmProcessAccess::Commands(vec![
            python(
                OFFLINE.to_owned() + include_str!("../../../fleet-plugin-agy/runtime/bootstrap.py"),
                vec![],
            ),
            python(
                include_str!("../../../fleet-plugin-agy/runtime/relay.py").into(),
                vec!["FLEET_AGY_OWNER".into()],
            ),
        ]),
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
    let fixed = Fixed {
        host,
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
    let access = WasmWorkspaceAccess::new(move |id| {
        assert_eq!(id, principal);
        fixed.clone()
    });
    let component = compile("fleet_plugin_agy");
    let config = json!({
        "provider_id": "fixture",
        "models": [{
            "name": "gemini-3.1-pro-low",
            "context_window": 200_000,
            "compaction_threshold": 13,
        }]
    });
    let registry = move |workspace_access| {
        let registry = WasmRegistry::new();
        let capabilities = WasmCapabilities {
            workspace_access,
            workers: true,
            ..WasmCapabilities::default()
        };
        let provider = wasm
            .provider(&component, config.as_object().unwrap(), capabilities)
            .unwrap();
        registry.insert("probe", provider).unwrap();
        registry
    };
    (registry(Some(access.clone())), move || {
        registry(Some(access.for_agent(principal)))
    })
}

struct Square(Store);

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
            is_async: false,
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
        stream::once(async move {
            let events = history(&self.0).await;
            core::assert_matches!(events.last(), Some(EventPayload::ModelResponse(response))
                if matches!(response.output.as_slice(), [ModelOutput::ToolCall(call)]
                    if call.id == context.call_id && call.input == *input));
            let n = input["n"].as_u64().unwrap();
            let output = if n == 7 {
                for (id, mode, text) in [
                    (2, MessageMode::Queue, "QUEUE_MARK"),
                    (3, MessageMode::Steer, "FIRST_MARK"),
                    (4, MessageMode::Steer, "SECOND_MARK"),
                ] {
                    let message = Message {
                        id: id.into(),
                        origin: MessageOrigin::Client,
                        mode,
                        content: vec![ContentBlock::Text(text.into())],
                    };
                    self.0
                        .send_message(text, context.agent_id, &message)
                        .await
                        .unwrap();
                }
                ToolOutput {
                    content: vec![],
                    structured_content: Some(json!({"square": 49})),
                    is_error: false,
                }
            } else {
                assert_eq!(n, 49);
                ToolOutput {
                    content: vec![ContentBlock::Text("Too large".into())],
                    structured_content: None,
                    is_error: true,
                }
            };
            Ok(ToolEvent::Output(output))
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
        let mut source = error.source();
        let mut message = error.to_string();
        while let Some(cause) = source {
            message = cause.to_string();
            source = cause.source();
        }
        async move {
            if let Some((_, check)) = message.split_once("Confirm ") {
                fs::write("review", check).unwrap();
            } else {
                assert!(message.contains("lost agy callback"), "{message}");
                fs::write("lost", message).unwrap();
            }
        }
    }
    fn handle_error_with_backoff<E: Error>(
        &self,
        error: E,
        _: u32,
    ) -> impl Future<Output = ()> + Send {
        let message = format!("{error:?}");
        async move { panic!("{message}") }
    }
}

async fn setup(store: &Store) -> (ModelContext, ModelInput) {
    let role = Role {
        name: "probe".into(),
        parameters: BTreeMap::new(),
        model: Configured {
            name: "probe:gemini-3.1-pro-low".into(),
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
        system_prompt: "SYSTEM_MARK".into(),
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
        content: vec![ContentBlock::Text("START_MARK".into())],
    };
    store
        .create_agent("create", &agent, Some(&message))
        .await
        .unwrap();
    let (mut tools, _) = Square(store.clone())
        .load(&["square".into()], &[])
        .await
        .unwrap();
    let tool = tools.pop().unwrap();
    let context = ModelContext {
        model: role.model,
        agent_id: agent.id,
        system_prompt: role.system_prompt,
        tools: vec![ModelTool {
            key: ToolKey::Tool("square".into()),
            description: tool.description,
            is_async: false,
            input_schema: tool.input_schema,
        }],
        role_extensions: JsonObject::new(),
    };
    (context, ModelInput::User(message.origin, message.content))
}

async fn history(store: &Store) -> Vec<EventPayload> {
    let mut events = store
        .events(42.into(), u128::MAX.into(), None)
        .map_ok(|e| e.payload)
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    events.reverse();
    events
}

async fn fixture(action: &str) {
    fs::write(action, "").unwrap();
    while std::path::Path::new(action).exists() {
        tokio::time::sleep(core::time::Duration::from_millis(10)).await;
    }
}

async fn startup(
    context: &ModelContext,
    input: ModelInput,
    cold: bool,
) -> (WasmRegistry, impl Fn() -> WasmRegistry) {
    let (unbound, registry) = providers();
    let mut models = registry();
    let input = [input];
    let denied = unbound
        .generate(context, None, &input)
        .try_collect::<Vec<_>>()
        .await
        .unwrap_err();
    assert!(
        denied
            .to_string()
            .contains("workspace access is not available")
    );
    let initial = if cold {
        &input
    } else {
        &[ModelInput::User(
            MessageOrigin::Client,
            vec![ContentBlock::Text("abandoned".into())],
        )]
    };
    let open = async |provider: &WasmRegistry| {
        provider
            .generate(context, None, initial)
            .try_collect::<Vec<_>>()
            .await
    };
    fs::write("fail-launch", "").unwrap();
    let error = open(&models).await.unwrap_err();
    assert!(
        error.to_string().contains("could not initialize agy"),
        "{error:?}"
    );
    let ready = open(&models).await.unwrap();
    core::assert_matches!(ready.as_slice(), [ModelResponseChunk::Yield(_)]);
    let conflict = open(&registry()).await.unwrap_err();
    assert!(
        conflict.to_string().contains("already owned"),
        "{conflict:?}"
    );
    if cold {
        fixture("connect").await;
        models.shutdown().await;
        fixture("tamper").await;
        let error = open(&registry()).await.unwrap_err();
        assert!(
            error.to_string().contains("modified runtime bundle"),
            "{error:?}"
        );
        fixture("restore").await;
        models = registry();
        let (a, b) = futures_util::future::try_join(open(&models), open(&models))
            .await
            .unwrap();
        assert_eq!(a, ready);
        assert_eq!(b, ready);
    } else {
        fixture("deny").await;
    }
    (models, registry)
}

async fn check_retries(models: &WasmRegistry, context: &ModelContext, prefix: &[EventPayload]) {
    let [
        EventPayload::Input(..),
        EventPayload::ModelResponse(ready),
        EventPayload::ModelResponse(call),
        EventPayload::ToolResult(result),
        EventPayload::Compaction(_),
        EventPayload::Input(a, ..),
        EventPayload::Input(b, ..),
    ] = prefix
    else {
        panic!("unexpected prefix {prefix:?}");
    };
    assert_eq!((*a, *b), (3.into(), 4.into()));
    core::assert_matches!(ready.output.as_slice(), [ModelOutput::Opaque(_)]);
    let mut previous = ModelContinuation {
        token: ready.continuation_token.clone().unwrap(),
        provenance: ready.provenance.clone(),
    };
    let repeated = models
        .generate(context, Some(&previous), &[])
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    assert_eq!(repeated, [ModelResponseChunk::Yield(call.clone())]);
    let mut changed = context.clone();
    changed.system_prompt.push('!');
    let input = [ModelInput::User(
        MessageOrigin::Client,
        vec![ContentBlock::Text("queued after interruption".into())],
    )];
    for (ctx, delta, expected) in [
        (&changed, &[][..], "changed"),
        (context, &input[..], "divergent"),
    ] {
        let error = models
            .generate(ctx, Some(&previous), delta)
            .try_collect::<Vec<_>>()
            .await
            .unwrap_err();
        assert!(error.to_string().contains(expected), "{error:?}");
    }
    previous.token = "stale".into();
    let error = models
        .generate(context, Some(&previous), &[])
        .try_collect::<Vec<_>>()
        .await
        .unwrap_err();
    assert!(error.to_string().contains("stale"));
    previous.token = call.continuation_token.clone().unwrap();
    let mut wrong = result.clone();
    wrong.call_id = "another".into();
    let error = models
        .generate(context, Some(&previous), &[ModelInput::ToolResult(wrong)])
        .try_collect::<Vec<_>>()
        .await
        .unwrap_err();
    assert!(error.to_string().contains("mismatched"));
}

#[tokio::test]
#[ignore = "run fleet-plugin-agy/tests/isolated.sh with loopback only"]
async fn native_tool() {
    let store = Store::open("events.redb").unwrap();
    let (context, input) = setup(&store).await;
    let (_, registry) = providers();
    let models = registry();
    let literal = ModelInput::User(
        MessageOrigin::Client,
        vec![ContentBlock::Text("HELLO /plan world".into())],
    );
    let error = models
        .generate(&context, None, &[literal])
        .try_collect::<Vec<_>>()
        .await
        .unwrap_err();
    assert!(error.to_string().contains("cannot disable slash commands"));
    let chunks = models
        .generate(&context, None, &[input])
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    let [ModelResponseChunk::Yield(ready)] = chunks.as_slice() else {
        panic!("unexpected checkpoint {chunks:?}")
    };
    let previous = ModelContinuation {
        token: ready.continuation_token.clone().unwrap(),
        provenance: ready.provenance.clone(),
    };
    let error = models
        .generate(&context, Some(&previous), &[])
        .try_collect::<Vec<_>>()
        .await
        .unwrap_err();
    println!("Native tool: {error}");
    assert!(
        error.to_string().contains("unexpected native tool")
            || error
                .to_string()
                .contains("agy callback, hook or output failure")
    );
    models.shutdown().await;
}

#[tokio::test]
#[ignore = "run fleet-plugin-agy/tests/isolated.sh with loopback only"]
async fn held_callback() {
    let store = Store::open("events.redb").unwrap();
    let cold = env::var_os("COLD").is_some();
    let (context, input) = setup(&store).await;
    let (mut models, registry) = startup(&context, input, cold).await;
    fleet_core::run(Check, Check, &store, &store, &models, Square(store.clone())).await;
    assert!(
        store
            .agent_state(context.agent_id)
            .await
            .unwrap()
            .unwrap()
            .is_stalled
    );
    let prefix = history(&store).await;
    check_retries(&models, &context, &prefix).await;
    drop(store);
    let review = fs::read_to_string("review").unwrap();
    let (digest, path) = review.split_once(" in ").unwrap();
    assert!(
        path.strip_suffix(".steer")
            .is_some_and(|name| name.len() == 64 && name.bytes().all(|c| c.is_ascii_hexdigit()))
    );
    fs::write(format!("private/{path}"), digest).unwrap();
    if cold {
        drop(models);
        fixture("restart").await;
        models = registry();
    }
    let store = Store::open("events.redb").unwrap();
    store
        .resume_agent("resume", context.agent_id)
        .await
        .unwrap();
    fleet_core::run(Check, Check, &store, &store, &models, Square(store.clone())).await;
    models.shutdown().await;
    let events = history(&store).await;
    if cold {
        assert_eq!(events, prefix);
        assert!(
            store
                .agent_state(context.agent_id)
                .await
                .unwrap()
                .unwrap()
                .is_stalled
        );
        assert!(std::path::Path::new("lost").exists());
        return;
    }
    let [
        EventPayload::Input(..),
        EventPayload::ModelResponse(_),
        EventPayload::ModelResponse(first),
        EventPayload::ToolResult(result),
        EventPayload::Compaction(_),
        EventPayload::Input(..),
        EventPayload::Input(..),
        EventPayload::ModelResponse(second),
        EventPayload::ToolResult(error),
        EventPayload::Compaction(_),
        EventPayload::ModelResponse(answer),
        EventPayload::TurnEnd(TurnEnd::Completed),
        EventPayload::Compaction(_),
        EventPayload::Input(id, ..),
        EventPayload::ModelResponse(next),
        EventPayload::TurnEnd(TurnEnd::Completed),
    ] = events.as_slice()
    else {
        panic!("unexpected history {events:?}")
    };
    assert_eq!(*id, 2.into());
    assert_ne!(first.continuation_token, second.continuation_token);
    assert_ne!(result.call_id, error.call_id);
    assert_eq!(
        result.output.structured_content,
        Some(json!({"square": 49}))
    );
    assert!(error.output.is_error);
    assert_eq!(answer.output, [ModelOutput::Text("ANSWER".into())]);
    assert_eq!(next.output, [ModelOutput::Text("NEXT".into())]);
    for (response, n) in [first, second, answer, next].into_iter().zip(2..) {
        let usage = response.usage;
        println!(
            "Fleet input={} read={} output={} context={}",
            usage.input, usage.cache_read, usage.output, usage.context
        );
        assert_eq!(usage.input, 5 * n);
        assert_eq!(usage.cache_read, n);
        assert_eq!(usage.cache_write, 0);
        assert_eq!(usage.output, 5 + n);
        assert_eq!(usage.context, 6 * n + 5);
    }
}
