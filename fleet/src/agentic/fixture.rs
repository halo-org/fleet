use crate::{NestedCalls, TaskModels};
use core::{convert::Infallible, fmt, future, time::Duration};
use fleet_core::{
    Agent, AgentId, ClientStore as _, Configured, ConfiguredTool, ContentBlock, EventPayload,
    JsonObject, Message, MessageMode, MessageOrigin, Model, ModelCompactionResponse, ModelContext,
    ModelContinuation, ModelInput, ModelName, ModelOutput, ModelProvenance, ModelResponse,
    ModelResponseChunk, ModelUsage, Models, ModelsErrorKind, Role, RoleTool, RuntimeStore as _,
    Tool, ToolCall, ToolContext, ToolEvent, ToolName, ToolOutput, Toolkit, ToolkitName, Tools,
    TurnEnd,
};
use fleet_kit::RoleStore as _;
use fleet_store::Store;
use futures_util::{Stream, TryStreamExt as _, stream};
use std::{collections::BTreeMap, sync::Arc};
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinHandle,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    Suspend,
    Yield,
    Live,
}

type Gate = (&'static str, oneshot::Sender<()>);

pub(super) struct Probe {
    pub store: Store,
    pub mode: Mode,
    pub calls: Arc<NestedCalls<Self>>,
    pub gates: mpsc::UnboundedSender<Gate>,
}

pub(super) struct Run {
    task: JoinHandle<()>,
    gates: mpsc::UnboundedReceiver<Gate>,
}

impl Run {
    pub fn start(store: &Store, mode: Mode) -> Self {
        let (sender, gates) = mpsc::unbounded_channel();
        let probe = Arc::new(Probe {
            store: store.clone(),
            mode,
            calls: Arc::new(NestedCalls::new(64 * 1024)),
            gates: sender,
        });
        probe.calls.bind(&probe);
        let models = TaskModels::new(probe.clone(), store.clone());
        let task = tokio::spawn(fleet_core::run(
            probe.clone(),
            crate::ErrorHandler,
            store.clone(),
            store.clone(),
            models,
            probe,
        ));
        Self { task, gates }
    }

    pub async fn hold(&mut self, expected: &str) -> oneshot::Sender<()> {
        let (point, release) = self.gates.recv().await.unwrap();
        assert_eq!(point, expected);
        release
    }

    pub async fn step(&mut self, expected: &str) {
        self.hold(expected).await.send(()).unwrap();
    }

    pub async fn finish(mut self) {
        if let Some((point, _)) = self.gates.recv().await {
            panic!("unexpected {point}");
        }
        self.task.await.unwrap();
    }

    pub async fn crash(self) {
        self.task.abort();
        assert!(self.task.await.unwrap_err().is_cancelled());
    }
}

impl Probe {
    pub async fn pause(&self, point: &'static str) {
        let (sender, receiver) = oneshot::channel();
        self.gates.send((point, sender)).unwrap();
        receiver.await.unwrap();
    }
}

impl fleet_core::IdleHandler for Probe {
    async fn on_idle(&self) {}
}

// === Model routing and a second, ordinary model ===

#[derive(Debug)]
pub(super) struct InvalidContinuation;

impl fmt::Display for InvalidContinuation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("foreign session")
    }
}

impl core::error::Error for InvalidContinuation {}

impl fleet_core::Error<ModelsErrorKind> for InvalidContinuation {
    fn kind(&self) -> ModelsErrorKind {
        ModelsErrorKind::InvalidContinuation
    }
}

impl Models for Probe {
    type Error = InvalidContinuation;

    fn get(
        &self,
        name: &ModelName,
    ) -> impl Future<Output = Result<Option<Model>, Self::Error>> + Send {
        future::ready(Ok(Some(Model {
            name: name.clone(),
            context_window: 8192,
            compaction_threshold: 4096,
            extensions: JsonObject::new(),
        })))
    }

