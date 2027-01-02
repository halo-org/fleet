//! Scratch only: compile the real nested adapter without building the server and WASM.
#[path = "../../../fleet/src/plugin_tool_access.rs"]
mod nested;

use super::{Store, StoreError, response, root};
use core::convert::Infallible;
use fleet_core::*;
use fleet_kit::{RoleStore as _, ToolAccess as _};
use futures_util::{FutureExt as _, Stream, stream};
use nested::{NestedCalls, PluginToolAccess, PluginToolAccessError};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

struct Probe {
    store: Store,
    calls: Arc<NestedCalls<Self>>,
    expected: BTreeMap<AgentId, &'static str>,
    executed: Mutex<Vec<AgentId>>,
}

fn key(name: &str) -> ToolKey {
    ToolKey::Tool(name.into())
}

impl Models for Probe {
    type Error = Infallible;
    async fn get(&self, name: &ModelName) -> Result<Option<Model>, Infallible> {
        Ok(Some(Model {
            name: name.clone(),
            context_window: 8192,
            compaction_threshold: None,
            extensions: JsonObject::new(),
        }))
    }
    fn generate(
        &self,
        ctx: &ModelContext,
        _: Option<&ModelContinuation>,
        input: &[ModelInput],
    ) -> impl Stream<Item = Result<ModelResponseChunk, Infallible>> + Send {
        let alias = self.expected[&ctx.agent_id];
        assert_eq!(
            ctx.tools.iter().map(|t| t.key.clone()).collect::<Vec<_>>(),
            [key(alias)]
        );
        let output = if let Some(ModelInput::ToolResult(result)) = input.last() {
            assert!(!result.output.is_error);
            ModelOutput::Text("done".into())
        } else {
            ModelOutput::ToolCall(ToolCall {
                id: "direct".into(),
                tool: key(alias),
                input: JsonObject::new(),
                is_async: false,
            })
        };
        stream::iter([Ok(ModelResponseChunk::ResponseEnd(response(vec![output])))])
    }
    async fn compact(
        &self,
        _: &ModelContext,
        _: Option<&ModelContinuation>,
        _: &[ModelInput],
        _: Option<&str>,
    ) -> Result<ModelCompactionResponse, Infallible> {
        unreachable!()
    }
}

impl Probe {
    async fn allowed(&self, id: AgentId, name: &ToolName) -> bool {
        self.store
            .live_grant(id)
            .await
            .unwrap()
            .is_some_and(|alias| name.as_ref() == format!("probe:{alias}"))
    }

    async fn invoke(&self, ctx: &ToolContext) -> ToolOutput {
        let ConfiguredTool::Tool(tool) = &ctx.tool else {
            unreachable!()
        };
        let id = ctx.agent_id;
        assert!(self.allowed(id, &tool.name).await);
        self.executed.lock().unwrap().push(id);
        if ctx.call_id.as_ref() == "direct" {
            let access = PluginToolAccess::new(
                self.store.clone(),
                id,
                ctx.call_id.clone(),
                self.calls.clone(),
            );
            let alias = self.expected[&id];
            let other = if alias == "red" { "blue" } else { "red" };
            let list = access.list().await.unwrap();
            assert!(list.iter().any(|t| t.is_hidden && t.key == key("secret")));
            assert!(list.iter().any(|t| t.key == key(alias)));
            assert!(!list.iter().any(|t| t.key == key(other)));
            let input = JsonObject::new();
            let err = access.call("guess", &key(other), &input).await.unwrap_err();
            assert!(matches!(err, PluginToolAccessError::ToolNotFound(_)));
            for _ in 0..2 {
                access.call("same", &key(alias), &input).await.unwrap();
            }
        }
        super::result("ok").output
    }
}

