use crate::{
    bindings::{
        self,
        exports::fleet::providers::tools::{
            ToolDetach, ToolEvent, ToolSuspension, ToolsError, ToolsErrorKind,
        },
        fleet::providers::{
            agents::{self, AgentsError, AgentsErrorKind, MessageId},
            tool_access::{self, ToolAccessError, ToolAccessErrorKind},
            tool_calls::{self, ToolCallsErrorKind},
            types::{AgentId, ContentBlock, Recovery, ToolContext, ToolOutput},
        },
        wasi::clocks::system_clock,
    },
    iteration::{Progress, Queue, Start, Step, Then},
};
use core::{fmt::Display, time::Duration};
use rquickjs::{Ctx, Value};
use serde::Deserialize;
use serde_json::value::RawValue;
use wit_bindgen::{StreamReader, StreamWriter};

/// The resume value of a loop that has detached, which tells a wake from a first execution.
const DETACHED: &str = "detached";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    task: String,
    code: String,
    #[serde(default)]
    state: Option<Box<RawValue>>,
    #[serde(default)]
    queue: Queue,
}

/// What an iteration returned, with the text of `done` as `execute` shows a returned value.
struct Returned {
    step: Step,
    done: Option<String>,
}

/// Why an execution of a loop ends without suspending.
enum Stop {
    /// The loop ends with an output.
    Output(ToolOutput),
    /// The execution fails, and Fleet retries it as the error's recovery says.
    Failed(ToolsError),
}

/// Streams an execution of a loop.
///
/// The first execution binds the task, detaches and suspends until the first iteration is due.
/// Each later execution runs the current iteration once it is due, and then suspends until the
/// next one is due or ends the loop.
pub fn execute(
    context: ToolContext,
    resume: Option<String>,
    input: String,
) -> StreamReader<Result<ToolEvent, ToolsError>> {
    let (mut writer, reader) = bindings::wit_stream::new();
    drop(wit_bindgen::spawn_local(async move {
        let event = match run(&context, resume.is_none(), &input, &mut writer).await {
            Ok(event) => Ok(event),
            Err(Stop::Output(output)) => Ok(ToolEvent::Output(output)),
            Err(Stop::Failed(error)) => Err(error),
        };
        drop(writer.write_one(event).await);
    }));
    reader
}

/// Returns the output of an interrupted loop.
pub fn interrupted_output() -> ToolOutput {
    crate::plugin::error_output(
        "The loop was interrupted. Its pending messages stay queued.".into(),
    )
}

#[expect(
    clippy::future_not_send,
    reason = "QuickJS values are not Send and the export does not need it"
)]
async fn run(
    context: &ToolContext,
    first: bool,
    input: &str,
    writer: &mut StreamWriter<Result<ToolEvent, ToolsError>>,
) -> Result<ToolEvent, Stop> {
    let input = serde_json::from_str::<Input>(input)
        .map_err(|error| Stop::Output(crate::plugin::error_output(error.to_string())))?;
    if first {
        start(&input.task, writer).await
    } else {
        iterate(context, &input).await
    }
}

/// Binds the loop's task, detaches and suspends until now, so that iterations run only in later
/// executions.
///
/// A call through tool access, which cannot suspend, fails here before it runs any iteration.
async fn start(
    task: &str,
    writer: &mut StreamWriter<Result<ToolEvent, ToolsError>>,
) -> Result<ToolEvent, Stop> {
    bind(task).await?;
    let detach = ToolDetach {
        output: ToolOutput {
            content: vec![ContentBlock::Text(format!(
                "Running in the background as task {task}."
            ))],
            structured_content: None,
            is_error: false,
        },
        resume: Some(DETACHED.into()),
    };
    if writer
        .write_one(Ok(ToolEvent::Detached(detach)))
        .await
        .is_some()
    {
        return Err(Stop::Output(interrupted_output()));
    }
    Ok(suspend(clock()))
}

/// Runs the current iteration once it is due.
///
/// The iteration keeps its time before it runs and its message before sending it. A retried
/// iteration therefore runs at the same time, tool access replays its calls, and it sends the same
/// message with the same keys. Moving to the next iteration forgets the calls.
#[expect(
    clippy::future_not_send,
    reason = "QuickJS values are not Send and the export does not need it"
)]
async fn iterate(context: &ToolContext, input: &Input) -> Result<ToolEvent, Stop> {
    let saved = tool_access::state()
        .await
        .map_err(|error| access_error("could not read the loop's progress", error))?;
    let mut progress = match saved {
        Some(saved) => serde_json::from_slice(&saved).map_err(|error| {
            failure("could not read the loop's progress", error, Recovery::Never)
        })?,
        None => Progress::new(input.state.clone()),
    };
    let now = match progress.start(clock()) {
        Start::Waiting(due) => return Ok(suspend(due)),
        Start::Started(now) => {
            checkpoint(&progress, Vec::new()).await?;
            now
        }
        Start::Resumed(now) => now,
    };
    let globals = [("state", progress.state.get()), ("now", &now.to_string())];
    let run = crate::script::run(&input.code, &globals, &progress.calls(), read)
        .await
        .map_err(Stop::Failed)?;
    let Returned { step, done } = match run.result {
        Ok(returned) => returned,
        Err(text) => {
            let output = crate::script::output(run.log, Some(text), run.images, true);
            return Err(Stop::Output(output));
        }
    };
    if progress.decide(step.message) {
        checkpoint(&progress, Vec::new()).await?;
    }
    if let Some(text) = progress.outbox.clone() {
        deliver(context.agent_id, input.queue, &mut progress, text).await?;
    }
    match step.then {
        Then::Done(_) => Ok(ToolEvent::Output(crate::script::output(
            run.log, done, run.images, false,
        ))),
        Then::Next(due, state) => {
            progress.advance(due, state);
            checkpoint(&progress, run.keys).await?;
            Ok(suspend(due))
        }
    }
}