    fn generate(
        &self,
        context: &ModelContext,
        continuation: Option<&ModelContinuation>,
        input: &[ModelInput],
    ) -> impl Stream<Item = Result<ModelResponseChunk, Self::Error>> + Send {
        stream::once(async move {
            let name = context.model.name.as_ref();
            let mut position = input.len();
            if let Some(token) = continuation {
                if token.provenance.provider_id != name {
                    self.pause("reject continuation").await;
                    return Err(InvalidContinuation);
                }
                position = position.checked_add(token.token.parse().unwrap()).unwrap();
            }
            let output = match name {
                "native" => super::route(input, position, self.mode),
                "plain" => {
                    assert!(context.tools.is_empty());
                    let [
                        ModelInput::User(_, start),
                        ModelInput::Assistant(_, calls),
                        ModelInput::ToolResult(_),
                        ModelInput::User(_, east),
                        ModelInput::Assistant(..),
                        ModelInput::ToolResult(_),
                        ModelInput::User(_, brief),
                        ModelInput::Assistant(..),
                        ModelInput::ToolResult(result),
                        ModelInput::ToolResult(_),
                        ModelInput::Assistant(_, answer),
                        ModelInput::User(_, next),
                    ] = input
                    else {
                        panic!("expected rebuilt conversation")
                    };
                    assert_eq!(
                        [text(start), text(east), text(brief), text(next)],
                        ["gasket", "east", "brief", "repeat"]
                    );
                    let [ModelOutput::ToolCall(call), ModelOutput::ToolCall(_)] = calls.as_slice()
                    else {
                        unreachable!()
                    };
                    assert_eq!(call.id, result.call_id);
                    let [ModelOutput::Text(reply)] = answer.as_slice() else {
                        unreachable!()
                    };
                    vec![ModelOutput::Text(format!("plain saw {reply}"))]
                }
                _ => unreachable!(),
            };
            let finished = matches!(output.as_slice(), [ModelOutput::Text(_)]);
            Ok(ModelResponseChunk::ResponseEnd(ModelResponse {
                output,
                provenance: ModelProvenance {
                    provider_id: name.into(),
                    model_id: name.into(),
                },
                usage: ModelUsage {
                    input: 0,
                    output: 0,
                    cache_read: 0,
                    cache_write: 0,
                    context: 0,
                },
                continuation_token: (name == "native" && finished)
                    .then(|| position.checked_add(1).unwrap().to_string()),
            }))
        })
    }

    fn compact(
        &self,
        _: &ModelContext,
        _: Option<&ModelContinuation>,
        _: &[ModelInput],
        _: Option<&str>,
    ) -> impl Future<Output = Result<ModelCompactionResponse, Self::Error>> + Send {
        future::poll_fn(|_| unreachable!("unexpected compaction"))
    }
}

// === Tools ===

impl Tools for Probe {
    type Error = Infallible;

    fn load(
        &self,
        names: &[ToolName],
        _: &[ToolkitName],
    ) -> impl Future<Output = Result<(Vec<Tool>, Vec<Toolkit>), Self::Error>> + Send {
        let tools = names
            .iter()
            .map(|name| Tool {
                name: name.clone(),
                description: None,
                is_async: self.mode == Mode::Live && name.as_ref() == "drive",
                input_schema: JsonObject::new(),
                output_schema: None,
                extensions: JsonObject::new(),
            })
            .collect();
        future::ready(Ok((tools, vec![])))
    }

    fn execute(
        &self,
        context: &ToolContext,
        is_retry: bool,
        input: &JsonObject,
    ) -> impl Stream<Item = Result<ToolEvent, Self::Error>> + Send {
        stream::once(async move {
            let ConfiguredTool::Tool(tool) = &context.tool else {
                unreachable!()
            };
            Ok(match tool.name.as_ref() {
                "drive" => Box::pin(self.drive(context, input)).await,
                "wait" => match self.wait(context, input).await {
                    Ok(event) => event,
                    Err(crate::plugin_tool_calls::PluginToolCallsError::Store(
                        fleet_store::StoreError::ScopeClosed,
                    )) => ToolEvent::Output(interrupted()),
                    Err(error) => panic!("wait: {error}"),
                },
                "lookup" => {
                    self.pause("lookup").await;
                    assert_eq!(input["part"], "gasket");
                    ToolEvent::Output(output("SKU-842"))
                }
                "stock" => {
                    assert_eq!(input["sku"], "SKU-842");
                    self.pause(if is_retry { "stock retry" } else { "stock" })
                        .await;
                    ToolEvent::Output(output("east 17, west 9"))
                }
                _ => unreachable!(),
            })
        })
    }