impl Tools for Probe {
    type Error = Infallible;
    async fn load(
        &self,
        names: &[ToolName],
        _: &[ToolkitName],
    ) -> Result<(Vec<Tool>, Vec<Toolkit>), Infallible> {
        Ok((
            names
                .iter()
                .map(|name| Tool {
                    name: name.clone(),
                    description: None,
                    is_async: false,
                    input_schema: JsonObject::new(),
                    output_schema: None,
                    extensions: JsonObject::new(),
                })
                .collect(),
            vec![],
        ))
    }
    fn execute(
        &self,
        ctx: &ToolContext,
        _: bool,
        _: &JsonObject,
    ) -> impl Stream<Item = Result<ToolEvent, Infallible>> + Send {
        stream::once(async move { Ok(ToolEvent::Output(self.invoke(ctx).boxed().await)) })
    }
    async fn interrupt(&self, _: &ToolContext, _: &JsonObject) -> Result<ToolOutput, Infallible> {
        unreachable!()
    }
    async fn unknown_tool_output(
        &self,
        _: AgentId,
        _: &ToolCall,
    ) -> Result<ToolOutput, Infallible> {
        unreachable!()
    }
}

struct Driver;
impl IdleHandler for Driver {
    async fn on_idle(&self) {}
}
impl ErrorHandler for Driver {
    fn handle_error<E: core::error::Error>(&self, error: E) -> impl Future<Output = ()> + Send {
        let message = format!("{error:?}");
        async move { panic!("{message}") }
    }
    fn handle_error_with_backoff<E: core::error::Error>(
        &self,
        error: E,
        _: u32,
    ) -> impl Future<Output = ()> + Send {
        self.handle_error(error)
    }
}

#[test]
fn same_role() {
    futures_executor::block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("probe.redb");
        let store = Store::open(&db).unwrap();
        root(&store).await;
        let worker = Configured {
            name: RoleName::from("worker"),
            config: JsonObject::new(),
        };
        let role = Role {
            name: worker.name.clone(),
            model: Configured {
                name: "model".into(),
                config: JsonObject::new(),
            },
            tools: BTreeMap::from([(
                "secret".into(),
                RoleTool {
                    tool: Configured {
                        name: "base".into(),
                        config: JsonObject::new(),
                    },
                    is_hidden: true,
                },
            )]),
            toolkits: BTreeMap::new(),
            parameters: BTreeMap::new(),
            system_prompt: String::new(),
            compaction: None,
            extensions: JsonObject::new(),
        };
        store.put_role("worker", &role, None).await.unwrap();
        let spawn = async |store: &Store, call: &str, alias: &str| {
            store
                .agent_task_access(1.into(), call.into())
                .grant(alias)
                .spawn_task("spawn", call, &worker, &JsonObject::new(), Some("go"))
                .await
        };
        let err = spawn(&store, "drive", "secret").await.unwrap_err();
        assert!(matches!(err, StoreError::AgentDenied));
        let (_, red) = spawn(&store, "drive", "red").await.unwrap();
        let (_, blue) = spawn(&store, "other", "blue").await.unwrap();
        for call in ["drive", "other"] {
            store
                .suspend_tool_call(1.into(), &call.into(), None)
                .await
                .unwrap();
        }
        drop(store);
        let store = Store::open(&db).unwrap();
        let retry = spawn(&store, "drive", "red").await.unwrap();
        assert_eq!(retry.1, red);
        let err = spawn(&store, "drive", "blue").await.unwrap_err();
        assert!(matches!(err, StoreError::IdempotencyConflict));
        let probe = Arc::new(Probe {
            store: store.clone(),
            calls: Arc::new(NestedCalls::new(4096)),
            expected: BTreeMap::from([(red, "red"), (blue, "blue")]),
            executed: Mutex::default(),
        });
        probe.calls.bind(&probe);
        fleet_core::run(Driver, Driver, &store, &store, &*probe, &*probe).await;
        for id in [red, blue] {
            assert_eq!(
                probe
                    .executed
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|a| **a == id)
                    .count(),
                2
            );
        }
        assert!(!probe.allowed(red, &"probe:blue".into()).await);
        store
            .interrupt_tool_calls("cancel", 1.into(), &["drive".into()])
            .await
            .unwrap();
        assert!(!probe.allowed(red, &"probe:red".into()).await);
        assert!(probe.allowed(blue, &"probe:blue".into()).await);
        assert_eq!(spawn(&store, "drive", "red").await.unwrap().1, red);
        assert!(!probe.allowed(red, &"probe:red".into()).await);
        assert_eq!(store.get(&role.name).await.unwrap(), Some(role));
    });
}
