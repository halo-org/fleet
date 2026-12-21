//! Test-only wiring. No agent workspace resolver or production model grant.
#![expect(
    clippy::unused_async_trait_impl,
    clippy::unwrap_used,
    clippy::use_debug,
    reason = "test doubles and fail-fast diagnostics for the offline probe"
)]
use crate::{
    Wasm, WasmCapabilities, WasmCommand, WasmError, WasmMount, WasmProcessAccess, WasmRegistry,
    WasmWorkspaceAccess,
};
use core::error::Error;
use fleet_core::{
    Agent, AgentId, ClientStore as _, Configured, ContentBlock, ErrorHandler, EventPayload,
    IdleHandler, JsonObject, Message, MessageMode, MessageOrigin, ModelCompactionResponse,
    ModelContext, ModelContinuation, ModelInput, ModelName, ModelOutput, Models, Role, RoleTool,
    RuntimeStore as _, Tool, ToolCall, ToolContext, ToolEvent, ToolName, ToolOutput, Toolkit,
    ToolkitName, Tools, TurnEnd,
};
use fleet_kit::{
    RoleStore as _, WorkspaceAccess, WorkspaceBinding, WorkspaceCommand, WorkspaceContext,
    WorkspaceProcess, WorkspaceWrite, Workspaces as _,
};
use fleet_store::Store;
use futures_util::{Stream, TryStreamExt as _, stream};
use serde_json::json;
use std::{collections::BTreeMap, env, fs, path::Path};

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
        assert!(!retry && command.pipe_stdin && command.env.is_empty() && command.cwd.is_none());
        println!(
            "workspace child {}: {} {:?}",
            command.id, command.program, command.args
        );
        self.host.spawn(&self.binding.context, retry, command).await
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

struct Probe {
    unbound: WasmRegistry,
    bound: WasmRegistry,
}

impl Models for Probe {
    type Error = WasmError;

    async fn get(&self, name: &ModelName) -> Result<Option<fleet_core::Model>, WasmError> {
        Models::get(&self.unbound, name).await
    }

    fn generate(
        &self,
        context: &ModelContext,
        continuation: Option<&ModelContinuation>,
        input: &[ModelInput],
    ) -> impl Stream<Item = Result<fleet_core::ModelResponseChunk, WasmError>> + Send {
        self.bound.generate(context, continuation, input)
    }

    async fn compact(
        &self,
        context: &ModelContext,
        continuation: Option<&ModelContinuation>,
        input: &[ModelInput],
        instructions: Option<&str>,
    ) -> Result<ModelCompactionResponse, WasmError> {
        self.unbound
            .compact(context, continuation, input, instructions)
            .await
    }
}

fn providers(home: &Path) -> Probe {
    let wasm = Wasm::new().unwrap();
    let modules = env::var("PROBE_WASM").unwrap();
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
            args: vec!["step.mjs".into()],
            cwd: Some(cwd.into()),
            inherit_env: true,
            env: Vec::new(),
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
                    config: json!({"cwd":cwd}).as_object().unwrap().clone(),
                },
                id: 777.into(),
                agent_id: principal,
            },
            directory: None,
        },
    };
    let grant = WasmWorkspaceAccess::new(move |id| {
        assert_eq!(id, principal);
        fixed.clone()
    })
    .for_agent(principal);
    let component = compile("claude_probe");
    let registry = |workspace_access| {
        let registry = WasmRegistry::new();
        let capabilities = WasmCapabilities {
            workspace_access,
            ..WasmCapabilities::default()
        };
        let provider = wasm
            .provider(&component, &JsonObject::new(), capabilities)
            .unwrap();
        registry.insert("probe", provider).unwrap();
        registry
    };
    Probe {
        unbound: registry(None),
        bound: registry(Some(grant)),
    }
}

struct Square;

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
            input_schema:
                json!({"type":"object","properties":{"n":{"type":"integer"}},"required":["n"]})
                    .as_object()
                    .unwrap()
                    .clone(),
            output_schema: Some(json!({"type":"object"}).as_object().unwrap().clone()),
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
        println!(
            "Fleet executed {:?} square({n}) -> {value}",
            context.call_id
        );
        stream::iter([Ok(ToolEvent::Output(ToolOutput {
            content: vec![],
            structured_content: Some(value),
            is_error: false,
        }))])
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
        _: u32,
    ) -> impl Future<Output = ()> + Send {
        self.handle_error(error)
    }
}

#[tokio::test]
#[ignore = "only via probes/claude/run.sh with isolated loopback"]
async fn committed_result() {
    assert!(
        env::var("PROBE_ORIGIN")
            .unwrap()
            .starts_with("http://127.0.0.1:")
    );
    let network = fs::read_to_string("/proc/net/dev").unwrap();
    assert_eq!(network.lines().skip(2).count(), 1);
    assert!(network.contains("lo:"));
    let models = providers(Path::new(&env::var("HOME").unwrap()));
    let store = Store::memory().unwrap();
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
        content: vec![ContentBlock::Text("Square the chosen number".into())],
    };
    store
        .create_agent("create", &agent, Some(&message))
        .await
        .unwrap();
    fleet_core::run(Check, Check, &store, &store, models, Square).await;
    let history = store
        .events(agent.id, u128::MAX.into(), None)
        .map_ok(|e| e.payload)
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    let [
        EventPayload::TurnEnd(TurnEnd::Completed),
        EventPayload::ModelResponse(answer),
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
    assert!(proposal.continuation_token.is_some());
    assert!(result.output.structured_content.is_some() && result.output.content.is_empty());
    assert_eq!(answer.output, [ModelOutput::Text("DONE".into())]);
    println!("Committed: input -> proposal -> {result:?} -> DONE -> completed");
}
