//! WebAssembly tools for scoped agent execution.

mod bindings;
mod config;
mod workspaces;

pub(crate) use self::{
    bindings::{
        exports::fleet::providers::tools::{
            Guest, MaxAge, Recovery, ToolEvent, ToolList, Toolkit, ToolsError,
        },
        fleet::providers::{
            agents::{
                self, AgentScope, AgentsError, AgentsErrorKind, EventDirection, EventPayload,
                EventQuery, TurnEnd,
            },
            blobs::{self, BlobsErrorKind},
            roles,
            tool_calls::{self, ToolCallsErrorKind},
            types::{
                AgentId, Attachment, BlobId, Configured, ContentBlock, ModelOutput, Tool,
                ToolContext, ToolOutput,
            },
        },
    },
    config::Config,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use wit_bindgen::StreamReader;

const ATTACHMENT_COUNT_LIMIT: usize = 20;
const ATTACHMENT_SIZE_LIMIT: u64 = 40 * 1024 * 1024;

struct Agents;

enum Error {
    Input(String),
    Interrupted,
    Tools(ToolsError),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    role: String,
    #[serde(default)]
    parameters: Map<String, Value>,
    prompt: String,
    #[serde(default, alias = "images")]
    attachments: Vec<String>,
    title: Option<String>,
    task: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Spawn {
    task: String,
    prompt: Option<String>,
    role: String,
    #[serde(default)]
    parameters: Map<String, Value>,
    title: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Stop {
    agent: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Message {
    agent: String,
    prompt: String,
    #[serde(default)]
    attachments: Vec<String>,
}

impl Guest for Agents {
    #[expect(clippy::unused_async_trait_impl, reason = "matches the WIT export")]
    async fn list_tools() -> Result<ToolList, ToolsError> {
        let tools = vec![
            metadata(
                "oneshot_agent",
                "Delegate to agent",
                "Runs a task in a new agent and returns its final text response. The agent \
                 finishes when this call ends.",
                false,
            ),
            metadata(
                "oneshot_agent_async",
                "Delegate to agent in background",
                "Runs a task in a new agent and continues without waiting. Its final text \
                 response arrives as this call's result. The agent finishes when this call ends. \
                 Name the task to wait for or cancel it with other tools.",
                true,
            ),
            metadata(
                "spawn_agent",
                "Start an agent",
                "Queues an optional prompt and returns readiness with id and task, not a response. \
                 Cancel a direct task to stop it. A script can stop its own local child by ID.",
                false,
            ),
            metadata(
                "stop_agent",
                "Stop a local agent",
                "Stops a child created locally by this driving call. Use the ID from \
                 spawn_agent, not the task name. For direct spawns cancel the task instead.",
                false,
            ),
            metadata(
                "message_agent",
                "Message an agent",
                "Queues a prompt for a spawned agent and returns the response to that message. \
                 Does not interrupt the agent.",
                false,
            ),
        ];
        Ok(ToolList {
            toolkits: vec![toolkit("default", &tools)],
            tools,
            max_age: MaxAge::UntilReplaced,
        })
    }

    #[expect(clippy::unused_async_trait_impl, reason = "matches the WIT export")]
    async fn execute(
        context: ToolContext,
        _is_retry: bool,
        input: String,
    ) -> StreamReader<Result<ToolEvent, ToolsError>> {
        let (mut writer, reader) = bindings::wit_stream::new();
        drop(wit_bindgen::spawn_local(async move {
            let result = match context.tool.name.as_str() {
                "spawn_agent" => spawn(&context, &input).await,
                "stop_agent" => stop(&input).await.map(ToolEvent::Output),
                "message_agent" => message(&context, &input).await.map(ToolEvent::Output),
                "oneshot_agent" | "oneshot_agent_async" => {
                    oneshot(&context, &input).await.map(ToolEvent::Output)
                }
                _ => Err(Error::Input("The tool is not available.".into())),
            };
            let event = match result {
                Ok(ToolEvent::Detached(output)) => {
                    drop(writer.write_one(Ok(ToolEvent::Detached(output))).await);
                    Ok(ToolEvent::Suspended(None))
                }
                Ok(event) => Ok(event),
                Err(Error::Input(message)) => Ok(ToolEvent::Output(error_output(message))),
                Err(Error::Interrupted) => Ok(ToolEvent::Output(interrupted())),
                Err(Error::Tools(error)) => Err(error),
            };
            drop(writer.write_one(event).await);
        }));
        reader
    }

    #[expect(clippy::unused_async_trait_impl, reason = "matches the WIT export")]
    async fn interrupt(context: ToolContext, _input: String) -> Result<ToolOutput, ToolsError> {
        match context.tool.name.as_str() {
            "spawn_agent" => Ok(ToolOutput {
                content: Vec::new(),
                structured_content: None,
                is_error: false,
            }),
            "stop_agent" => Ok(error_output("Stopped waiting. An accepted stop continues.")),
            "message_agent" => Ok(error_output(
                "Stopped waiting. Queued messages are not withdrawn.",
            )),
            _ => Ok(interrupted()),
        }
    }
}

async fn spawn(context: &ToolContext, input: &str) -> Result<ToolEvent, Error> {
    let config = Config::load(context).map_err(Error::Tools)?;
    let input: Spawn = serde_json::from_str(input)?;
    if input.task.trim().is_empty() {
        return Err(Error::Input("Choose a nonblank task name.".into()));
    }
    // Leave room for the ID and readiness text in both 128 KiB output limits.
    if serde_json::to_string(&input.task)?.len() > 128 * 1024 - 128 {
        return Err(Error::Input(
            "Choose a shorter task name so the agent ID fits in the result.".into(),
        ));
    }
    let (role, extensions) = child(&config, input.role, input.parameters, input.title).await?;
    let (scope, agent) = agents::spawn(
        "agent".into(),
        input.task.clone(),
        role,
        extensions,
        input.prompt,
    )
    .await
    .map_err(|error| match error.kind {
        AgentsErrorKind::Conflict => Error::Input(format!(
            "The task name {} is in use. Choose a different name.",
            input.task
        )),
        AgentsErrorKind::AccessDenied => Error::Input(error.message),
        AgentsErrorKind::ScopeClosed => Error::Interrupted,
        _ => agents_error("failed to spawn agent", &error),
    })?;
    let id = (u128::from(agent.high) << 64) | u128::from(agent.low);
    let ready = |text: String| ToolOutput {
        content: vec![ContentBlock::Text(format!("{text} ID: {id}"))],
        structured_content: Some(json!({"id": id.to_string(), "task": input.task}).to_string()),
        is_error: false,
    };
    Ok(match scope {
        AgentScope::Task => ToolEvent::Detached(ready(format!("Agent {} is ready.", input.task))),
        AgentScope::Local => ToolEvent::Output(ready(format!(
            "Agent {} is ready for this call.",
            input.task
        ))),
    })
}

async fn stop(input: &str) -> Result<ToolOutput, Error> {
    let Stop { agent } = serde_json::from_str(input)?;
    let id = agent
        .bytes()
        .all(|byte| byte.is_ascii_digit())
        .then(|| agent.parse::<u128>().ok())
        .flatten()
        .ok_or_else(|| {
            Error::Input("Expected the decimal child ID returned by spawn_agent.".into())
        })?;
    agents::stop(AgentId {
        high: u64::try_from(id >> 64).expect("high bits fit in u64"),
        low: u64::try_from(id & u128::from(u64::MAX)).expect("low bits fit in u64"),
    })
    .await
    .map_err(|error| match error.kind {
        AgentsErrorKind::AgentNotFound | AgentsErrorKind::AccessDenied => Error::Input(
            "Only a local child of this call can be stopped. Cancel direct spawns by task name."
                .into(),
        ),
        AgentsErrorKind::ScopeClosed => Error::Interrupted,
        _ => agents_error("failed to stop local agent", &error),
    })?;
    Ok(ToolOutput {
        content: vec![ContentBlock::Text(format!("Stopped agent {id}."))],
        structured_content: None,
        is_error: false,
    })
}

async fn message(context: &ToolContext, input: &str) -> Result<ToolOutput, Error> {
    let config = Config::load(context).map_err(Error::Tools)?;
    let input: Message = serde_json::from_str(input)?;
    let prompt = prompt(input.prompt, &input.attachments).await?;
    let (agent, message) =
        agents::message("message".into(), input.agent.clone(), config.roles, prompt)
            .await
            .map_err(|error| match error.kind {
                AgentsErrorKind::AgentNotFound | AgentsErrorKind::ScopeClosed => {
                    Error::Input(format!("Agent {} is not available.", input.agent))
                }
                AgentsErrorKind::AccessDenied | AgentsErrorKind::Conflict => {
                    Error::Input(error.message)
                }
                _ => agents_error("failed to queue agent message", &error),
            })?;
    response(agent, message).await
}

async fn child(
    config: &Config,
    name: String,
    parameters: Map<String, Value>,
    title: Option<String>,
) -> Result<(Configured, String), Error> {
    let role = roles::get(name.clone())
        .await
        .map_err(|error| service_error("failed to read role", &error.message))?;
    let role = match role {
        Some(stored) if config.allows(&stored.role.name) => stored.role,
        _ => return Err(Error::Input(unknown_role(config, &name).await?)),
    };
    if let Some(name) = parameters.keys().find(|name| {
        !role
            .parameters
            .iter()
            .any(|parameter| parameter.name == **name)
    }) {
        let names: Vec<_> = role
            .parameters
            .iter()
            .map(|parameter| parameter.name.as_str())
            .collect();
        return Err(Error::Input(format!(
            "Role {} has no parameter {name}. Its parameters are: {}.",
            role.name,
            if names.is_empty() {
                "none".into()
            } else {
                names.join(", ")
            }
        )));
    }
    let mut extensions = Map::new();
    if let Some(title) = title {
        extensions.insert("fleet.title".into(), title.into());
    }
    Ok((
        Configured {
            name: role.name,
            config: Value::Object(parameters).to_string(),
        },
        Value::Object(extensions).to_string(),
    ))
}

async fn prompt(text: String, attachments: &[String]) -> Result<Vec<ContentBlock>, Error> {
    if attachments.len() > ATTACHMENT_COUNT_LIMIT {
        return Err(Error::Input(format!(
            "Attach at most {ATTACHMENT_COUNT_LIMIT} attachments."
        )));
    }
    let mut prompt = vec![ContentBlock::Text(text)];
    let mut size = 0_u64;
    for reference in attachments {
        let attachment = match fleet_kit::parse_blob_uri(reference) {
            Some(id) => attachment_metadata(id.into()).await?.map(|info| (id, info)),
            None => None,
        };
        let Some((id, info)) = attachment else {
            return Err(Error::Input(format!(
                "Attachment {reference} is unavailable."
            )));
        };
        size = size.saturating_add(info.size);
        prompt.push(ContentBlock::Attachment(Attachment {
            blob_id: blob_id(id.into()),
            media_type: info.media_type,
            name: None,
        }));
    }
    if size > ATTACHMENT_SIZE_LIMIT {
        return Err(Error::Input("Attach at most 40 MiB of attachments.".into()));
    }
    Ok(prompt)
}

async fn oneshot(context: &ToolContext, input: &str) -> Result<ToolOutput, Error> {
    let config = Config::load(context).map_err(Error::Tools)?;
    let input: Map<String, Value> = serde_json::from_str(input)?;
    let is_async = context.tool.name == "oneshot_agent_async";
    if !is_async && input.contains_key("task") {
        return Err(Error::Input("unknown field `task`".into()));
    }
    let input: Input = serde_json::from_value(Value::Object(input))?;
    if let Some(task) = &input.task {
        bind_task(task).await?;
    }
    let (role, extensions) = child(&config, input.role, input.parameters, input.title).await?;
    let prompt = prompt(input.prompt, &input.attachments).await?;
    let agent = agents::create("agent".into(), role, extensions)
        .await
        .map_err(|error| agents_error("failed to create agent", &error))?;
    let message = agents::send("message".into(), agent, prompt)
        .await
        .map_err(|error| agents_error("failed to queue agent message", &error))?;
    response(agent, message).await
}

async fn bind_task(task: &str) -> Result<(), Error> {
    tool_calls::bind(task.into())
        .await
        .map_err(|error| match error.kind {
            ToolCallsErrorKind::ScopeClosed => Error::Interrupted,
            ToolCallsErrorKind::HandleInUse => Error::Input(format!(
                "Another running call already uses the task name {task}. Choose a different name."
            )),
            ToolCallsErrorKind::Conflict | ToolCallsErrorKind::Other => {
                service_error("failed to bind task", &error.message)
            }
        })
}

async fn response(agent: AgentId, message: agents::MessageId) -> Result<ToolOutput, Error> {
    let end = agents::wait_for_turn_end(agent, message)
        .await
        .map_err(|error| match error.kind {
            AgentsErrorKind::MessageNotFound => {
                Error::Input("The agent stopped before taking the message.".into())
            }
            AgentsErrorKind::AgentNotFound => {
                Error::Input("The agent is no longer available.".into())
            }
            _ => agents_error("failed to wait for agent", &error),
        })?;
    let text = match end.payload {
        TurnEnd::Completed | TurnEnd::ToolRequested => {
            let events = agents::events(
                agent,
                EventQuery {
                    from: Some(end.cursor),
                    until: None,
                    direction: EventDirection::Backward,
                    limit: 1,
                },
            )
            .await
            .map_err(|error| agents_error("failed to read agent response", &error))?;
            let text = events.into_iter().find_map(|event| match event.payload {
                EventPayload::ModelResponse(response) => Some(
                    response
                        .output
                        .into_iter()
                        .filter_map(|output| match output {
                            ModelOutput::Text(text) => Some(text),
                            _ => None,
                        })
                        .collect::<String>(),
                ),
                _ => None,
            });
            text.filter(|text| !text.is_empty())
                .unwrap_or_else(|| "The agent finished without a text response.".into())
        }
        TurnEnd::Interrupted => {
            return Ok(error_output("The agent was interrupted before finishing."));
        }
        TurnEnd::Refused(refusal) => return Ok(error_output(refusal.message)),
    };
    Ok(ToolOutput {
        content: vec![ContentBlock::Text(text)],
        structured_content: None,
        is_error: false,
    })
}

async fn attachment_metadata(id: u128) -> Result<Option<blobs::BlobMetadata>, Error> {
    match blobs::get(blob_id(id)).await {
        Ok(metadata) => Ok(metadata.filter(|metadata| {
            metadata.image.is_some() || fleet_kit::is_audio_video(&metadata.media_type)
        })),
        Err(error)
            if matches!(
                error.kind,
                BlobsErrorKind::NotFound | BlobsErrorKind::Denied
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(service_error("failed to read attachment", &error.message)),
    }
}

fn blob_id(id: u128) -> BlobId {
    BlobId {
        high: u64::try_from(id >> 64).expect("high bits fit in u64"),
        low: u64::try_from(id & u128::from(u64::MAX)).expect("low bits fit in u64"),
    }
}

async fn unknown_role(config: &Config, name: &str) -> Result<String, Error> {
    let roles = roles::list()
        .await
        .map_err(|error| service_error("failed to list roles", &error.message))?;
    let roles: Vec<_> = roles
        .into_iter()
        .filter(|stored| config.allows(&stored.role.name))
        .map(|stored| {
            let extensions: Map<String, Value> =
                serde_json::from_str(&stored.role.extensions).unwrap_or_default();
            let parameters: Vec<_> = stored
                .role
                .parameters
                .into_iter()
                .map(|parameter| parameter.name)
                .collect();
            json!({
                "name": stored.role.name,
                "description": extensions.get("fleet.description"),
                "parameters": parameters,
            })
        })
        .collect();
    Ok(format!(
        "Role {name} is not available. Available roles:\n{}",
        serde_json::to_string_pretty(&roles).expect("roles are JSON"),
    ))
}

impl From<serde_json::Error> for Error {
    fn from(error: serde_json::Error) -> Self {
        Self::Input(error.to_string())
    }
}

fn agents_error(context: &str, error: &AgentsError) -> Error {
    service_error(context, &error.message)
}

fn service_error(context: &str, error: &impl core::fmt::Display) -> Error {
    Error::Tools(ToolsError {
        recovery: Recovery::Unknown,
        message: format!("{context}: {error}"),
    })
}

fn interrupted() -> ToolOutput {
    error_output("The tool call was interrupted. Its remaining agent work is being stopped.")
}

fn error_output(text: impl Into<String>) -> ToolOutput {
    ToolOutput {
        content: vec![ContentBlock::Text(text.into())],
        structured_content: None,
        is_error: true,
    }
}

fn metadata(name: &str, title: &str, description: &str, is_async: bool) -> Tool {
    let mut properties = json!({
        "role": {
            "type": "string",
            "description": "The role of the new agent.",
        },
        "parameters": {
            "type": "object",
            "description": "Values for the role's parameters.",
        },
        "prompt": {
            "type": "string",
            "description": "The complete task. The agent cannot see this conversation.",
        },
        "attachments": {
            "type": "array",
            "items": {
                "type": "string",
            },
            "maxItems": ATTACHMENT_COUNT_LIMIT,
            "description": "Attachment URIs (fleet://blob/<decimal>) to attach after the prompt.",
        },
        "title": {
            "type": "string",
            "description": "A short title for the agent.",
        },
    });
    let mut required = vec!["role", "prompt"];
    let mut extensions = Map::from_iter([("fleet.title".into(), title.into())]);
    let properties = properties
        .as_object_mut()
        .expect("properties are an object");
    if name == "spawn_agent" {
        properties.remove("attachments");
        required = vec!["role"];
    } else if name == "stop_agent" {
        properties.clear();
        properties.insert(
            "agent".into(),
            json!({
                "type": "string",
                "description": "The local child ID returned by spawn_agent.",
            }),
        );
        required = vec!["agent"];
    } else if name == "message_agent" {
        properties.remove("role");
        properties.remove("parameters");
        properties.remove("title");
        properties.insert(
            "agent".into(),
            json!({"type": "string", "description": "The task name given to spawn_agent."}),
        );
        required = vec!["agent", "prompt"];
    }
    if is_async || name == "spawn_agent" {
        properties.insert(
            "task".into(),
            json!({
                "type": "string",
                "description": "A name for the task, unique among running tasks.",
            }),
        );
        required.push("task");
        extensions.insert("fleet.task_handle".into(), "task".into());
    }
    Tool {
        name: name.into(),
        description: Some(description.into()),
        is_async,
        input_schema: json!({
            "type": "object",
            "properties": properties,
            "required": required,
            "additionalProperties": false,
        })
        .to_string(),
        output_schema: None,
        extensions: Value::Object(extensions).to_string(),
    }
}

/// Returns a toolkit of tools, each aliased by its own name.
fn toolkit<'a>(name: &str, tools: impl IntoIterator<Item = &'a Tool>) -> Toolkit {
    Toolkit {
        name: name.into(),
        tools: tools
            .into_iter()
            .map(|tool| (tool.name.clone(), tool.name.clone()))
            .collect(),
    }
}

#[cfg(target_arch = "wasm32")]
bindings::export!(Agents with_types_in bindings);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn async_delegation_declares_its_task_as_a_task_handle() {
        let extensions = |is_async| {
            let tool = metadata("delegate", "Delegate", "Delegates.", is_async);
            serde_json::from_str::<Map<String, Value>>(&tool.extensions).unwrap()
        };

        assert_eq!(extensions(true)["fleet.task_handle"], "task");
        assert_eq!(extensions(false).get("fleet.task_handle"), None);
    }
}