/// Reads the value an iteration returned.
fn read<'js>(ctx: &Ctx<'js>, value: Value<'js>) -> Result<Returned, String> {
    let step = Step::parse(crate::script::json(ctx, value)?.as_deref())?;
    let done = match &step.then {
        Then::Done(done) => {
            let value = ctx
                .json_parse(done.get())
                .map_err(|error| error.to_string())?;
            crate::script::returned(ctx, value)?
        }
        Then::Next(..) => None,
    };
    Ok(Returned { step, done })
}

/// Binds the loop's task to its call.
async fn bind(task: &str) -> Result<(), Stop> {
    tool_calls::bind(task.into())
        .await
        .map_err(|error| match error.kind {
            ToolCallsErrorKind::ScopeClosed => Stop::Output(interrupted_output()),
            ToolCallsErrorKind::HandleInUse => Stop::Output(crate::plugin::error_output(format!(
                "Another running call already uses the task name {task}. Choose a different name."
            ))),
            ToolCallsErrorKind::Conflict | ToolCallsErrorKind::Other => {
                failure("could not bind the task", error.message, Recovery::Unknown)
            }
        })
}

/// Sends a message to the agent, or changes the loop's pending message as the queue says.
async fn deliver(
    agent: AgentId,
    queue: Queue,
    progress: &mut Progress,
    text: String,
) -> Result<(), Stop> {
    if let Some((id, text)) = queue.change(progress.message.as_ref(), &text) {
        let content = vec![ContentBlock::Text(text.clone())];
        match agents::edit(progress.key("edit"), message_id(id), content).await {
            Ok(()) => {
                progress.message = queue.keep(id, text);
                return Ok(());
            }
            Err(error) if error.kind == AgentsErrorKind::NotPending => {}
            Err(error) => return Err(agents_error(error)),
        }
    }
    let content = vec![ContentBlock::Text(text.clone())];
    let id = agents::send(progress.key("send"), agent, content)
        .await
        .map_err(agents_error)?;
    progress.message = queue.keep((u128::from(id.high) << 64) | u128::from(id.low), text);
    Ok(())
}

/// Keeps the loop's progress and forgets the calls with the given keys.
async fn checkpoint(progress: &Progress, forget: Vec<String>) -> Result<(), Stop> {
    let state = serde_json::to_vec(progress).expect("progress is JSON");
    tool_access::checkpoint(state, forget)
        .await
        .map_err(|error| match error.kind {
            ToolAccessErrorKind::BudgetExceeded => Stop::Output(crate::plugin::error_output(
                "The loop's state and message are larger than a loop may keep.".into(),
            )),
            _ => access_error("could not save the loop's progress", error),
        })
}

fn suspend(until: u64) -> ToolEvent {
    ToolEvent::Suspended(ToolSuspension {
        until,
        resume: Some(DETACHED.into()),
    })
}

/// Reads the host's wall clock in Unix milliseconds.
fn clock() -> u64 {
    let instant = system_clock::now();
    let since_epoch = u64::try_from(instant.seconds).map_or(Duration::ZERO, |seconds| {
        Duration::new(seconds, instant.nanoseconds)
    });
    u64::try_from(since_epoch.as_millis()).unwrap_or(u64::MAX)
}

fn message_id(id: u128) -> MessageId {
    MessageId {
        high: u64::try_from(id >> 64).expect("high bits fit in u64"),
        low: u64::try_from(id & u128::from(u64::MAX)).expect("low bits fit in u64"),
    }
}

fn agents_error(error: AgentsError) -> Stop {
    match error.kind {
        AgentsErrorKind::ScopeClosed => Stop::Output(interrupted_output()),
        AgentsErrorKind::AccessDenied | AgentsErrorKind::Conflict => failure(
            "could not message the agent",
            error.message,
            Recovery::Never,
        ),
        AgentsErrorKind::AgentNotFound
        | AgentsErrorKind::MessageNotFound
        | AgentsErrorKind::NotPending
        | AgentsErrorKind::Other => failure(
            "could not message the agent",
            error.message,
            Recovery::Unknown,
        ),
    }
}

fn access_error(context: &str, error: ToolAccessError) -> Stop {
    failure(context, error.message, error.recovery)
}

fn failure(context: &str, error: impl Display, recovery: Recovery) -> Stop {
    Stop::Failed(ToolsError {
        kind: ToolsErrorKind::Other,
        recovery,
        message: format!("{context}: {error}"),
    })
}
