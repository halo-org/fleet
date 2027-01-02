//! WebAssembly tools that wait for and cancel an agent's tasks.

mod bindings;

pub(crate) use self::bindings::{
    exports::fleet::providers::{
        setup::{self, ProcessAccess, RegistryAccess, RequiredAccess, RoleAccess, SkillAccess},
        tools::{Guest, MaxAge, Recovery, ToolEvent, ToolList, Toolkit, ToolsError},
    },
    fleet::providers::{
        tool_calls::{
            self, TaskStatus, TaskWait, ToolCallsError, ToolCallsErrorKind, ToolCallsState,
        },
        types::{ContentBlock, Tool, ToolContext, ToolOutput},
    },
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use wit_bindgen::StreamReader;

struct Tasks;

enum Error {
    Input(String),
    Interrupted,
    Tools(ToolsError),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WaitInput {
    #[serde(default)]
    tasks: BTreeSet<String>,
    #[serde(default)]
    messages: bool,
    #[serde(default)]
    until: Until,
}

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Until {
    #[default]
    All,
    Any,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CancelInput {
    tasks: BTreeSet<String>,
}

impl Guest for Tasks {
    #[expect(clippy::unused_async_trait_impl, reason = "matches the WIT export")]
    async fn list_tools() -> Result<ToolList, ToolsError> {
        let tools = vec![
            metadata(
                "wait",
                "Wait for tasks or a message",
                "Name tasks to wait for, set messages to true, or both. Steering always wakes \
                 the wait. Queued client input never does. Task results arrive separately. \
                 Dependency cycles return an error.",
                &[],
                &json!({
                    "tasks": tasks_schema(0),
                    "messages": {
                        "type": "boolean",
                        "description": "Also wake on one queued message from this agent's tools. \
                                        Foreground only. The message goes to the model as input, \
                                        not to the script. Waits in one outer call share this wake.",
                    },
                    "until": {
                        "type": "string",
                        "enum": ["all", "any"],
                        "description": "Whether to wait for all tasks or any task to finish. \
                                        Defaults to all.",
                    },
                }),
            ),
            metadata(
                "cancel",
                "Cancel tasks",
                "Interrupts the named tasks and waits until they stop.",
                &["tasks"],
                &json!({
                    "tasks": tasks_schema(1),
                }),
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
        output_stream(async move {
            let result = match context.tool.name.as_str() {
                "wait" => wait(&input).await,
                "cancel" => cancel(&input).await,
                _ => return Ok(error_output("The tool is not available.")),
            };
            match result {
                Ok(text) => Ok(ToolOutput {
                    content: vec![ContentBlock::Text(text)],
                    structured_content: None,
                    is_error: false,
                }),
                Err(Error::Input(message)) => Ok(error_output(message)),
                Err(Error::Interrupted) => Ok(interrupted(&context)),
                Err(Error::Tools(error)) => Err(error),
            }
        })
    }

    #[expect(clippy::unused_async_trait_impl, reason = "matches the WIT export")]
    async fn interrupt(context: ToolContext, _input: String) -> Result<ToolOutput, ToolsError> {
        Ok(interrupted(&context))
    }
}

/// Streams the output of an execution that does not detach.
fn output_stream(
    output: impl Future<Output = Result<ToolOutput, ToolsError>> + 'static,
) -> StreamReader<Result<ToolEvent, ToolsError>> {
    let (mut writer, reader) = bindings::wit_stream::new();
    drop(wit_bindgen::spawn_local(async move {
        drop(writer.write_one(output.await.map(ToolEvent::Output)).await);
    }));
    reader
}

async fn wait(input: &str) -> Result<String, Error> {
    let input: WaitInput = parse(input)?;
    let tasks = if input.messages {
        Vec::from_iter(input.tasks)
    } else {
        names(input.tasks)?
    };
    let mut state = read_state(None, &tasks).await?;
    loop {
        if ready(&state, &tasks, input.until)? {
            return Ok(wait_output(&state, &tasks, state.messages.steering));
        }
        if input.messages && accept_message(state.revision).await? {
            return Ok(wait_output(&state, &tasks, 1));
        }
        state = if let Some(wait) = dependencies(&state, &tasks, input.until) {
            tool_calls::wait(state.revision, wait)
                .await
                .map_err(|error| match error.kind {
                    ToolCallsErrorKind::Conflict => Error::Input(
                        "Waiting for these tasks would create a dependency cycle. \
                         Let the agent finish its turn instead."
                            .into(),
                    ),
                    _ => tool_calls_error("failed to wait for tasks", &error),
                })?;
            read_state(None, &tasks).await?
        } else {
            read_state(Some(state.revision), &tasks).await?
        };
    }
}

async fn accept_message(revision: tool_calls::Revision) -> Result<bool, Error> {
    tool_calls::accept_message(revision)
        .await
        .map_err(|error| match error.kind {
            ToolCallsErrorKind::Conflict => Error::Input(
                "Only foreground calls can wait for messages. Omit background_after_ms.".into(),
            ),
            _ => tool_calls_error("failed to accept a message", &error),
        })
}

/// An unbound declaration can still satisfy an `any` wait. Binding changes the revision.
fn dependencies(state: &ToolCallsState, tasks: &[String], until: Until) -> Option<TaskWait> {
    let calls = state
        .task_handles
        .iter()
        .filter_map(|(_, status)| match status {
            TaskStatus::Pending(id) => Some(id.clone()),
            TaskStatus::Completed(_) | TaskStatus::Unknown => None,
        })
        .collect::<Vec<_>>();
    match until {
        Until::All if !calls.is_empty() => Some(TaskWait::All(calls)),
        Until::Any if !calls.is_empty() && state.task_handles.len() == tasks.len() => {
            Some(TaskWait::Any(calls))
        }
        _ => None,
    }
}

/// Checks tasks and steering before accepting queued input.
fn ready(state: &ToolCallsState, tasks: &[String], until: Until) -> Result<bool, Error> {
    check_tasks(state)?;
    let finished = state
        .task_handles
        .iter()
        .filter(|(_, status)| matches!(status, TaskStatus::Completed(_)))
        .count();
    Ok(state.messages.steering != 0
        || match until {
            Until::All => !tasks.is_empty() && finished == tasks.len(),
            Until::Any => finished != 0,
        })
}

fn wait_output(state: &ToolCallsState, tasks: &[String], messages: u64) -> String {
    let finished = tasks_with(state, |status| matches!(status, TaskStatus::Completed(_)));
    let running = tasks_with(state, |status| matches!(status, TaskStatus::Pending(_)));
    let unresolved = unresolved(state, tasks);

    let mut lines = Vec::new();
    if !finished.is_empty() {
        lines.push(format!("Finished: {}.", finished.join(", ")));
    }
    if !running.is_empty() {
        lines.push(format!("Still running: {}.", running.join(", ")));
    }
    if !unresolved.is_empty() {
        lines.push(format!("Not found yet: {}.", unresolved.join(", ")));
    }
    match messages {
        0 => {}
        1 => lines.push("A new message arrived.".into()),
        count => lines.push(format!("{count} new messages arrived.")),
    }
    lines.join("\n")
}

async fn cancel(input: &str) -> Result<String, Error> {
    let input: CancelInput = parse(input)?;
    let tasks = names(input.tasks)?;
    let mut state = read_state(None, &tasks).await?;
    while !found(&state, &tasks)? {
        state = read_state(Some(state.revision), &tasks).await?;
    }
    for (_, status) in &state.task_handles {
        if let TaskStatus::Pending(id) = status
            && !state.pending_tool_calls.iter().any(|call| call.id == *id)
        {
            return Err(Error::Input("A call cannot cancel itself.".into()));
        }
    }
    let mut lines = Vec::new();
    let running = tasks_with(&state, |status| matches!(status, TaskStatus::Pending(_)));
    if !running.is_empty() {
        lines.push(format!("Stopped: {}.", running.join(", ")));
    }
    let finished = tasks_with(&state, |status| matches!(status, TaskStatus::Completed(_)));
    if !finished.is_empty() {
        lines.push(format!("Already finished: {}.", finished.join(", ")));
    }
    let calls = state
        .task_handles
        .iter()
        .filter_map(|(_, status)| match status {
            TaskStatus::Pending(id) | TaskStatus::Completed(id) => Some(id.clone()),
            TaskStatus::Unknown => None,
        })
        .collect::<Vec<_>>();

    let key = serde_json::to_string(&calls).expect("call IDs are JSON");
    tool_calls::interrupt(key, calls.clone())
        .await
        .map_err(|error| tool_calls_error("failed to cancel tasks", &error))?;
    while state
        .pending_tool_calls
        .iter()
        .any(|call| calls.contains(&call.id))
    {
        state = read_state(Some(state.revision), &[]).await?;
    }
    Ok(lines.join("\n"))
}

/// Returns the tasks whose status matches `filter`, in order.
fn tasks_with(state: &ToolCallsState, filter: impl Fn(&TaskStatus) -> bool) -> Vec<&str> {
    state
        .task_handles
        .iter()
        .filter(|(_, status)| filter(status))
        .map(|(task, _)| task.as_str())
        .collect()
}

/// Returns the tasks the state leaves out until the calls that declare them take them or finish.
fn unresolved<'a>(state: &ToolCallsState, tasks: &'a [String]) -> Vec<&'a str> {
    tasks
        .iter()
        .filter(|task| !state.task_handles.iter().any(|(handle, _)| handle == *task))
        .map(String::as_str)
        .collect()
}

/// Returns whether the state reports every task, or an error naming any unknown tasks.
fn found(state: &ToolCallsState, tasks: &[String]) -> Result<bool, Error> {
    check_tasks(state)?;
    Ok(unresolved(state, tasks).is_empty())
}

/// Returns an error naming any unknown tasks.
fn check_tasks(state: &ToolCallsState) -> Result<(), Error> {
    let unknown = tasks_with(state, |status| matches!(status, TaskStatus::Unknown));
    if unknown.is_empty() {
        Ok(())
    } else {
        Err(Error::Input(format!(
            "No call in this conversation uses these task names: {}.",
            unknown.join(", ")
        )))
    }
}

fn names(tasks: BTreeSet<String>) -> Result<Vec<String>, Error> {
    if tasks.is_empty() {
        return Err(Error::Input("Name at least one task.".into()));
    }
    Ok(Vec::from_iter(tasks))
}

async fn read_state(
    after: Option<tool_calls::Revision>,
    tasks: &[String],
) -> Result<ToolCallsState, Error> {
    tool_calls::state(after, tasks.to_vec())
        .await
        .map_err(|error| tool_calls_error("failed to read tasks", &error))
}

fn parse<T: for<'de> Deserialize<'de>>(input: &str) -> Result<T, Error> {
    serde_json::from_str(input).map_err(|error| Error::Input(error.to_string()))
}

fn tool_calls_error(context: &str, error: &ToolCallsError) -> Error {
    match error.kind {
        ToolCallsErrorKind::ScopeClosed => Error::Interrupted,
        ToolCallsErrorKind::Conflict
        | ToolCallsErrorKind::HandleInUse
        | ToolCallsErrorKind::Other => Error::Tools(ToolsError {
            recovery: Recovery::Unknown,
            message: format!("{context}: {}", error.message),
        }),
    }
}

fn interrupted(context: &ToolContext) -> ToolOutput {
    error_output(match context.tool.name.as_str() {
        "cancel" => "The cancellation was interrupted. Some tasks may already be stopping.",
        _ => "The wait was interrupted.",
    })
}

fn error_output(text: impl Into<String>) -> ToolOutput {
    ToolOutput {
        content: vec![ContentBlock::Text(text.into())],
        structured_content: None,
        is_error: true,
    }
}

fn tasks_schema(minimum: usize) -> Value {
    json!({
        "type": "array",
        "items": {
            "type": "string",
        },
        "minItems": minimum,
        "description": "The names of the tasks.",
    })
}

fn metadata(
    name: &str,
    title: &str,
    description: &str,
    required: &[&str],
    properties: &Value,
) -> Tool {
    Tool {
        name: name.into(),
        description: Some(description.into()),
        is_async: false,
        input_schema: json!({
            "type": "object",
            "properties": properties,
            "required": required,
            "additionalProperties": false,
        })
        .to_string(),
        output_schema: None,
        extensions: json!({
            "fleet.title": title,
        })
        .to_string(),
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

impl setup::Guest for Tasks {
    #[expect(clippy::unused_async_trait_impl, reason = "matches the WIT export")]
    async fn schema() -> String {
        schema().to_string()
    }

    #[expect(clippy::unused_async_trait_impl, reason = "matches the WIT export")]
    async fn requirements() -> Result<RequiredAccess, String> {
        Ok(requirements())
    }
}

fn schema() -> Value {
    json!({ "type": "object", "properties": {} })
}

const fn requirements() -> RequiredAccess {
    RequiredAccess {
        blobs: false,
        databases: false,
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
        inspection: false,
        tool_calls: true,
        tool_access: false,
        registry: RegistryAccess::None,
    }
}

#[cfg(target_arch = "wasm32")]
bindings::export!(Tasks with_types_in bindings);

#[cfg(test)]
mod tests {
    use super::*;

    use crate::bindings::fleet::providers::tool_calls::MessageCounts;

    fn state(statuses: &[(&str, TaskStatus)], messages: MessageCounts) -> ToolCallsState {
        ToolCallsState {
            revision: tool_calls::Revision { high: 0, low: 1 },
            pending_tool_calls: vec![],
            task_handles: statuses
                .iter()
                .map(|(task, status)| ((*task).into(), status.clone()))
                .collect(),
            messages,
        }
    }

    /// Returns the output of a wait for the tasks in the state and `unresolved`.
    fn output(state: &ToolCallsState, unresolved: &[&str], until: Until) -> Option<String> {
        let tasks = state
            .task_handles
            .iter()
            .map(|(task, _)| task.as_str())
            .chain(unresolved.iter().copied())
            .map(String::from)
            .collect::<Vec<_>>();
        match ready(state, &tasks, until) {
            Ok(done) => done.then(|| wait_output(state, &tasks, state.messages.steering)),
            Err(Error::Input(message)) => Some(format!("Error: {message}")),
            Err(Error::Interrupted) => panic!("interrupted"),
            Err(Error::Tools(error)) => panic!("{}", error.message),
        }
    }

    #[test]
    fn without_tasks_only_steering_is_ready_before_acceptance() {
        let mut state = state(
            &[],
            MessageCounts {
                steering: 0,
                queued: 2,
            },
        );
        for until in [Until::All, Until::Any] {
            assert_eq!(output(&state, &[], until), None);
            assert!(dependencies(&state, &[], until).is_none());
        }
        state.messages.steering = 1;
        assert_eq!(
            output(&state, &[], Until::All).unwrap(),
            "A new message arrived."
        );
    }

    #[test]
    fn waits_end_when_tasks_finish_or_steering_arrives() {
        let partial = state(
            &[
                ("build", TaskStatus::Completed("1".into())),
                ("tests", TaskStatus::Pending("2".into())),
            ],
            MessageCounts {
                steering: 0,
                queued: 1,
            },
        );
        assert_eq!(output(&partial, &[], Until::All), None);
        assert_eq!(
            output(&partial, &[], Until::Any).unwrap(),
            "Finished: build.\nStill running: tests."
        );

        let interrupted = state(
            &[("tests", TaskStatus::Pending("2".into()))],
            MessageCounts {
                steering: 2,
                queued: 0,
            },
        );
        assert_eq!(
            output(&interrupted, &[], Until::All).unwrap(),
            "Still running: tests.\n2 new messages arrived."
        );
    }

    #[test]
    fn waits_for_tasks_that_are_not_found_yet() {
        let finished = [("build", TaskStatus::Completed("1".into()))];
        let quiet = state(
            &finished,
            MessageCounts {
                steering: 0,
                queued: 0,
            },
        );
        let steered = state(
            &finished,
            MessageCounts {
                steering: 1,
                queued: 0,
            },
        );

        assert_eq!(output(&quiet, &["tests"], Until::All), None);
        assert_eq!(
            output(&steered, &["tests"], Until::All).unwrap(),
            "Finished: build.\nNot found yet: tests.\nA new message arrived."
        );
    }

    #[test]
    fn an_unbound_task_is_an_escape_only_for_any() {
        let waiting = state(
            &[("first", TaskStatus::Pending("a".into()))],
            MessageCounts {
                steering: 0,
                queued: 0,
            },
        );
        let tasks = ["first".into(), "second".into()];

        assert!(dependencies(&waiting, &tasks, Until::Any).is_none());
        let all = dependencies(&waiting, &tasks, Until::All).unwrap();
        core::assert_matches!(all, TaskWait::All(calls) if calls == ["a"]);
    }

    #[test]
    fn waits_reject_unknown_tasks() {
        let state = state(
            &[
                ("build", TaskStatus::Unknown),
                ("lint", TaskStatus::Completed("1".into())),
            ],
            MessageCounts {
                steering: 0,
                queued: 0,
            },
        );

        assert_eq!(
            output(&state, &[], Until::All).unwrap(),
            "Error: No call in this conversation uses these task names: build."
        );
    }

    #[test]
    fn cancels_reject_unknown_tasks_while_others_are_not_found_yet() {
        let state = state(
            &[("typo", TaskStatus::Unknown)],
            MessageCounts {
                steering: 0,
                queued: 0,
            },
        );

        let error = found(&state, &["tests".into(), "typo".into()]).unwrap_err();

        assert!(matches!(
            error,
            Error::Input(message)
                if message == "No call in this conversation uses these task names: typo."
        ));
    }

    #[test]
    fn setup_describes_no_config_and_tool_call_access() {
        assert_eq!(schema(), json!({ "type": "object", "properties": {} }));
        let access = requirements();
        assert!(access.tool_calls);
        assert!(!access.agents && access.roles == RoleAccess::None);
    }
}
