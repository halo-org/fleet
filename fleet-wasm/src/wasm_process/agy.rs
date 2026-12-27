//! Test-only workspace with process group cleanup.
#![expect(
    clippy::unused_async_trait_impl,
    reason = "test doubles for the isolated agy fixture"
)]
use crate::{
    Wasm, WasmBlobs, WasmCapabilities, WasmCommand, WasmError, WasmMount, WasmProcessAccess,
    WasmRegistry, WasmWorkspaceAccess, bindings::process,
};
use core::error::Error;
use fleet_core::{
    Agent, AgentId, Attachment, ClientStore as _, Compaction, Configured, ContentBlock,
    ErrorHandler, EventPayload, IdleHandler, JsonObject, Message, MessageMode, MessageOrigin,
    ModelCompaction, ModelContext, ModelContinuation, ModelInput, ModelOutput, ModelProvenance,
    ModelResponse, ModelResponseChunk, ModelTool, ModelUsage, Models as _, Role, RoleCompaction,
    RoleTool, RuntimeStore as _, Tool, ToolCall, ToolContext, ToolEvent, ToolKey, ToolName,
    ToolOutput, ToolResult, Toolkit, ToolkitName, Tools, TurnEnd,
};
use fleet_kit::{
    ProcessEvent, RoleStore as _, WorkspaceAccess, WorkspaceBinding, WorkspaceCommand,
    WorkspaceContext, WorkspaceProcess, WorkspaceWrite, Workspaces as _,
};
use fleet_store::Store;
use futures_util::{Stream, TryStreamExt as _, future::BoxFuture, stream};
use serde_json::json;
use std::{collections::BTreeMap, env, fs};

struct Owner(super::WasmChild);

impl WorkspaceProcess for Owner {
    fn send(&self, data: Option<Vec<u8>>) -> BoxFuture<'_, Result<(), String>> {
        self.0.send(data)
    }

    fn next(&self) -> BoxFuture<'_, Result<ProcessEvent, String>> {
        self.0.next()
    }
}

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
        assert_eq!(command.program, "node");
        assert_eq!(command.timeout_ms, None);
        if !command.env.is_empty() {
            return self.host.spawn(&self.binding.context, retry, command).await;
        }
        assert_eq!(
            command.args[2],
            include_str!("../../../fleet-plugin-agy/runtime/bootstrap.mjs")
        );
        assert_eq!(
            command.args[3],
            include_str!("../../../fleet-plugin-agy/runtime/lock.py")
        );
        let mut args = command.args.clone();
        args.insert(0, "--import=/run/lab/offline.mjs".into());
        let child = super::Process::spawn_group(process::Command {
            program: command.program.clone(),
            args,
            cwd: Some(env::var("HOME").unwrap() + "/private"),
            inherit_env: true,
            env: Vec::new(),
            pipe_stdin: true,
            timeout_ms: command.timeout_ms,
            output_limit: command.output_limit,
        })
        .unwrap();
        Ok(Box::new(Owner(child)))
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

