use crate::{
    bindings::{
        self,
        exports::fleet::providers::{
            setup::{self, ProcessAccess, RegistryAccess, RequiredAccess, RoleAccess, SkillAccess},
            tools::{self, MaxAge, ToolEvent, ToolList, ToolsError},
        },
        fleet::providers::{
            tool_calls::{self, ToolCallsErrorKind},
            types::{AgentId, ContentBlock, Recovery, Tool, ToolContext, ToolOutput},
        },
    },
    replay::{self, Replay},
};
use core::pin::pin;
use futures_util::future::{self, Either};
use serde::Deserialize;
use serde_json::json;
use wit_bindgen::StreamReader;

const DESCRIPTION: &str = "\
Runs JavaScript that calls tools and processes their results. The code is the body of an async \
function, so it can use `await` and `return`. It is plain JavaScript, not TypeScript, with no \
imports, network or filesystem.

`search(query, limit)` finds tools by keywords and returns up to `limit` (default 10) matches as \
`{ path, description, input_schema, output_schema }`. An empty query matches every tool. Call a \
tool through its `path` with one object and await it, as in \
`const issue = await tools.linear.create_issue({ title: \"Crash\" })`. A call returns the tool's \
structured content if it has any, otherwise its text, or null. A failed call throws an `Error` \
with the tool's message. Start independent calls together and await them with `Promise.all`.

`await sleep(ms)` waits for a nonnegative integer number of milliseconds. With agents access, \
`const id = await agent.send(text)` queues text for your own agent and returns a string ID. \
`await agent.edit(id, text)` and `await agent.withdraw(id)` change your pending message and \
return false if it is no longer pending, true on success. `await agent.consumed(id)` waits for \
your message to enter the conversation as input (true) or be withdrawn (false), not for a \
response or turn end. Use IDs from this call's own sends. Invalid or unauthorized IDs reject. \
Only wait in a background task that leaves the agent free to take queued input. In the \
foreground, `consumed` rejects if the message is still pending when the wait starts. Task \
waits that would block consumption also reject. Concurrent results are delivered in call \
order, so racing a wait against `sleep` is not a timeout.

The value the code returns comes back after the lines logged with `console.log`, as JSON \
unless it is a string. Return only the data the answer needs. The current time and random \
numbers are not available.";

struct CodeMode;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    code: String,
    task: Option<String>,
    background_after_ms: Option<u32>,
    #[serde(default)]
    park: bool,
}

impl tools::Guest for CodeMode {
    #[expect(clippy::unused_async_trait_impl, reason = "matches the WIT export")]
    async fn list_tools() -> Result<ToolList, ToolsError> {
        let tool = Tool {
            name: "execute".into(),
            description: Some(DESCRIPTION.into()),
            is_async: false,
            input_schema: json!({
                "type": "object",
                "properties": {
                    "code": {
                        "type": "string",
                        "description": "JavaScript statements to run as the body of an async \
                                        function.",
                    },
                    "task": {
                        "type": "string",
                        "minLength": 1,
                        "description": "A name for waiting on or cancelling this task, unique among \
                                        running tasks. Supply with background_after_ms or park.",
                    },
                    "park": {
                        "type": "boolean",
                        "description": "Direct calls only. Detach with the script result on success and hold the scope until cancelled. Requires task instead of a background timer.",
                    },
                    "background_after_ms": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": u32::MAX,
                        "description": "How long to wait in milliseconds before continuing in the \
                                        background. Set to 0 to background immediately. Requires task. \
                                        You'll receive the result when it finishes. By default, wait \
                                        for completion.",
                    },
                },
                "required": ["code"],
                "additionalProperties": false,
            })
            .to_string(),
            output_schema: None,
            extensions: json!({
                "fleet.title": "Run JavaScript",
                "fleet.task_handle": "task",
            })
            .to_string(),
        };
        Ok(ToolList {
            tools: vec![tool],
            toolkits: Vec::new(),
            max_age: MaxAge::UntilReplaced,
        })
    }

    #[expect(clippy::unused_async_trait_impl, reason = "matches the WIT export")]
    async fn execute(
        context: ToolContext,
        is_retry: bool,
        input: String,
    ) -> StreamReader<Result<ToolEvent, ToolsError>> {
        let (mut writer, reader) = bindings::wit_stream::new();
        drop(wit_bindgen::spawn_local(async move {
            let event = match serde_json::from_str::<Input>(&input) {
                Ok(input) => {
                    let park = input.park;
                    match execute(context.agent_id, is_retry, input, &mut writer).await {
                        Ok(output) if park && !output.is_error => {
                            drop(writer.write_one(Ok(ToolEvent::Detached(output))).await);
                            Ok(ToolEvent::Suspended(u64::MAX))
                        }
                        result => result.map(ToolEvent::Output),
                    }
                }
                Err(error) => Ok(ToolEvent::Output(error_output(error.to_string()))),
            };
            drop(writer.write_one(event).await);
        }));
        reader
    }

    #[expect(clippy::unused_async_trait_impl, reason = "matches the WIT export")]
    async fn interrupt(_context: ToolContext, _input: String) -> Result<ToolOutput, ToolsError> {
        Ok(error_output("The script was interrupted.".into()))
    }
}

