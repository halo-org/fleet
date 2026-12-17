use crate::{
    bindings::{
        exports::fleet::providers::tools::ToolsError,
        fleet::providers::{
            tool_access,
            types::{AgentId, Attachment, ContentBlock, Recovery, ToolKey, ToolOutput},
        },
    },
    catalog::{self, Entry},
    replay::{self, Replay, Reply, Request, Response},
};
use core::{
    cell::{Cell, RefCell},
    iter,
};
use futures_util::{StreamExt as _, stream::FuturesOrdered};
use rquickjs::{
    Array, Coerced, Context, Ctx, Error, Exception, FromJs as _, Function, IntoJs as _, Object,
    Persistent, Promise, Runtime, Value,
    context::{
        EvalOptions,
        intrinsic::{Date, Eval, Json, MapSet, Proxy, RegExp, RegExpCompiler, TypedArrays},
    },
    function::Opt,
    object::Property,
    qjs,
};
use std::{
    collections::{BTreeMap, VecDeque, btree_map},
    rc::{Rc, Weak},
};

/// The most memory the engine may allocate for a run, and again for describing how it ended.
const MEMORY_LIMIT: usize = 64 << 20;

/// The most UTF-16 code units the log may hold.
const LOG_LIMIT: u32 = 1 << 20;

/// The most operations in flight, which bounds the results held until delivery.
const CALL_LIMIT: usize = 64;

/// The most stack the engine may use, which ends deep recursion before the host's stack runs out.
const STACK_LIMIT: usize = 16 << 10;

/// The computation budget in interrupt checks, replenished after a long sleep.
const INTERRUPT_LIMIT: u32 = 5_000;

const PRELUDE: &str = include_str!("prelude.js");

const TOO_LONG: &str = "The script computed for too long.";

/// A JSON object, as tool access takes a tool's input.
type JsonObject = serde_json::Map<String, serde_json::Value>;

/// The built-in objects available to scripts besides the base objects.
type Intrinsics = (
    Date,
    Eval,
    RegExpCompiler,
    RegExp,
    Json,
    Proxy,
    MapSet,
    TypedArrays,
    rquickjs::context::intrinsic::Promise,
);

/// An operation the script requested that has not started.
struct Call {
    request: Request,
    pending: Pending,
}

/// The promise of an operation whose result has not been delivered.
///
/// Holds the input in the engine so its memory limit counts the inputs of calls in flight.
struct Pending {
    #[expect(dead_code, reason = "held for the engine's memory limit")]
    input: Persistent<Value<'static>>,
    resolve: Persistent<Function<'static>>,
    reject: Persistent<Function<'static>>,
}

/// The log and the function that formats values as text, which the prelude defines.
struct Console {
    lines: Persistent<Array<'static>>,
    format: Persistent<Function<'static>>,
}