fn providers(store: Store) -> (WasmRegistry, impl Fn() -> WasmRegistry) {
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
                read_only: true,
            },
            WasmMount {
                host_path: home.join("state"),
                guest_path: "/state".into(),
                read_only: false,
            },
        ],
        process: WasmProcessAccess::Commands(vec![WasmCommand {
            program: "node".into(),
            args: vec![
                "--input-type=module".into(),
                "-e".into(),
                include_str!("../../../fleet-plugin-agy/runtime/relay.mjs").into(),
            ],
            cwd: Some(cwd.into()),
            inherit_env: true,
            env: vec!["FLEET_AGY_OWNER".into()],
        }]),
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
    let access = WasmWorkspaceAccess::provider(move || Some(fixed.clone()));
    let component = compile("fleet_plugin_agy");
    let config = json!({
        "provider_id": "fixture",
        "native_callbacks": env::var_os("NATIVE_CALLBACKS").is_some(),
        "models": [{
            "name": "gemini-4-neon",
            "context_window": 200_000,
        }, {
            "name": "gemini-3.1-pro",
            "context_window": 200_000,
            "compaction_threshold": 13,
        }]
    });
    let registry = move |workspace_access, blobs| {
        let registry = WasmRegistry::new();
        let capabilities = WasmCapabilities {
            workspace: workspace_access,
            blobs,
            workers: true,
            ..WasmCapabilities::default()
        };
        let provider = wasm
            .provider(&component, config.as_object().unwrap(), capabilities)
            .unwrap();
        registry.insert("probe", provider).unwrap();
        registry
    };
    (registry(None, None), move || {
        registry(Some(access.clone()), Some(WasmBlobs::new(store.clone())))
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
                if matches!(response.output.as_slice(), [.., ModelOutput::ToolCall(call)]
                    if call.id == context.call_id && call.input == *input));
            assert_eq!(input.len(), 1);
            let n = input["n"].as_u64().unwrap();
            let output = if n == 7 {
                let case = env::var("CASE").unwrap();
                let interrupt = case == "held";
                if env::var_os("LONG_WAIT").is_some() {
                    tokio::time::sleep(core::time::Duration::from_secs(185)).await;
                }
                if matches!(case.as_str(), "held" | "turns") {
                    let message = Message {
                        id: 10.into(),
                        origin: MessageOrigin::ToolCall(context.call_id.clone()),
                        mode: MessageMode::Queue,
                        content: vec![ContentBlock::Text("TOOL_MARK".into())],
                    };
                    self.0
                        .send_message("tool message", context.agent_id, &message)
                        .await
                        .unwrap();
                }
                for (id, mode, text) in [
                    (2, MessageMode::Queue, "QUEUE_MARK"),
                    (3, MessageMode::Steer, "FIRST_MARK"),
                    (4, MessageMode::Steer, "SECOND_MARK"),
                ] {
                    if interrupt && mode == MessageMode::Queue {
                        continue;
                    }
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
                let output = square_output(&self.0).await;
                if interrupt {
                    self.0
                        .interrupt_agent("stop", context.agent_id, false, None)
                        .await
                        .unwrap();
                }
                output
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

async fn square_output(store: &Store) -> ToolOutput {
    let tool_image = fs::read("tool.png").unwrap();
    ToolOutput {
        content: vec![upload(store, 2, &tool_image, "image/png").await],
        structured_content: Some(json!({"square": 49})),
        is_error: false,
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
        _: u32,
    ) -> impl Future<Output = ()> + Send {
        let message = format!("{error:?}");
        async move { panic!("{message}") }
    }
}

struct ExpectStall(&'static str);

impl ErrorHandler for ExpectStall {
    fn handle_error<E: Error>(&self, error: E) -> impl Future<Output = ()> + Send {
        let message = format!("{error:?}");
        assert!(message.contains(self.0), "{message}");
        assert!(!message.contains("PRIVATE_MARK") && !message.contains("UPSTREAM_MARK"));
        core::future::ready(())
    }

    fn handle_error_with_backoff<E: Error>(
        &self,
        error: E,
        retries: u32,
    ) -> impl Future<Output = ()> + Send {
        Check.handle_error_with_backoff(error, retries)
    }
}

async fn upload(store: &Store, id: u128, bytes: &[u8], media_type: &str) -> ContentBlock {
    let mime = if media_type == "image/*" {
        "image/png"
    } else {
        media_type
    };
    store
        .create_upload(id, mime, bytes.len() as u64)
        .await
        .unwrap();
    store.append_upload(id, 0, bytes).await.unwrap();
    let blob_id = store.complete_upload(id).await.unwrap();
    ContentBlock::Attachment(Attachment {
        blob_id,
        media_type: media_type.into(),
        name: None,
    })
}

async fn setup(store: &Store, case: &str) -> (ModelContext, ModelInput) {
    let alias = match case {
        "search" | "parallel" | "denied" => "search_web",
        "manage_task" | "list_resources" | "read_resource" => case,
        _ => "square",
    };
    let config = if env::var_os("FORK_SEARCH").is_some() {
        json!({"thought_level": "xhigh", "tools": [{"type": "web_search"}]})
    } else if case == "parallel" {
        json!({"thought_level": "medium", "tools": [{"type": "web_search"}]})
    } else if matches!(case, "search" | "list_resources") {
        json!({"thought_level": "high", "tools": [{"type": "web_search"}]})
    } else {
        json!({"thought_level": "high"})
    };
    let role = Role {
        name: "probe".into(),
        parameters: BTreeMap::new(),
        model: Configured {
            name: if env::var_os("NEON").is_some() {
                "probe:gemini-4-neon".into()
            } else {
                "probe:gemini-3.1-pro".into()
            },
            config: config.as_object().unwrap().clone(),
        },
        tools: BTreeMap::from([(
            alias.into(),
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
        compaction: (case == "turns").then_some(RoleCompaction {
            threshold: Some(13),
            instructions: None,
        }),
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
    let mut message = Message {
        id: 1.into(),
        origin: MessageOrigin::Client,
        mode: MessageMode::Steer,
        content: vec![
            ContentBlock::Text("/plan START_MARK".into()),
            upload(
                store,
                1,
                include_bytes!("../../../fleet-store/tests/fixtures/image.png"),
                "image/*",
            )
            .await,
            upload(
                store,
                4,
                include_bytes!("../../../fleet-store/tests/fixtures/audio.wav"),
                "audio/wav",
            )
            .await,
            upload(
                store,
                5,
                include_bytes!("../../../fleet-store/tests/fixtures/video.mp4"),
                "video/mp4",
            )
            .await,
            ContentBlock::Text("END_MARK".into()),
        ],
    };
    if case == "empty" {
        message
            .content
            .retain(|block| matches!(block, ContentBlock::Attachment(_)));
    }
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
            key: ToolKey::Tool(alias.into()),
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
    store: Store,
    context: &ModelContext,
    input: ModelInput,
    cold: bool,
) -> (WasmRegistry, impl Fn() -> WasmRegistry) {
    let (unbound, registry) = providers(store);
    let mut models = registry();
    let input = [input];
    let denied = unbound
        .generate(context, None, &input)
        .try_collect::<Vec<_>>()
        .await
        .unwrap_err();
    assert!(
        denied.to_string().contains("not granted blobs"),
        "{denied:?}"
    );
    let abandoned = [ModelInput::User(
        MessageOrigin::Client,
        vec![ContentBlock::Text("abandoned".into())],
    )];
    let denied = unbound
        .generate(context, None, &abandoned)
        .try_collect::<Vec<_>>()
        .await
        .unwrap_err();
    assert!(denied.to_string().contains("not granted workspace access"));
    let mut mismatch = input.clone();
    let ModelInput::User(_, blocks) = &mut mismatch[0] else {
        unreachable!()
    };
    let ContentBlock::Attachment(file) = &mut blocks[1] else {
        unreachable!()
    };
    file.media_type = "image/jpeg".into();
    let error = models
        .generate(context, None, &mismatch)
        .try_collect::<Vec<_>>()
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("invalid agy attachment metadata"),
        "{error:?}"
    );
    let initial = if cold { &input } else { &abandoned };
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
    let replacement = registry();
    let conflict = open(&replacement).await.unwrap_err();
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
        models = replacement;
        let replies = futures_util::future::try_join_all((0..8).map(|_| open(&models)))
            .await
            .unwrap();
        assert_eq!(replies, vec![ready; 8]);
    } else {
        fixture("deny").await;
    }
    (models, registry)
}

async fn check_retries(
    store: &Store,
    models: &WasmRegistry,
    context: &ModelContext,
    mut previous: ModelContinuation,
    call: &ModelResponse,
    result: &ToolResult,
) {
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
    for (ctx, delta) in [(&changed, &[][..]), (context, &input[..])] {
        let error = models
            .generate(ctx, Some(&previous), delta)
            .try_collect::<Vec<_>>()
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("stale or divergent"),
            "{error:?}"
        );
    }
    previous.token = "stale".into();
    let error = models
        .generate(context, Some(&previous), &[])
        .try_collect::<Vec<_>>()
        .await
        .unwrap_err();
    assert!(error.to_string().contains("stale"));
    previous.token = call.continuation_token.clone().unwrap();
    let error = models
        .generate(
            &changed,
            Some(&previous),
            &[ModelInput::ToolResult(result.clone())],
        )
        .try_collect::<Vec<_>>()
        .await
        .unwrap_err();
    assert!(error.to_string().contains("held callback"), "{error:?}");
    let image = result.output.content[0].clone();
    let delta = [
        ModelInput::ToolResult(result.clone()),
        ModelInput::User(MessageOrigin::Client, vec![image]),
    ];
    let error = models
        .generate(context, Some(&previous), &delta)
        .try_collect::<Vec<_>>()
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("steering only supports text"),
        "{error:?}"
    );
    let mut oversize = result.clone();
    oversize.output.content =
        vec![upload(store, 6, &fs::read("oversize.png").unwrap(), "image/png").await];
    let error = models
        .generate(
            context,
            Some(&previous),
            &[ModelInput::ToolResult(oversize)],
        )
        .try_collect::<Vec<_>>()
        .await
        .unwrap_err();
    assert!(error.to_string().contains("10 KiB"), "{error:?}");
    let mut wrong = result.clone();
    wrong.call_id = "another".into();
    let error = models
        .generate(context, Some(&previous), &[ModelInput::ToolResult(wrong)])
        .try_collect::<Vec<_>>()
        .await
        .unwrap_err();
    assert!(error.to_string().contains("mismatched"));
}

async fn checkpoint(
    store: &Store,
    models: &WasmRegistry,
    context: &ModelContext,
    input: ModelInput,
) -> ModelContinuation {
    store
        .consume_messages(context.agent_id, None, true)
        .await
        .unwrap();
    let chunks = models
        .generate(context, None, &[input])
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    let [ModelResponseChunk::Yield(ready)] = chunks.as_slice() else {
        panic!("expected checkpoint")
    };
    core::assert_matches!(ready.output.as_slice(), [ModelOutput::Opaque(_)]);
    store
        .append_model_response(context.agent_id, 0.into(), false, ready)
        .await
        .unwrap();
    ModelContinuation {
        token: ready.continuation_token.clone().unwrap(),
        provenance: ready.provenance.clone(),
    }
}

async fn retry_replacement(
    models: &WasmRegistry,
    context: &ModelContext,
    previous: &ModelContinuation,
) {
    let user =
        |text: &str| ModelInput::User(MessageOrigin::Client, vec![ContentBlock::Text(text.into())]);
    let mut input = vec![ModelInput::TurnEnd(TurnEnd::Interrupted), user("abandoned")];
    let retry = async |input: &[ModelInput]| {
        let error = models
            .generate(context, Some(previous), input)
            .try_collect::<Vec<_>>()
            .await
            .unwrap_err();
        assert!(error.to_string().contains("incompatible agy continuation"));
        let mut rebuilt = vec![
            user("START_MARK"),
            ModelInput::Assistant(
                previous.provenance.clone(),
                vec![ModelOutput::Opaque("ready".into())],
            ),
        ];
        rebuilt.extend_from_slice(input);
        let mut divergent = rebuilt.clone();
        divergent.push(user("divergent"));
        let error = models
            .generate(context, None, &divergent)
            .try_collect::<Vec<_>>()
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("divergent agy rebuild"),
            "{error:?}"
        );
        models
            .generate(context, None, &rebuilt[1..])
            .try_collect::<Vec<_>>()
            .await
    };
    fs::write("fail-launch", "").unwrap();
    let error = retry(&input).await.unwrap_err();
    assert!(
        error.to_string().contains("could not initialize agy"),
        "{error:?}"
    );

    input.push(user("another steer"));
    let ready = retry(&input).await.unwrap();
    let [ModelResponseChunk::Yield(replacement)] = ready.as_slice() else {
        panic!("expected replacement")
    };
    core::assert_matches!(replacement.output.as_slice(), [ModelOutput::Opaque(_)]);
    let stale = models
        .generate(context, Some(previous), &[])
        .try_collect::<Vec<_>>()
        .await
        .unwrap_err();
    assert!(stale.to_string().contains("stale"), "{stale:?}");
}

async fn check_interrupt(store: &Store, context: &ModelContext, input: ModelInput, case: &str) {
    let (_, registry) = providers(store.clone());
    let models = registry();
    if case != "held" {
        let previous = checkpoint(store, &models, context, input).await;
        let steer = |id: u128, text: &str| Message {
            id: id.into(),
            origin: MessageOrigin::Client,
            mode: MessageMode::Steer,
            content: vec![ContentBlock::Text(text.into())],
        };
        if matches!(case, "ready" | "replace" | "empty") {
            if case == "replace" {
                retry_replacement(&models, context, &previous).await;
            }
            store
                .interrupt_agent(
                    "stop",
                    context.agent_id,
                    false,
                    Some(&steer(2, "FIRST_MARK")),
                )
                .await
                .unwrap();
        } else {
            for id in 2..10 {
                let text = format!("STEER_{id}");
                store
                    .send_message(&text, context.agent_id, &steer(id, &text))
                    .await
                    .unwrap();
            }
        }
    }
    fleet_core::run(Check, Check, store, store, &models, Square(store.clone())).await;
    models.shutdown().await;
    let events = history(store).await;
    core::assert_matches!(events.as_slice(), [.., EventPayload::ModelResponse(answer),
        EventPayload::TurnEnd(TurnEnd::Completed)] if answer.output.first() == Some(&ModelOutput::Text("FRESH".into())));
    if case == "steer" {
        assert_eq!(events.len(), 12);
        return;
    }
    let [
        EventPayload::Input(..),
        EventPayload::ModelResponse(original),
        middle @ ..,
        EventPayload::ModelResponse(replacement),
        _,
        _,
    ] = events.as_slice()
    else {
        panic!("{events:?}")
    };
    assert_ne!(original.output, replacement.output);
    core::assert_matches!(replacement.output.as_slice(), [ModelOutput::Opaque(_)]);
    if case == "held" {
        core::assert_matches!(middle, [EventPayload::ModelResponse(_),
            EventPayload::Input(_, MessageOrigin::ToolCall(id), _), EventPayload::ToolResult(result),
            EventPayload::TurnEnd(TurnEnd::Interrupted), EventPayload::Input(..), EventPayload::Input(..)]
            if *id == result.call_id && !result.output.is_error);
    } else {
        core::assert_matches!(
            middle,
            [
                EventPayload::TurnEnd(TurnEnd::Interrupted),
                EventPayload::Input(..)
            ]
        );
    }
}

async fn check_native_tools(store: &Store, agent_id: AgentId, case: &str) {
    let (_, registry) = providers(store.clone());
    let models = registry();
    fleet_core::run(Check, Check, store, store, &models, Square(store.clone())).await;
    let events = history(store).await;
    let [
        EventPayload::Input(..),
        EventPayload::ModelResponse(_),
        EventPayload::ModelResponse(calls),
        EventPayload::ToolResult(result),
        EventPayload::ModelResponse(answer),
        EventPayload::TurnEnd(TurnEnd::Completed),
    ] = events.as_slice()
    else {
        panic!("unexpected native tool history {events:?}")
    };
    let [
        searches @ ..,
        ModelOutput::Opaque(_),
        ModelOutput::ToolCall(call),
    ] = calls.output.as_slice()
    else {
        panic!("unexpected native tool output {calls:?}")
    };
    let (alias, expected) = match case {
        "parallel" => (
            "search_web",
            vec![("query-1", "Search: squares"), ("query-2", "Search: cubes")],
        ),
        "search" => ("search_web", vec![("query-1", "Search: squares")]),
        _ => (case, vec![]),
    };
    assert_eq!(call.tool, ToolKey::Tool(alias.into()));
    assert_eq!(call.id, result.call_id);
    assert_eq!(searches.len(), expected.len());
    for (id, text) in expected {
        assert!(searches.iter().any(
            |block| matches!(block, ModelOutput::ProviderToolCall(search)
            if search.name == "search_web".into() && search.call_id == id.into() &&
            search.content.as_deref() == Some(text))
        ));
    }
    assert_eq!(
        answer.output.first(),
        Some(&ModelOutput::Text("ANSWER".into()))
    );
    assert_ne!(calls.continuation_token, answer.continuation_token);

    let message = Message {
        id: 2.into(),
        origin: if case == "parallel" {
            MessageOrigin::ToolCall("background".into())
        } else {
            MessageOrigin::Client
        },
        mode: MessageMode::Queue,
        content: vec![ContentBlock::Text("FOLLOW_UP".into())],
    };
    store
        .send_message("follow", agent_id, &message)
        .await
        .unwrap();
    fleet_core::run(Check, Check, store, store, &models, Square(store.clone())).await;
    models.shutdown().await;
    let events = history(store).await;
    core::assert_matches!(events.as_slice(), [.., EventPayload::ModelResponse(next),
        EventPayload::TurnEnd(TurnEnd::Completed)] if next.output.first() == Some(&ModelOutput::Text("NEXT".into())));
}

async fn check_recovery(store: &Store, agent_id: AgentId, case: &str) {
    let (_, registry) = providers(store.clone());
    let models = registry();
    let denied = case == "denied";
    if denied {
        let error = ExpectStall("disallowed native tool");
        fleet_core::run(Check, error, store, store, &models, Square(store.clone())).await;
        let state = store.agent_state(agent_id).await.unwrap().unwrap();
        assert!(state.is_stalled);
        let events = history(store).await;
        core::assert_matches!(events.as_slice(), [EventPayload::Input(..), EventPayload::ModelResponse(ready)]
            if matches!(ready.output.as_slice(), [ModelOutput::Opaque(_)]));
    } else {
        fleet_core::run(Check, Check, store, store, &models, Square(store.clone())).await;
    }
    if case == "changed" {
        let mut stored = store.role(&"probe".into()).await.unwrap().unwrap();
        stored
            .role
            .model
            .config
            .insert("tools".into(), json!([{"type": "web_search"}]));
        store
            .put_role("enable", &stored.role, Some(stored.version))
            .await
            .unwrap();
    } else if case == "journal" {
        let journal = fs::read_dir("private")
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.extension().is_some_and(|ext| ext == "json"))
            .unwrap();
        fs::rename(journal, "saved-journal").unwrap();
    } else if case == "missing" {
        fs::write("missing-session", "").unwrap();
    }
    let message = Message {
        id: 2.into(),
        origin: MessageOrigin::Client,
        mode: MessageMode::Queue,
        content: vec![ContentBlock::Text("FIRST_MARK".into())],
    };
    if denied {
        store
            .interrupt_agent("stop", agent_id, false, Some(&message))
            .await
            .unwrap();
    } else {
        store
            .send_message("follow", agent_id, &message)
            .await
            .unwrap();
    }
    fleet_core::run(Check, Check, store, store, &models, Square(store.clone())).await;
    models.shutdown().await;
    let events = history(store).await;
    core::assert_matches!(events.as_slice(), [.., EventPayload::Input(..),
        EventPayload::ModelResponse(ready), EventPayload::ModelResponse(answer),
        EventPayload::TurnEnd(TurnEnd::Completed)] if matches!(ready.output.as_slice(), [ModelOutput::Opaque(_)])
        && answer.output.first() == Some(&ModelOutput::Text("FRESH".into())));
}

async fn append_foreign_compaction(store: &Store, agent_id: AgentId) {
    let state = store.agent_state(agent_id).await.unwrap().unwrap();
    let last_event = state.latest_event.unwrap();
    let compaction = Compaction {
        last_event,
        input: vec![ModelInput::Compaction(
            ModelProvenance {
                provider_id: "other".into(),
                model_id: "other".into(),
            },
            ModelCompaction {
                content: None,
                redacted_content: Some("opaque".into()),
                attestation: None,
            },
        )],
        pending_tool_calls: vec![],
        usage: ModelUsage {
            input: 0,
            output: 0,
            cache_read: 0,
            cache_write: 0,
            context: 0,
        },
    };
    store
        .append_compaction(agent_id, last_event, &compaction)
        .await
        .unwrap();
}

async fn prior_result(
    store: &Store,
    models: &WasmRegistry,
    context: &ModelContext,
    previous: &mut ModelContinuation,
) -> ModelInput {
    let chunks = models
        .generate(context, Some(previous), &[])
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    let [ModelResponseChunk::Yield(first)] = chunks.as_slice() else {
        panic!("expected first call")
    };
    let Some(ModelOutput::ToolCall(tool)) = first.output.last() else {
        panic!("expected first call")
    };
    store
        .append_model_response(context.agent_id, 1.into(), false, first)
        .await
        .unwrap();
    let result = ToolResult {
        call_id: tool.id.clone(),
        output: ToolOutput {
            content: vec![ContentBlock::Text("PRIVATE_DATABASE_MARK".into())],
            structured_content: None,
            is_error: false,
        },
    };
    store
        .append_tool_result(context.agent_id, &result)
        .await
        .unwrap();
    previous.token = first.continuation_token.clone().unwrap();
    ModelInput::ToolResult(result)
}

#[tokio::test]
#[ignore = "run fleet-plugin-agy/tests/isolated.sh with loopback only"]
async fn held_callback() {
    let store = Store::open("events.redb").unwrap();
    let case = env::var("CASE").unwrap();
    let cold = case == "cold";
    let (context, input) = setup(&store, &case).await;
    match case.as_str() {
        "held" | "ready" | "replace" | "steer" | "empty" => {
            return check_interrupt(&store, &context, input, &case).await;
        }
        "changed" | "missing" | "journal" | "denied" => {
            return check_recovery(&store, context.agent_id, &case).await;
        }
        "search" | "parallel" | "manage_task" | "list_resources" | "read_resource" => {
            return check_native_tools(&store, context.agent_id, &case).await;
        }
        _ => {}
    }
    let (mut models, registry) = startup(store.clone(), &context, input.clone(), cold).await;
    if cold {
        let mut previous = checkpoint(&store, &models, &context, input).await;
        let native = env::var_os("NATIVE_CALLBACKS").is_some();
        let mut delta = Vec::new();
        if native {
            delta.push(prior_result(&store, &models, &context, &mut previous).await);
        }
        let current: u128 = if native { 3 } else { 1 };
        let submit = || {
            models
                .generate(&context, Some(&previous), &delta)
                .try_collect::<Vec<_>>()
        };
        let (chunks, duplicate) = futures_util::future::try_join(submit(), submit())
            .await
            .unwrap();
        let (live, cached) = if chunks.len() > duplicate.len() {
            (chunks, duplicate)
        } else {
            (duplicate, chunks)
        };
        let (call, tool) = check_held_call(&live, &cached);
        store
            .append_model_response(context.agent_id, current.into(), false, call)
            .await
            .unwrap();
        let result = ToolResult {
            call_id: tool.id.clone(),
            output: square_output(&store).await,
        };
        store
            .append_tool_result(context.agent_id, &result)
            .await
            .unwrap();
        if !native {
            check_retries(&store, &models, &context, previous.clone(), call, &result).await;
        }
        fixture("loss").await;
        if env::var_os("CANCEL").is_none() {
            drop(models);
            models = registry();
        }
        let replay = models
            .generate(&context, Some(&previous), &delta)
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        assert_eq!(replay, cached);
        let error = store
            .append_model_response(context.agent_id, (current + 2).into(), false, call)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("tool call ID already exists"));
        append_foreign_compaction(&store, context.agent_id).await;
    }
    fleet_core::run(Check, Check, &store, &store, &models, Square(store.clone())).await;
    models.shutdown().await;
    drop(models);
    drop(registry);
    drop(store);
    let store = Store::open("events.redb").unwrap();
    let events = history(&store).await;
    if cold {
        check_cold(&events);
        return;
    }
    check_turns(&events);
    let agent = store.agent(context.agent_id).await.unwrap().unwrap();
    assert!(agent.extensions.is_empty());
    check_restart(&store, context.agent_id).await;
}

fn check_held_call<'a>(
    live: &[ModelResponseChunk],
    cached: &'a [ModelResponseChunk],
) -> (&'a ModelResponse, &'a ToolCall) {
    let [ModelResponseChunk::Yield(call)] = cached else {
        panic!("expected a cached call")
    };
    let [
        blocks @ ..,
        ModelOutput::Opaque(_),
        ModelOutput::ToolCall(tool),
    ] = call.output.as_slice()
    else {
        panic!("expected a call")
    };
    if env::var("FORK_SEARCH").as_deref() == Ok("prior") {
        check_search(blocks);
        core::assert_matches!(live, [ModelResponseChunk::ProviderToolCallStart(..),
            ModelResponseChunk::OutputEnd(0, preview), end] if preview == &blocks[0] && end == &cached[0]);
    } else {
        assert_eq!(blocks, []);
        assert_eq!(live, cached);
    }
    (call, tool)
}

