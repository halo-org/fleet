//! Executable experiment only, not a provider.
#![cfg(test)]
#[path = "../../fleet/src/plugin_tool_access.rs"]
mod nested;
mod tests;

use fleet_core::*;
use fleet_kit::{RoleStore as _, ToolAccess as _};
use fleet_store::{DatabaseRequest, DatabaseResult, Store, StoreError};
use futures_util::{Stream, stream};
use nested::{NestedCalls, PluginToolAccess, PluginToolAccessError};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    convert::Infallible,
    sync::{Arc, Mutex},
};

// A closed construction, not defaults merged with untrusted input.
#[derive(Clone)]
enum Field {
    Fixed(String),
    Text(&'static str),
    Caller,
    Tuple(Vec<Field>),
}

impl Field {
    fn fill(self, agent: AgentId, args: &mut JsonObject) -> Option<Value> {
        Some(match self {
            Self::Fixed(value) => value.into(),
            Self::Caller => u128::from(agent).to_string().into(),
            Self::Text(name) => Value::String(args.remove(name)?.as_str()?.into()),
            Self::Tuple(fields) => Value::Array(
                fields
                    .into_iter()
                    .map(|f| f.fill(agent, args))
                    .collect::<Option<_>>()?,
            ),
        })
    }
}

#[derive(Clone)]
struct Binding {
    target: &'static str,
    fields: Vec<(&'static str, Field)>,
}

impl Binding {
    fn apply(self, agent: AgentId, mut args: JsonObject) -> Option<JsonObject> {
        let mut input = JsonObject::new();
        for (name, field) in self.fields {
            input.insert(name.into(), field.fill(agent, &mut args)?);
        }
        args.is_empty().then_some(input)
    }
}

struct Host {
    store: Store,
    calls: Arc<NestedCalls<Self>>,
    grants: Mutex<BTreeMap<(AgentId, String), Binding>>,
}

fn key(name: &str) -> ToolKey {
    ToolKey::Tool(name.into())
}
fn object(value: Value) -> JsonObject {
    value.as_object().unwrap().clone()
}
fn output(value: Value, is_error: bool) -> ToolOutput {
    ToolOutput {
        content: vec![],
        structured_content: Some(value),
        is_error,
    }
}

impl Host {
    fn new(store: &Store) -> Arc<Self> {
        let host = Arc::new(Self {
            store: store.clone(),
            calls: Arc::new(NestedCalls::new(65536)),
            grants: Mutex::default(),
        });
        host.calls.bind(&host);
        host
    }
    fn access(&self, child: AgentId) -> PluginToolAccess<Self> {
        PluginToolAccess::new(
            self.store.clone(),
            child,
            "drive".into(),
            self.calls.clone(),
        )
    }
    fn grant(&self, child: AgentId, id: &str, binding: Binding) {
        assert!(
            self.grants
                .lock()
                .unwrap()
                .insert((child, id.into()), binding)
                .is_none()
        );
    }
    async fn run(&self, ctx: &ToolContext, retry: bool, input: &JsonObject) -> ToolOutput {
        let ConfiguredTool::Tool(tool) = &ctx.tool else {
            unreachable!()
        };
        assert_eq!(tool.name.as_ref(), "probe:apply");
        let id = tool.config["slot"].as_str().unwrap().to_owned();
        let binding = self
            .grants
            .lock()
            .unwrap()
            .get(&(ctx.agent_id, id))
            .cloned();
        let Some(binding) = binding else {
            return output(json!("denied"), true);
        };
        let target = binding.target;
        let Some(args) = binding.apply(ctx.agent_id, input.clone()) else {
            return output(json!("bad input"), true);
        };
        match target {
            "sql" => {
                let scope = self.calls.scope(ctx.agent_id, ctx.call_id.clone());
                let request = DatabaseRequest::Sql(Value::Object(args).to_string());
                let DatabaseResult::Rows(rows) = self
                    .store
                    .database(ctx.agent_id, scope.call, &scope.keys, request)
                    .await
                    .unwrap()
                else {
                    panic!("SQL rejected")
                };
                output(serde_json::from_str(&rows).unwrap(), false)
            }
            // Native stand-in for tools:write, only trusted temporary paths in these tests.
            "write" if retry => output(json!("unsafe to retry"), true),
            "write" => {
                let path = args["path"].as_str().unwrap();
                std::fs::write(path, args["content"].as_str().unwrap()).unwrap();
                output(json!(format!("Wrote to {path}")), false)
            }
            "read" => output(
                json!(std::fs::read_to_string(args["path"].as_str().unwrap()).unwrap()),
                false,
            ),
            _ => unreachable!(),
        }
    }
}

impl Tools for Host {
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
                    input_schema: JsonObject::new(),
                    output_schema: None,
                    extensions: JsonObject::new(),
                    is_async: false,
                })
                .collect(),
            vec![],
        ))
    }
    fn execute(
        &self,
        ctx: &ToolContext,
        retry: bool,
        input: &JsonObject,
    ) -> impl Stream<Item = Result<ToolEvent, Infallible>> + Send {
        stream::once(async move { Ok(ToolEvent::Output(self.run(ctx, retry, input).await)) })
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

async fn drive(store: &Store, id: AgentId) {
    store.consume_messages(id, None, true).await.unwrap();
    let response = ModelResponse {
        output: vec![ModelOutput::ToolCall(ToolCall {
            id: "drive".into(),
            tool: key("drive"),
            input: JsonObject::new(),
            is_async: true,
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
        .append_model_response(id, 0.into(), true, &response)
        .await
        .unwrap();
}

async fn setup(store: &Store) {
    let parent = Agent {
        id: 1.into(),
        role: Configured {
            name: "owner".into(),
            config: JsonObject::new(),
        },
        extensions: JsonObject::new(),
    };
    let msg = Message {
        id: 1.into(),
        origin: MessageOrigin::Client,
        mode: MessageMode::Queue,
        content: vec![],
    };
    store
        .create_agent("owner", &parent, Some(&msg))
        .await
        .unwrap();
    drive(store, parent.id).await;
    let role = Role {
        name: "writer".into(),
        model: Configured {
            name: "test:model".into(),
            config: JsonObject::new(),
        },
        parameters: BTreeMap::from([(
            "ticket".into(),
            RoleParameter {
                target: RoleParameterTarget::Tool("publish".into(), vec!["slot".into()]),
                extensions: JsonObject::new(),
            },
        )]),
        tools: BTreeMap::from([(
            "publish".into(),
            RoleTool {
                tool: Configured {
                    name: "probe:apply".into(),
                    config: JsonObject::new(),
                },
                is_hidden: false,
            },
        )]),
        toolkits: BTreeMap::new(),
        system_prompt: String::new(),
        compaction: None,
        extensions: JsonObject::new(),
    };
    store.put_role("writer", &role, None).await.unwrap();
}

async fn spawn(store: &Store, name: &str) -> AgentId {
    let tasks = store
        .agent_task_access(1.into(), "drive".into())
        .nested(vec![(0, name.into())]);
    let role = Configured {
        name: "writer".into(),
        config: object(json!({"ticket":"v1"})),
    };
    let (_, child) = tasks
        .spawn_task("spawn", name, &role, &JsonObject::new(), Some("work"))
        .await
        .unwrap();
    drive(store, child).await;
    child
}