/// How a run ended.
enum End {
    /// The script's function returned a value.
    Returned(Persistent<Value<'static>>),
    /// The script's function threw a value.
    Threw(Persistent<Value<'static>>),
    /// The run was stopped with a message for the model.
    Stopped(String),
}

/// Runs code as the body of an async function and returns its log, result and attachments.
///
/// Tool calls, sleeps and messages share a delivery queue. After each result, the script runs
/// until it waits again. Delivering in call order lets a retry reproduce the same operations
/// with the same keys, even when replay is faster than the first run.
#[expect(
    clippy::future_not_send,
    reason = "QuickJS values are not Send and the export does not need it"
)]
pub async fn run(code: &str, agent: AgentId, mut replay: Replay) -> Result<ToolOutput, ToolsError> {
    let tools = match tool_access::list().await {
        Ok(tools) => tools,
        Err(error) => {
            let text = replay::Error::from(error).stopped()?;
            return Ok(output(Vec::new(), Some(text.into()), Vec::new(), true));
        }
    };
    let entries = tools.into_iter().map(Entry::new).collect();
    let interrupts = Rc::new(Cell::new(0_u32));
    let runtime = engine(Rc::clone(&interrupts))?;
    let context = Context::custom::<Intrinsics>(&runtime).map_err(|error| engine_error(&error))?;
    let calls = Rc::new(RefCell::new(VecDeque::new()));
    let console = with(&context, |ctx| {
        install(&ctx, &calls, entries).map_err(|error| match error {
            Error::Exception => ctx
                .catch()
                .as_exception()
                .and_then(Exception::message)
                .unwrap_or_else(|| "a value was thrown".into()),
            error => error.to_string(),
        })
    })
    .map_err(|message| ToolsError {
        recovery: Recovery::Never,
        message: format!("could not define the tools of the role in the script: {message}"),
    })?;
    let mut running = FuturesOrdered::new();
    let mut attachments = Vec::new();
    let mut refreshed = 0_u64;
    let end = match with(&context, |ctx| evaluate(&ctx, code)) {
        Err(end) => end,
        Ok(promise) => 'run: loop {
            if let Some(end) = with(&context, |ctx| settled(&ctx, &promise)) {
                break end;
            }
            if interrupts.get() > INTERRUPT_LIMIT {
                break End::Stopped(TOO_LONG.into());
            }
            while running.len() < CALL_LIMIT {
                let Some(call) = calls.borrow_mut().pop_front() else {
                    break;
                };
                let started = match replay.start(agent, call.request).await {
                    Ok(started) => started,
                    Err(error) => break 'run End::Stopped(error.stopped()?.into()),
                };
                running.push_back(async move { (call.pending, started.finish().await) });
            }
            let Some((pending, result)) = running.next().await else {
                break End::Stopped("The script waited for a promise that never settles.".into());
            };
            let result = match replay.complete(result).await {
                Ok(result) => result,
                Err(error) => break End::Stopped(error.stopped()?.into()),
            };
            match &result {
                Response::Tool(output) => {
                    attachments.extend(output.content.iter().filter_map(|block| match block {
                        ContentBlock::Attachment(a) => Some(a.clone()),
                        ContentBlock::Text(_) => None,
                    }));
                }
                Response::Slept { ms, until }
                    if *ms >= 1_000 && until.saturating_sub(refreshed) >= 1_000_000_000 =>
                {
                    refreshed = *until;
                    interrupts.set(0);
                }
                Response::Slept { .. } | Response::Reply(_) | Response::Wait { .. } => {
                    interrupts.set(interrupts.get().saturating_add(1));
                }
            }
            let delivered = with(&context, |ctx| {
                deliver(&ctx, pending, result).map_err(|error| failure(&ctx, error))
            });
            if let Err(end) = delivered {
                break end;
            }
        },
    };
    drop(running);
    runtime.set_memory_limit(MEMORY_LIMIT.saturating_mul(2));
    let (text, is_error) = with(&context, |ctx| match end {
        End::Returned(value) => returned(&ctx, value),
        End::Threw(value) => (
            Some(format!("Uncaught {}", thrown(&ctx, &console, value))),
            true,
        ),
        End::Stopped(text) => (Some(text), true),
    });
    let (text, is_error) = if interrupts.get() > INTERRUPT_LIMIT {
        (Some(TOO_LONG.into()), true)
    } else {
        (text, is_error)
    };
    runtime.set_memory_limit(0);
    let log = with(&context, |ctx| lines(&ctx, &console));
    Ok(output(log, text, attachments, is_error))
}

/// Creates the engine with the run's memory, stack and computation limits.
fn engine(interrupts: Rc<Cell<u32>>) -> Result<Runtime, ToolsError> {
    let runtime = Runtime::new().map_err(|error| engine_error(&error))?;
    runtime.set_memory_limit(MEMORY_LIMIT);
    runtime.set_max_stack_size(STACK_LIMIT);
    runtime.set_interrupt_handler(Some(Box::new(move || {
        interrupts.set(interrupts.get().saturating_add(1));
        interrupts.get() > INTERRUPT_LIMIT
    })));
    Ok(runtime)
}