fn check_search(blocks: &[ModelOutput]) {
    core::assert_matches!(blocks, [ModelOutput::ProviderToolCall(search)]
        if search.name == "search_web".into() && search.call_id == "query-1".into() &&
        search.content.as_deref() == Some("Search: squares"));
}

fn check_cold(events: &[EventPayload]) {
    let expected = if env::var_os("NATIVE_CALLBACKS").is_some() {
        11
    } else {
        9
    };
    assert_eq!(events.len(), expected);
    let [
        EventPayload::Input(..),
        EventPayload::ModelResponse(_),
        ..,
        EventPayload::ModelResponse(_),
        EventPayload::ToolResult(result),
        EventPayload::Compaction(_),
        EventPayload::Compaction(rebuilt),
        EventPayload::ModelResponse(ready),
        EventPayload::ModelResponse(answer),
        EventPayload::TurnEnd(TurnEnd::Completed),
    ] = events
    else {
        panic!("unexpected recovery history {events:?}")
    };
    core::assert_matches!(rebuilt.input.as_slice(), [ModelInput::User(..), ModelInput::Assistant(..), ..,
        ModelInput::Assistant(_, call), ModelInput::ToolResult(saved)]
        if saved == result && matches!(call.last(), Some(ModelOutput::ToolCall(tool)) if tool.id == saved.call_id));
    core::assert_matches!(ready.output.as_slice(), [ModelOutput::Opaque(_)]);
    let [blocks @ .., ModelOutput::Text(text), ModelOutput::Opaque(_)] = answer.output.as_slice()
    else {
        panic!("unexpected answer {answer:?}")
    };
    assert_eq!(text, "RECOVERED");
    if env::var("FORK_SEARCH").as_deref() == Ok("after") {
        check_search(blocks);
    } else {
        assert_eq!(blocks, []);
    }
}