    fn interrupt(
        &self,
        context: &ToolContext,
        _: &JsonObject,
    ) -> impl Future<Output = Result<ToolOutput, Self::Error>> + Send {
        assert!(context.call_id.as_ref().starts_with("wait-"));
        future::ready(Ok(interrupted()))
    }

    fn unknown_tool_output(
        &self,
        _: AgentId,
        _: &ToolCall,
    ) -> impl Future<Output = Result<ToolOutput, Self::Error>> + Send {
        future::poll_fn(|_| unreachable!("unknown tool"))
    }
}

fn interrupted() -> ToolOutput {
    ToolOutput {
        is_error: true,
        ..output("interrupted")
    }
}

pub(super) fn text(content: &[ContentBlock]) -> String {
    let [ContentBlock::Text(text)] = content else {
        unreachable!()
    };
    text.clone()
}

pub(super) fn output(content: &str) -> ToolOutput {
    ToolOutput {
        content: vec![ContentBlock::Text(content.into())],
        structured_content: None,
        is_error: false,
    }
}

// === Store ===

pub(super) struct Database(pub std::path::PathBuf);

impl Database {
    pub fn new() -> Self {
        let mut bytes = [0; 8];
        getrandom::fill(&mut bytes).unwrap();
        let path =
            std::env::temp_dir().join(format!("fleet-agentic-{}.redb", u64::from_le_bytes(bytes)));
        std::fs::File::create_new(&path).unwrap();
        Self(path)
    }
}

impl Drop for Database {
    fn drop(&mut self) {
        std::fs::remove_file(&self.0).unwrap();
    }
}

fn configured<N: for<'a> From<&'a str>>(name: &str) -> Configured<N> {
    Configured {
        name: name.into(),
        config: JsonObject::new(),
    }
}

pub(super) fn message(id: u128, mode: MessageMode, content: &str) -> Message {
    Message {
        id: id.into(),
        origin: MessageOrigin::Client,
        mode,
        content: vec![ContentBlock::Text(content.into())],
    }
}

pub(super) async fn setup(store: &Store) {
    let role = Role {
        name: "assistant".into(),
        model: configured("native"),
        tools: ["drive", "wait", "lookup", "stock"]
            .map(|name| {
                (
                    name.into(),
                    RoleTool {
                        tool: configured(name),
                        is_hidden: !matches!(name, "drive" | "wait"),
                    },
                )
            })
            .into(),
        parameters: BTreeMap::new(),
        toolkits: BTreeMap::new(),
        system_prompt: String::new(),
        compaction: None,
        extensions: JsonObject::new(),
    };
    store.put_role("role", &role, None).await.unwrap();
    let agent = Agent {
        id: 1.into(),
        role: configured("assistant"),
        extensions: JsonObject::new(),
    };
    store
        .create_agent(
            "create",
            &agent,
            Some(&message(1, MessageMode::Queue, "gasket")),
        )
        .await
        .unwrap();
}

pub(super) async fn head(store: &Store, agent: AgentId) -> fleet_core::EventCursor {
    store
        .agent_state(agent)
        .await
        .unwrap()
        .unwrap()
        .latest_event
        .unwrap()
}

pub(super) async fn history(store: &Store) -> Vec<String> {
    let latest = head(store, 1.into()).await;
    let events = store
        .events(1.into(), latest, None)
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    events
        .into_iter()
        .rev()
        .map(|event| match event.payload {
            EventPayload::Input(_, MessageOrigin::Client, content) => text(&content),
            EventPayload::ModelResponse(response) => match response.output.as_slice() {
                [ModelOutput::ToolCall(call)] => call.id.to_string(),
                [ModelOutput::ToolCall(driver), ModelOutput::ToolCall(wait)] => {
                    format!("{}+{}", driver.id, wait.id)
                }
                [ModelOutput::Text(answer)] => answer.clone(),
                _ => unreachable!(),
            },
            EventPayload::ToolResult(result) => text(&result.output.content),
            EventPayload::TurnEnd(TurnEnd::Completed) => "completed".into(),
            _ => unreachable!(),
        })
        .collect()
}

pub(super) fn test(case: impl Future<Output = ()>) {
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap()
        .block_on(async {
            tokio::time::timeout(Duration::from_secs(10), case)
                .await
                .unwrap();
        });
}
