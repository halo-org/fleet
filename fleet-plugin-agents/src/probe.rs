//! Text-only scratch tools. Not in the default toolkit.

use crate::{
    AgentId, Config, Configured, ContentBlock, Error, Tool, ToolContext, ToolEvent, ToolOutput,
    ToolsError,
    agents::{self, AgentsErrorKind},
    bindings, roles,
};
use serde::Deserialize;
use serde_json::{Value, json};
use wit_bindgen::StreamReader;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Spawn {
    role: String,
    task: Option<String>,
    #[serde(default)]
    publish: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Message {
    child: String,
    text: String,
}

pub fn tools() -> [Tool; 3] {
    let schema = |properties: Value, required: &[&str]| {
        json!({
            "type": "object",
            "properties": properties,
            "required": required,
            "additionalProperties": false,
        })
        .to_string()
    };
    let string = json!({ "type": "string" });
    [
        Tool {
            name: "spawn".into(),
            description: Some("Direct call only. Announces the child ID as queued input and lives until cancelled.".into()),
            is_async: true,
            input_schema: schema(json!({ "role": string, "task": string }), &["role", "task"]),
            output_schema: None,
            extensions: json!({"fleet.task_handle": "task"}).to_string(),
        },
        Tool {
            name: "scoped_spawn".into(),
            description: Some("Inside execute only. Returns a child ID valid until execute ends. Publish to allow other calls to message it.".into()),
            is_async: false,
            input_schema: schema(json!({ "role": string, "publish": { "type": "boolean" } }), &["role"]),
            output_schema: None,
            extensions: "{}".into(),
        },
        Tool {
            name: "message".into(),
            description: Some("Queues text to a child and waits for its turn's final text.".into()),
            is_async: false,
            input_schema: schema(json!({ "child": string, "text": string }), &["child", "text"]),
            output_schema: None,
            extensions: "{}".into(),
        },
    ]
}

pub fn execute(context: ToolContext, input: String) -> StreamReader<Result<ToolEvent, ToolsError>> {
    let (mut writer, reader) = bindings::wit_stream::new();
    drop(wit_bindgen::spawn_local(async move {
        let event = match run(&context, &input).await {
            Ok(event) => Ok(event),
            Err(Error::Input(message)) => Ok(ToolEvent::Output(crate::error_output(message))),
            Err(Error::Interrupted) => Ok(ToolEvent::Output(crate::interrupted())),
            Err(Error::Tools(error)) => Err(error),
        };
        drop(writer.write_one(event).await);
    }));
    reader
}

async fn run(context: &ToolContext, input: &str) -> Result<ToolEvent, Error> {
    if context.tool.name == "message" {
        return message(context, serde_json::from_str(input)?)
            .await
            .map(ToolEvent::Output);
    }
    let Spawn {
        role,
        task,
        publish,
    } = serde_json::from_str(input)?;
    match (context.tool.name.as_str(), &task) {
        ("spawn", Some(name)) if !name.trim().is_empty() && !publish => {
            crate::bind_task(name).await?;
        }
        ("scoped_spawn", None) => (),
        ("spawn", _) => {
            return Err(Error::Input(
                "Supply a nonblank task and omit publish.".into(),
            ));
        }
        _ => return Err(Error::Input("Omit task for scoped_spawn.".into())),
    }
    let config = Config::load(context).map_err(Error::Tools)?;
    if !config.allows(&role)
        || roles::get(role.clone())
            .await
            .map_err(|error| crate::service_error("read role", &error.message))?
            .is_none()
    {
        return Err(Error::Input(crate::unknown_role(&config, &role).await?));
    }
    let extensions = if publish || task.is_some() {
        json!({ "scratch.parent_text": true }).to_string()
    } else {
        "{}".into()
    };
    let child = agents::create(
        "child".into(),
        Configured {
            name: role,
            config: "{}".into(),
        },
        extensions,
    )
    .await
    .map_err(|error| crate::agents_error("create child", &error))?;
    let id = ((u128::from(child.high) << 64) | u128::from(child.low)).to_string();
    if let Some(task) = task {
        let ready = json!({ "task": task, "child": id });
        agents::send(
            "ready".into(),
            context.agent_id,
            vec![ContentBlock::Text(ready.to_string())],
        )
        .await
        .map_err(|error| crate::agents_error("announce child", &error))?;
        return Ok(ToolEvent::Suspended(u64::MAX));
    }
    Ok(ToolEvent::Output(ToolOutput {
        content: vec![ContentBlock::Text(id)],
        structured_content: None,
        is_error: false,
    }))
}

async fn message(context: &ToolContext, input: Message) -> Result<ToolOutput, Error> {
    let id = input
        .child
        .parse::<u128>()
        .map_err(|_| Error::Input("Invalid child ID.".into()))?;
    let child = AgentId {
        high: u64::try_from(id >> 64).expect("high bits fit"),
        low: u64::try_from(id & u128::from(u64::MAX)).expect("low bits fit"),
    };
    if child.high == context.agent_id.high && child.low == context.agent_id.low {
        return Err(Error::Input("Cannot message yourself.".into()));
    }
    let queued = agents::send(
        "message".into(),
        child,
        vec![ContentBlock::Text(input.text)],
    )
    .await
    .map_err(|error| match error.kind {
        AgentsErrorKind::AccessDenied
        | AgentsErrorKind::AgentNotFound
        | AgentsErrorKind::ScopeClosed => Error::Input("Child unavailable.".into()),
        _ => crate::agents_error("queue message", &error),
    })?;
    let end = agents::wait_for_turn_end(child, queued)
        .await
        .map_err(|error| match error.kind {
            AgentsErrorKind::MessageNotFound => Error::Input("Child input withdrawn.".into()),
            _ => crate::agents_error("wait for child", &error),
        })?;
    crate::turn_output(child, end).await
}