fn check_turns(events: &[EventPayload]) {
    let [
        EventPayload::Input(..),
        EventPayload::ModelResponse(_),
        EventPayload::ModelResponse(first),
        EventPayload::Input(_, MessageOrigin::ToolCall(sender), _),
        EventPayload::ToolResult(result),
        EventPayload::Input(..),
        EventPayload::Input(..),
        EventPayload::ModelResponse(second),
        EventPayload::ToolResult(error),
        EventPayload::ModelResponse(answer),
        EventPayload::TurnEnd(TurnEnd::Completed),
        EventPayload::Input(id, ..),
        EventPayload::ModelResponse(next),
        EventPayload::TurnEnd(TurnEnd::Completed),
    ] = events
    else {
        panic!("unexpected history {events:?}")
    };
    assert!(!format!("{events:?}").contains("Offline title"));
    assert_eq!(*id, 2.into());
    assert_ne!(first.continuation_token, second.continuation_token);
    assert_eq!(*sender, result.call_id);
    assert_ne!(result.call_id, error.call_id);
    assert_eq!(
        result.output.structured_content,
        Some(json!({"square": 49}))
    );
    assert!(error.output.is_error);
    core::assert_matches!(answer.output.as_slice(), [ModelOutput::Reasoning(reasoning), ModelOutput::Text(text), ModelOutput::Opaque(_)]
        if reasoning.content.as_deref() == Some("THOUGHT_MARK") && text == "ANSWER");
    assert_eq!(next.output.first(), Some(&ModelOutput::Text("NEXT".into())));
    for (response, input, read, output, context) in [
        (first, 10, 2, 7, 17),
        (second, 15, 3, 8, 23),
        (answer, 20, 4, 9, 29),
        (next, 25, 5, 10, 35),
    ] {
        assert_eq!(response.usage.input, input);
        assert_eq!(response.usage.cache_read, read);
        assert_eq!(response.usage.output, output);
        assert_eq!(response.usage.context, context);
    }
}

