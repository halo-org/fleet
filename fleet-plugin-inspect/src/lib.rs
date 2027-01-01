//! Read-only tools for inspecting agents and their committed histories.

mod bindings;
mod history;

use self::bindings::{
    exports::fleet::providers::{
        setup::{self, ProcessAccess, RegistryAccess, RequiredAccess, RoleAccess, SkillAccess},
        tools::{Guest, MaxAge, Recovery, ToolEvent, ToolList, Toolkit, ToolsError},
    },
    fleet::providers::{
        configuration,
        inspection::{self, Failure, Scan},
        types::{AgentId, ContentBlock, Tool, ToolContext, ToolOutput},
    },
};
use serde::Deserialize;
use serde_json::{Value, json};
use wit_bindgen::StreamReader;

struct Inspect;

const MAX_BYTES: usize = 120 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct List {
    parent: Option<String>,
    state: Option<String>,
    role: Option<String>,
    position: Option<String>,
    limit: Option<u32>,
    #[serde(default)]
    wait: bool,
    revision: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Subject {
    agent: Option<String>,
}

fn id(value: &str) -> Result<AgentId, Failure> {
    let id = decimal(value)?;
    Ok(AgentId {
        high: u64::try_from(id >> 64).expect("high bits"),
        low: u64::try_from(id & u128::from(u64::MAX)).expect("low bits"),
    })
}

fn decimal(value: &str) -> Result<u128, Failure> {
    value
        .bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| value.parse().ok())
        .flatten()
        .ok_or_else(|| Failure::Invalid("Expected a decimal string ID or cursor.".into()))
}

fn parse<T: serde::de::DeserializeOwned>(input: &str) -> Result<T, Failure> {
    serde_json::from_str(input).map_err(|error| Failure::Invalid(error.to_string()))
}

async fn run(context: ToolContext, input: &str) -> Result<ToolOutput, Failure> {
    let (structured, limit) = match context.tool.name.as_str() {
        "list_agents" => {
            let query: List = parse(input)?;
            let parent = query.parent.as_deref().map(id).transpose()?;
            let page = if query.wait {
                if query.role.is_some()
                    || query.state.is_some()
                    || query.position.is_some()
                    || query.limit.is_some()
                {
                    return Err(Failure::Invalid(
                        "Use filters, position and limit only for scans.".into(),
                    ));
                }
                let revision = query.revision.ok_or_else(|| {
                    Failure::Invalid("Pass a collection revision to wait for changes.".into())
                })?;
                crate::decimal(&revision)?;
                inspection::changes(parent, revision).await?
            } else {
                if query.revision.is_some() {
                    return Err(Failure::Invalid("Use revision only with wait.".into()));
                }
                inspection::agents(Scan {
                    parent,
                    role: query.role,
                    state: query.state,
                    position: query.position,
                    limit: query.limit.unwrap_or(20),
                })
                .await?
            };
            (page, MAX_BYTES)
        }
        "inspect_agent" => {
            let query: Subject = parse(input)?;
            let agent = query
                .agent
                .as_deref()
                .map(id)
                .transpose()?
                .unwrap_or(context.agent_id);
            (inspection::inspect(agent).await?, MAX_BYTES)
        }
        "read_agent" => history::read(context.agent_id, input).await?,
        _ => return Err(Failure::Invalid("Unknown tool.".into())),
    };
    let value: Value =
        serde_json::from_str(&structured).map_err(|error| Failure::Other(error.to_string()))?;
    let pretty = serde_json::to_string_pretty(&value).expect("JSON value");
    let text = if pretty.len() <= limit {
        pretty
    } else {
        structured.clone()
    };
    Ok(ToolOutput {
        content: vec![ContentBlock::Text(text)],
        structured_content: Some(structured),
        is_error: false,
    })
}

fn error(message: String) -> ToolOutput {
    ToolOutput {
        content: vec![ContentBlock::Text(message)],
        structured_content: None,
        is_error: true,
    }
}