/// Defines the script's globals and returns its console.
///
/// A toolkit whose alias is also the alias of a tool puts its tools on that tool's function.
fn install(
    ctx: &Ctx<'_>,
    calls: &Rc<RefCell<VecDeque<Call>>>,
    mut entries: Vec<Entry>,
) -> rquickjs::Result<Console> {
    let enqueue = action(ctx, Rc::downgrade(calls))?;
    let prelude: Object = eval::<Function>(ctx, "prelude", PRELUDE)?.call((LOG_LIMIT, enqueue))?;
    entries.sort_by_key(|entry| matches!(entry.tool.key, ToolKey::Toolkit(_)));
    let tools = Object::new(ctx.clone())?;
    tools.set_prototype(None)?;
    let mut namespaces = BTreeMap::new();
    for entry in &entries {
        let function = tool(ctx, Rc::downgrade(calls), entry.tool.key.clone())?;
        match &entry.tool.key {
            ToolKey::Tool(alias) => {
                namespaces.insert(alias.as_str(), function.as_inner().clone());
                tools.prop(alias.as_str(), Property::from(function).enumerable())?;
            }
            ToolKey::Toolkit((toolkit, alias)) => {
                let namespace = match namespaces.entry(toolkit.as_str()) {
                    btree_map::Entry::Occupied(namespace) => namespace.into_mut(),
                    btree_map::Entry::Vacant(namespace) => {
                        let object = Object::new(ctx.clone())?;
                        object.set_prototype(None)?;
                        tools.prop(
                            toolkit.as_str(),
                            Property::from(object.clone()).enumerable(),
                        )?;
                        namespace.insert(object)
                    }
                };
                namespace.prop(alias.as_str(), Property::from(function).enumerable())?;
            }
        }
    }
    ctx.globals().set("tools", tools)?;
    ctx.globals().set("search", search(ctx, entries)?)?;
    Ok(Console {
        lines: Persistent::save(ctx, prelude.get::<_, Array>("lines")?),
        format: Persistent::save(ctx, prelude.get::<_, Function>("format")?),
    })
}

/// Starts the script's function and returns its promise, or how the run ended if it cannot.
fn evaluate(ctx: &Ctx<'_>, code: &str) -> Result<Persistent<Promise<'static>>, End> {
    let code = format!("(async () => {{{code}\n}})()");
    eval::<Promise>(ctx, "code", code)
        .map(|promise| Persistent::save(ctx, promise))
        .map_err(|error| failure(ctx, error))
}

/// Runs a function in the context, measuring the engine's stack from the current frame.
///
/// The engine's stack limit is relative to the frame it was last entered from, which differs
/// between polls.
fn with<R>(context: &Context, f: impl FnOnce(Ctx<'_>) -> R) -> R {
    context.with(|ctx| {
        // SAFETY: The context belongs to a live runtime.
        let runtime = unsafe { qjs::JS_GetRuntime(ctx.as_raw().as_ptr()) };
        // SAFETY: The runtime is live and only used on this thread.
        unsafe {
            qjs::JS_UpdateStackTop(runtime);
        }
        f(ctx)
    })
}

fn eval<'js, T: rquickjs::FromJs<'js>>(
    ctx: &Ctx<'js>,
    filename: &str,
    source: impl Into<Vec<u8>>,
) -> rquickjs::Result<T> {
    let mut options = EvalOptions::default();
    options.filename = Some(filename.into());
    ctx.eval_with_options(source, options)
}

/// Returns a function that calls a tool with one JSON object and returns a promise of its result.
fn tool<'js>(
    ctx: &Ctx<'js>,
    calls: Weak<RefCell<VecDeque<Call>>>,
    tool: ToolKey,
) -> rquickjs::Result<Function<'js>> {
    Function::new(
        ctx.clone(),
        move |ctx: Ctx<'js>, input: Opt<Value<'js>>| -> rquickjs::Result<Promise<'js>> {
            let json = match input.0.filter(|input| !input.is_undefined()) {
                Some(input) => ctx.json_stringify(input)?,
                None => Some(rquickjs::String::from_str(ctx.clone(), "{}")?),
            };
            let Some(json) = json else {
                return Err(Exception::throw_type(
                    &ctx,
                    "A tool takes one object as its input.",
                ));
            };
            let input = json.to_string()?;
            if let Err(error) = serde_json::from_str::<JsonObject>(&input) {
                return Err(Exception::throw_type(
                    &ctx,
                    &format!("A tool takes one object as its input: {error}"),
                ));
            }
            enqueue(
                &ctx,
                &calls,
                json.into_value(),
                Request::Tool(tool.clone(), input),
            )
        },
    )
}