#[expect(
    clippy::future_not_send,
    reason = "QuickJS values are not Send and the export does not need it"
)]
async fn execute(
    agent: AgentId,
    is_retry: bool,
    input: Input,
    writer: &mut wit_bindgen::StreamWriter<Result<ToolEvent, ToolsError>>,
) -> Result<ToolOutput, ToolsError> {
    let mut replay = if is_retry {
        Replay::load().await?
    } else {
        Replay::default()
    };
    let task = match (input.task, input.background_after_ms, input.park) {
        (None, None, false) => return crate::script::run(&input.code, agent, replay).await,
        (Some(task), Some(_), false) | (Some(task), None, true) if !task.trim().is_empty() => task,
        (_, _, true) => return Ok(error_output("Park requires a task and no timer.".into())),
        _ => {
            return Ok(error_output(
                "Supply a nonblank task and background_after_ms together, or omit both.".into(),
            ));
        }
    };
    if let Err(error) = tool_calls::bind(task.clone()).await {
        return match error.kind {
            ToolCallsErrorKind::HandleInUse => Ok(error_output(format!(
                "Another running call already uses the task name {task}. Choose a different name."
            ))),
            ToolCallsErrorKind::ScopeClosed => {
                Ok(error_output("The script was interrupted.".into()))
            }
            ToolCallsErrorKind::Conflict | ToolCallsErrorKind::Other => Err(ToolsError {
                recovery: Recovery::Unknown,
                message: format!("failed to bind task {task}: {}", error.message),
            }),
        };
    }
    let Some(delay) = input.background_after_ms else {
        return crate::script::run(&input.code, agent, replay).await;
    };
    let deadline = match replay.detach_at(delay).await {
        Ok(deadline) => deadline,
        Err(error) => return Ok(error_output(error.stopped()?.into())),
    };
    tool_calls::detaching().await.map_err(|error| ToolsError {
        recovery: Recovery::Unknown,
        message: format!("failed to signal detach timer: {}", error.message),
    })?;
    let run = pin!(crate::script::run(&input.code, agent, replay));
    match future::select(pin!(replay::wait(deadline)), run).await {
        Either::Right((result, _)) => result,
        Either::Left(((), run)) => {
            let output = ToolOutput {
                content: vec![ContentBlock::Text(format!(
                    "Running in the background as task {task}."
                ))],
                structured_content: None,
                is_error: false,
            };
            drop(writer.write_one(Ok(ToolEvent::Detached(output))).await);
            run.await
        }
    }
}

fn error_output(text: String) -> ToolOutput {
    ToolOutput {
        content: vec![ContentBlock::Text(text)],
        structured_content: None,
        is_error: true,
    }
}

impl setup::Guest for CodeMode {
    #[expect(clippy::unused_async_trait_impl, reason = "matches the WIT export")]
    async fn schema() -> String {
        json!({ "type": "object", "properties": {} }).to_string()
    }

    #[expect(clippy::unused_async_trait_impl, reason = "matches the WIT export")]
    async fn requirements() -> Result<RequiredAccess, String> {
        Ok(RequiredAccess {
            blobs: true,
            http: Vec::new(),
            filesystem: Vec::new(),
            process: ProcessAccess::None,
            workers: false,
            credentials: false,
            workspaces: false,
            roles: RoleAccess::None,
            skills: SkillAccess::None,
            agents: false,
            tool_calls: false,
            tool_access: true,
            registry: RegistryAccess::None,
        })
    }
}

/// The clock `QuickJS` reads, which is fixed so that runs are reproducible.
///
/// Scripts cannot read it. `QuickJS` also seeds its hashing from it. Defining it here keeps the
/// engine's clock independent of the host clocks used for timers.
#[unsafe(no_mangle)]
pub const extern "C" fn __rquickjs_host_now_us() -> f64 {
    0.0
}

bindings::export!(CodeMode with_types_in bindings);