#[expect(clippy::unused_async_trait_impl, reason = "matches the WIT exports")]
impl Guest for Inspect {
    async fn list_tools() -> Result<ToolList, ToolsError> {
        let agent =
            json!({"type":"string","description":"Decimal agent ID. Defaults to the caller."});
        let tools = vec![
            tool(
                "list_agents",
                "List agents",
                "Scan roots or the children of parent. Pass next as position until null, even on empty pages. With wait and revision instead, return the next unfiltered change group for the same parent.",
                &json!({
                    "parent": {"type": "string"},
                    "state": {"enum": ["pending", "busy", "snoozed", "settled", "idle", "working", "ended"]},
                    "role": {"type": "string"},
                    "position": {"type": "string"},
                    "wait": {"type": "boolean"},
                    "revision": {"type": "string"},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 100}
                }),
            ),
            tool(
                "inspect_agent",
                "Inspect agent",
                "Read state, model, pending tasks, stalls, last turn outcome and latest event cursor without reading the conversation.",
                &json!({"agent":agent}),
            ),
            tool(
                "read_agent",
                "Read agent history",
                "Read committed events forward after or backward before an exclusive cursor. With wait, wait forward for a match or ended. Use after: now for future only. Continue with next while more. For oversized events pass chunk.cursor as event and chunk.next_offset as offset with the same detail.",
                &history::schema(&agent),
            ),
        ];
        Ok(ToolList {
            toolkits: vec![Toolkit {
                name: "default".into(),
                tools: tools
                    .iter()
                    .map(|tool| (tool.name.clone(), tool.name.clone()))
                    .collect(),
            }],
            tools,
            max_age: MaxAge::UntilReplaced,
        })
    }

    async fn execute(
        context: ToolContext,
        _is_retry: bool,
        input: String,
    ) -> StreamReader<Result<ToolEvent, ToolsError>> {
        let (mut writer, reader) = bindings::wit_stream::new();
        drop(wit_bindgen::spawn_local(async move {
            let result = match run(context, &input).await {
                Ok(output) => Ok(output),
                Err(Failure::Invalid(message)) => Ok(error(message)),
                Err(Failure::Unavailable) => Ok(error(
                    "Agent unavailable or outside the inspection scope.".into(),
                )),
                Err(Failure::Other(message)) => Err(ToolsError {
                    recovery: Recovery::Unknown,
                    message: format!("Failed to inspect agents: {message}"),
                }),
            };
            drop(writer.write_one(result.map(ToolEvent::Output)).await);
        }));
        reader
    }

    async fn interrupt(_: ToolContext, _: String) -> Result<ToolOutput, ToolsError> {
        Ok(error("Inspection interrupted.".into()))
    }
}

fn tool(name: &str, title: &str, description: &str, properties: &Value) -> Tool {
    Tool {
        name: name.into(),
        description: Some(description.into()),
        is_async: false,
        input_schema: json!({"type":"object","properties":properties,"additionalProperties":false})
            .to_string(),
        output_schema: None,
        extensions: json!({"fleet.title":title}).to_string(),
    }
}

#[expect(clippy::unused_async_trait_impl, reason = "matches the WIT exports")]
impl setup::Guest for Inspect {
    async fn schema() -> String {
        json!({"type":"object","properties":{},"additionalProperties":false}).to_string()
    }

    async fn requirements() -> Result<RequiredAccess, String> {
        if configuration::get() != "{}" {
            return Err("Inspection takes no provider configuration.".into());
        }
        Ok(RequiredAccess {
            databases: false,
            blobs: false,
            http: Vec::new(),
            websockets: Vec::new(),
            filesystem: Vec::new(),
            process: ProcessAccess::None,
            workers: false,
            credentials: false,
            workspace: false,
            workspaces: false,
            roles: RoleAccess::None,
            skills: SkillAccess::None,
            agents: false,
            agent_tasks: false,
            inspection: true,
            tool_calls: false,
            tool_access: false,
            registry: RegistryAccess::None,
        })
    }
}

#[cfg(target_arch = "wasm32")]
bindings::export!(Inspect with_types_in bindings);