/// Returns the prelude's callback for a sleep duration or a message request encoded as JSON.
fn action<'js>(
    ctx: &Ctx<'js>,
    calls: Weak<RefCell<VecDeque<Call>>>,
) -> rquickjs::Result<Function<'js>> {
    Function::new(ctx.clone(), move |ctx: Ctx<'js>, input: Value<'js>| {
        let request = if let Some(json) = input.as_string() {
            Request::message(&json.to_string()?).map_err(|_| {
                Exception::throw_type(&ctx, "Invalid Unicode in message text or ID.")
            })?
        } else {
            Request::Sleep(u32::from_js(&ctx, input.clone())?)
        };
        enqueue(&ctx, &calls, input, request)
    })
}

/// Queues a request and returns the promise that receives its result.
fn enqueue<'js>(
    ctx: &Ctx<'js>,
    calls: &Weak<RefCell<VecDeque<Call>>>,
    input: Value<'js>,
    request: Request,
) -> rquickjs::Result<Promise<'js>> {
    let Some(calls) = calls.upgrade() else {
        return Err(Exception::throw_internal(ctx, "The run has ended."));
    };
    let (promise, resolve, reject) = ctx.promise()?;
    calls.borrow_mut().push_back(Call {
        request,
        pending: Pending {
            input: Persistent::save(ctx, input),
            resolve: Persistent::save(ctx, resolve),
            reject: Persistent::save(ctx, reject),
        },
    });
    Ok(promise)
}

/// Returns `search(query, limit)`, which describes the tools matching a query.
fn search<'js>(ctx: &Ctx<'js>, entries: Vec<Entry>) -> rquickjs::Result<Function<'js>> {
    Function::new(
        ctx.clone(),
        move |ctx: Ctx<'js>, query: Opt<Value<'js>>, limit: Opt<Value<'js>>| {
            let given = |value: Opt<Value<'js>>| {
                value
                    .0
                    .filter(|value| !value.is_undefined() && !value.is_null())
            };
            let query = given(query)
                .map(|query| Coerced::<String>::from_js(&ctx, query))
                .transpose()?
                .map_or_else(String::new, |query| query.0);
            let limit = given(limit)
                .map(|limit| Coerced::<f64>::from_js(&ctx, limit))
                .transpose()?
                .map_or(10.0, |limit| limit.0);
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_precision_loss,
                clippy::cast_sign_loss,
                reason = "the limit is clamped to the number of tools"
            )]
            let limit = limit.clamp(0.0, entries.len() as f64) as usize;
            let found = catalog::search(&entries, &query, limit)
                .into_iter()
                .map(Entry::describe)
                .collect::<Vec<_>>();
            ctx.json_parse(serde_json::Value::from(found).to_string())
        },
    )
}

/// Runs the script's pending jobs and returns how it ended, if it has.
fn settled(ctx: &Ctx<'_>, promise: &Persistent<Promise<'static>>) -> Option<End> {
    let result = promise
        .clone()
        .restore(ctx)
        .and_then(|promise| promise.finish::<Value>());
    match result {
        Ok(value) => Some(End::Returned(Persistent::save(ctx, value))),
        Err(Error::WouldBlock) => None,
        Err(error) => Some(failure(ctx, error)),
    }
}

/// Ends a run with the value the script threw, or with an error of the engine.
fn failure(ctx: &Ctx<'_>, error: Error) -> End {
    match error {
        Error::Exception => End::Threw(Persistent::save(ctx, ctx.catch())),
        error => End::Stopped(error.to_string()),
    }
}

