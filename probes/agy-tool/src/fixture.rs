//! Real Fleet role, driving call and receipts. Only the leaf tools are doubles.

use crate::plugin_tool_access::{NestedCalls, PluginToolAccess};
use fleet_core::{
    Agent, AgentId, ClientStore as _, Configured, ConfiguredTool, ContentBlock, JsonObject,
    Message, MessageMode, MessageOrigin, ModelOutput, ModelProvenance, ModelResponse, ModelUsage,
    Role, RoleTool, RoleToolkit, RuntimeStore as _, Tool, ToolCall, ToolCallId, ToolContext,
    ToolEvent, ToolKey, ToolName, ToolOutput, Toolkit, ToolkitName, Tools, ToolsErrorKind,
};
use fleet_kit::RoleStore as _;
use fleet_store::Store;
use futures_util::{Stream, stream};
use serde_json::json;
use std::{
    collections::BTreeMap,
    fmt,
    sync::{Arc, Mutex},
};
use tokio::sync::Notify;

#[derive(Default)]
pub struct Warehouse {
    pub case: String,
    pub executions: Mutex<Vec<(ToolCallId, bool)>>,
    pub blocked: Notify,
    pub interrupted: Mutex<Vec<ToolCallId>>,
}

#[derive(Debug)]
pub struct Offline;

impl fmt::Display for Offline {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("warehouse offline")
    }
}

impl std::error::Error for Offline {}

impl fleet_core::Error<ToolsErrorKind> for Offline {
    fn kind(&self) -> ToolsErrorKind {
        ToolsErrorKind::Other
    }
}

fn definition(name: &str) -> Tool {
    let schema = json!({
        "type": "object", "additionalProperties": false, "required": ["query"],
        "properties": {"query": {"type": "string", "minLength": 1, "maxLength": 64}}
    });
    Tool {
        name: name.into(),
        description: Some(
            match name {
                "catalog:lookup" => "Find the SKU by part name",
                "inventory:count" => "Look up available stock by SKU",
                _ => "NOT_FOR_DELEGATION",
            }
            .into(),
        ),
        is_async: name == "jobs:wait",
        input_schema: schema.as_object().unwrap().clone(),
        output_schema: None,
        extensions: JsonObject::new(),
    }
}

pub fn text(value: &str) -> ToolOutput {
    ToolOutput {
        content: vec![ContentBlock::Text(value.into())],
        is_error: false,
        structured_content: None,
    }
}

impl Tools for Warehouse {
    type Error = Offline;

    async fn load(
        &self,
        tools: &[ToolName],
        kits: &[ToolkitName],
    ) -> Result<(Vec<Tool>, Vec<Toolkit>), Offline> {
        let tools = tools.iter().map(|name| definition(name.as_ref())).collect();
        let kits = kits
            .iter()
            .map(|name| Toolkit {
                name: name.clone(),
                tools: BTreeMap::from([("find".into(), definition("catalog:lookup"))]),
            })
            .collect();
        Ok((tools, kits))
    }

    fn execute(
        &self,
        context: &ToolContext,
        retry: bool,
        input: &JsonObject,
    ) -> impl Stream<Item = Result<ToolEvent, Offline>> + Send {
        stream::once(async move {
            println!("  execute {} retry={retry} {input:?}", context.call_id);
            self.executions
                .lock()
                .unwrap()
                .push((context.call_id.clone(), retry));
            if self.case == "interrupt" {
                self.blocked.notify_one();
                return std::future::pending().await;
            }
            let output = match &context.tool {
                ConfiguredTool::Toolkit(kit, alias) => {
                    assert_eq!(kit.name.as_ref(), "catalog:parts");
                    assert_eq!(alias.as_ref(), "find");
                    assert_eq!(input["query"], "gasket");
                    text("SKU-842")
                }
                ConfiguredTool::Tool(tool) => {
                    assert_eq!(tool.name.as_ref(), "inventory:count");
                    assert_eq!(tool.config["depot"], "east");
                    if matches!(self.case.as_str(), "retry" | "conflict" | "corrected") && !retry {
                        return Err(Offline);
                    }
                    match input["query"].as_str().unwrap() {
                        "SKU-842" => text("17 available"),
                        "missing" => ToolOutput {
                            is_error: true,
                            ..text("Unknown SKU")
                        },
                        _ => panic!("unexpected stock request"),
                    }
                }
            };
            Ok(ToolEvent::Output(output))
        })
    }

    async fn interrupt(
        &self,
        context: &ToolContext,
        _: &JsonObject,
    ) -> Result<ToolOutput, Offline> {
        self.interrupted
            .lock()
            .unwrap()
            .push(context.call_id.clone());
        Ok(text("stopped"))
    }

    async fn unknown_tool_output(&self, _: AgentId, _: &ToolCall) -> Result<ToolOutput, Offline> {
        panic!("unexpected unknown tool")
    }
}

fn configured<N: for<'a> From<&'a str>>(name: &str) -> Configured<N> {
    Configured {
        name: name.into(),
        config: JsonObject::new(),
    }
}

pub async fn prepare(tools: &Arc<Warehouse>, task: &str) -> (Store, PluginToolAccess<Warehouse>) {
    let store = Store::memory().unwrap();
    let calls = Arc::new(NestedCalls::new(64 * 1024));
    calls.bind(tools);
    let tool = |name, is_hidden| RoleTool {
        tool: configured(name),
        is_hidden,
    };
    let mut stock = tool("inventory:count", false);
    stock.tool.config.insert("depot".into(), "east".into());
    let role = Role {
        name: "parent".into(),
        parameters: BTreeMap::new(),
        model: configured("model"),
        tools: BTreeMap::from([
            ("delegate".into(), tool("agent:agy", false)),
            ("stock".into(), stock),
            ("secret".into(), tool("inventory:count", true)),
            ("wait".into(), tool("jobs:wait", false)),
            ("write".into(), tool("files:write", false)),
        ]),
        toolkits: BTreeMap::from([(
            "parts".into(),
            RoleToolkit {
                toolkit: configured("catalog:parts"),
                is_hidden: false,
            },
        )]),
        system_prompt: String::new(),
        compaction: None,
        extensions: JsonObject::new(),
    };
    store.put_role("role", &role, None).await.unwrap();
    let agent = Agent {
        id: 1.into(),
        role: configured("parent"),
        extensions: JsonObject::new(),
    };
    let message = Message {
        id: 1.into(),
        origin: MessageOrigin::Client,
        mode: MessageMode::Queue,
        content: vec![ContentBlock::Text("Check supplies".into())],
    };
    store
        .create_agent("create", &agent, Some(&message))
        .await
        .unwrap();
    store.consume_messages(agent.id, None, true).await.unwrap();
    let call = ToolCall {
        id: "drive".into(),
        tool: ToolKey::Tool("delegate".into()),
        is_async: false,
        input: JsonObject::from_iter([("task".into(), task.into())]),
    };
    let response = ModelResponse {
        output: vec![ModelOutput::ToolCall(call)],
        usage: ModelUsage {
            input: 1,
            output: 1,
            cache_read: 0,
            cache_write: 0,
            context: 2,
        },
        provenance: ModelProvenance {
            provider_id: "fixture".into(),
            model_id: "model".into(),
        },
        continuation_token: None,
    };
    store
        .append_model_response(agent.id, 0.into(), false, &response)
        .await
        .unwrap();
    assert!(
        !store
            .prepare_tool_call(agent.id, &"drive".into())
            .await
            .unwrap()
    );
    let access = PluginToolAccess::new(store.clone(), agent.id, "drive".into(), calls);
    (store, access)
}