async fn check_restart(store: &Store, agent_id: AgentId) {
    append_foreign_compaction(store, agent_id).await;
    let (_, registry) = providers(store.clone());
    let models = registry();
    let message = Message {
        id: 5.into(),
        origin: MessageOrigin::Client,
        mode: MessageMode::Queue,
        content: vec![upload(store, 3, &fs::read("restart.png").unwrap(), "image/png").await],
    };
    store
        .send_message("restart", agent_id, &message)
        .await
        .unwrap();
    fleet_core::run(Check, Check, store, store, &models, Square(store.clone())).await;
    let restarted = history(store).await;
    core::assert_matches!(restarted.as_slice(), [
        .., EventPayload::Compaction(_), EventPayload::Input(id, ..), EventPayload::Compaction(rebuilt),
        EventPayload::ModelResponse(response), EventPayload::TurnEnd(TurnEnd::Completed),
    ] if *id == message.id && response.output.first() == Some(&ModelOutput::Text("RESTARTED".into()))
        && matches!(rebuilt.input.as_slice(), [ModelInput::Compaction(..),
            ModelInput::TurnEnd(TurnEnd::Completed), ModelInput::User(..)]));

    let failure = Message {
        id: 6.into(),
        content: vec![ContentBlock::Text("FAIL_MARK".into())],
        ..message
    };
    store
        .send_message("failure", agent_id, &failure)
        .await
        .unwrap();
    let error = ExpectStall("agy root Stop reported ERROR");
    fleet_core::run(Check, error, store, store, &models, Square(store.clone())).await;
    models.shutdown().await;
    let state = store.agent_state(agent_id).await.unwrap().unwrap();
    assert!(state.is_stalled);
    let events = history(store).await;
    core::assert_matches!(events.as_slice(), [
        .., EventPayload::Input(id, ..), EventPayload::ModelResponse(call),
        EventPayload::ToolResult(result), EventPayload::ModelResponse(sibling), EventPayload::ToolResult(other),
    ] if *id == failure.id && call.usage.input == 35 && sibling.usage.input == 0
        && result.output.is_error && other.output.is_error && result.call_id != other.call_id);
}