/// Resolves an operation's promise with its result or rejects it with an `Error`.
fn deliver(ctx: &Ctx<'_>, pending: Pending, result: Response) -> rquickjs::Result<()> {
    let value = match result {
        Response::Slept { .. } => Ok(Ok(Value::new_undefined(ctx.clone()))),
        Response::Reply(reply) | Response::Wait { reply, .. } => match reply {
            Reply::Sent(id) => Ok(id.into_js(ctx)),
            Reply::Changed(value) | Reply::Consumed(value) => Ok(value.into_js(ctx)),
            Reply::Rejected(message) => Err(message),
        },
        Response::Tool(output) => {
            let text = output
                .content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::Text(text) => Some(text.as_str()),
                    ContentBlock::Attachment(_) => None,
                })
                .collect::<Vec<_>>();
            match (output.is_error, output.structured_content) {
                (true, _) => Err(text.join("\n")),
                (false, Some(json)) => Ok(ctx.json_parse(json)),
                (false, None) if text.is_empty() => Ok(Ok(Value::new_null(ctx.clone()))),
                (false, None) => Ok(text.join("\n").into_js(ctx)),
            }
        }
    };
    match value {
        Ok(Ok(value)) => pending.resolve.restore(ctx)?.call((value,)),
        Ok(Err(Error::Exception)) => pending.reject.restore(ctx)?.call((ctx.catch(),)),
        Ok(Err(error)) => Err(error),
        Err(message) => {
            let error = Exception::from_message(ctx.clone(), &message)?;
            pending.reject.restore(ctx)?.call((error,))
        }
    }
}

/// Returns the text of a returned value, and whether it is an error.
fn returned(ctx: &Ctx<'_>, value: Persistent<Value<'static>>) -> (Option<String>, bool) {
    let value = match value.restore(ctx) {
        Ok(value) => value,
        Err(error) => return (Some(error.to_string()), true),
    };
    if let Some(text) = value.as_string() {
        return match text.to_string_lossy() {
            Ok(text) => (Some(text), false),
            Err(error) => (Some(error.to_string()), true),
        };
    }
    match ctx
        .json_stringify(value)
        .and_then(|json| json.map(|json| json.to_string()).transpose())
    {
        Ok(json) => (json, false),
        Err(Error::Exception) => {
            let error = ctx.catch();
            let message = error
                .as_exception()
                .and_then(Exception::message)
                .unwrap_or_default();
            (
                Some(format!(
                    "The returned value cannot be converted to JSON: {message}"
                )),
                true,
            )
        }
        Err(error) => (Some(error.to_string()), true),
    }
}

/// Describes a value the script threw, with the name, message and stack of an `Error`.
///
/// The engine throws `null` when it cannot allocate an error.
fn thrown<'js>(ctx: &Ctx<'js>, console: &Console, value: Persistent<Value<'static>>) -> String {
    let format = |value: Value<'js>| -> rquickjs::Result<String> {
        console
            .format
            .clone()
            .restore(ctx)?
            .call::<_, rquickjs::String>((value,))?
            .to_string_lossy()
    };
    let described = value.restore(ctx).and_then(|value| {
        if value.is_null() {
            return Ok("null. The script may have run out of memory.".into());
        }
        let Some(exception) = value.as_exception() else {
            return format(value);
        };
        let mut text = format(exception.as_object().get("name")?)?;
        if let Some(message) = exception.message().filter(|message| !message.is_empty()) {
            text.push_str(": ");
            text.push_str(&message);
        }
        if let Some(stack) = exception
            .stack()
            .filter(|stack| !stack.trim_end().is_empty())
        {
            text.push('\n');
            text.push_str(stack.trim_end());
        }
        Ok(text)
    });
    described.unwrap_or_else(|error| match error {
        Error::Exception => {
            drop(ctx.catch());
            "a value that cannot be shown as text".into()
        }
        error => error.to_string(),
    })
}

/// Returns the lines the script logged.
fn lines(ctx: &Ctx<'_>, console: &Console) -> Vec<String> {
    console
        .lines
        .clone()
        .restore(ctx)
        .and_then(|lines| {
            lines
                .iter::<rquickjs::String>()
                .map(|line| line?.to_string_lossy())
                .collect()
        })
        .unwrap_or_else(|error| vec![error.to_string()])
}

/// Returns an output with the log and text as one text block, followed by the attachments.
fn output(
    log: Vec<String>,
    text: Option<String>,
    attachments: Vec<Attachment>,
    is_error: bool,
) -> ToolOutput {
    let text = log.into_iter().chain(text).collect::<Vec<_>>().join("\n");
    ToolOutput {
        content: iter::once(ContentBlock::Text(text))
            .chain(attachments.into_iter().map(ContentBlock::Attachment))
            .collect(),
        structured_content: None,
        is_error,
    }
}

fn engine_error(error: &Error) -> ToolsError {
    ToolsError {
        recovery: Recovery::Unknown,
        message: format!("the JavaScript engine failed: {error}"),
    }
}
