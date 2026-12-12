use crate::{
    bindings::{
        exports::fleet::providers::tools::{ToolsError, ToolsErrorKind},
        fleet::providers::{
            tool_access::{self, ToolAccessError, ToolAccessErrorKind},
            types::{BlobId, ContentBlock, Recovery, ToolKey, ToolOutput},
        },
    },
    catalog::{self, Entry},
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

/// The most tool calls that may run at once, which bounds the results held until delivery.
const CALL_LIMIT: usize = 64;

/// The most stack the engine may use, which ends deep recursion before the host's stack runs out.
const STACK_LIMIT: usize = 16 << 10;

/// How many times the engine may check for interruption in a run, which bounds its computation.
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

/// A tool call the script made that has not been sent.
struct Call {
    tool: ToolKey,
    input: String,
    pending: Pending,
}

/// The promise of a tool call that has not been delivered.
///
/// It holds the call's input as a JavaScript string, so that the engine's memory limit counts the
/// inputs of calls in flight.
struct Pending {
    #[expect(dead_code, reason = "held for the engine's memory limit")]
    input: Persistent<rquickjs::String<'static>>,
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

/// A run of a script that has ended.
pub struct Run<T> {
    /// The value the script returned as its caller reads it, or the error that ended the run.
    pub result: Result<T, String>,
    /// The lines the script logged.
    pub log: Vec<String>,
    /// The images of the results the script received, in the order of their calls.
    pub images: Vec<BlobId>,
    /// The keys of the tool calls the run made.
    pub keys: Vec<String>,
}

/// Runs code as the body of an async function and returns its log, result and images.
#[expect(
    clippy::future_not_send,
    reason = "QuickJS values are not Send and the export does not need it"
)]
pub async fn execute(code: &str) -> Result<ToolOutput, ToolsError> {
    let run = run(code, &[], "", returned).await?;
    let (text, is_error) = match run.result {
        Ok(text) => (text, false),
        Err(text) => (Some(text), true),
    };
    Ok(output(run.log, text, run.images, is_error))
}

/// Runs code as the body of an async function with globals given as JSON, and reads the value
/// it returns.
///
/// Tool calls run concurrently, and their results are delivered in the order the script made
/// them. After each result, the script runs until it waits again. The calls a script makes
/// therefore depend only on the script, its globals and the results. Each call is keyed by the
/// prefix and its position, so a retried run makes the same calls with the same keys, and tool
/// access replays the calls that completed.
#[expect(
    clippy::future_not_send,
    reason = "QuickJS values are not Send and the export does not need it"
)]
pub async fn run<T>(
    code: &str,
    globals: &[(&str, &str)],
    prefix: &str,
    read: impl for<'js> FnOnce(&Ctx<'js>, Value<'js>) -> Result<T, String>,
) -> Result<Run<T>, ToolsError> {
    let tools = match tool_access::list().await {
        Ok(tools) => tools,
        Err(error) => {
            return Ok(Run {
                result: Err(stopped(error)?.into()),
                log: Vec::new(),
                images: Vec::new(),
                keys: Vec::new(),
            });
        }
    };
    let entries = tools.into_iter().map(Entry::new).collect();
    let interrupts = Rc::new(Cell::new(0_u32));
    let runtime = limited(&interrupts).map_err(|error| engine_error(&error))?;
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
        kind: ToolsErrorKind::Other,
        recovery: Recovery::Never,
        message: format!("could not define the tools of the role in the script: {message}"),
    })?;
    let mut running = FuturesOrdered::new();
    let mut images = Vec::new();
    let mut keys = Vec::new();
    let end = match with(&context, |ctx| evaluate(&ctx, code, globals)) {
        Err(end) => end,
        Ok(promise) => loop {
            if let Some(end) = with(&context, |ctx| settled(&ctx, &promise)) {
                break end;
            }
            if interrupts.get() > INTERRUPT_LIMIT {
                break End::Stopped(TOO_LONG.into());
            }
            while running.len() < CALL_LIMIT
                && let Some(call) = calls.borrow_mut().pop_front()
            {
                let key = format!("{prefix}{}", keys.len());
                keys.push(key.clone());
                running.push_back(async move {
                    let result = tool_access::call(key, call.tool, call.input).await;
                    (call.pending, result)
                });
            }
            let Some((pending, result)) = running.next().await else {
                break End::Stopped("The script waited for a promise that never settles.".into());
            };
            let result = match result {
                Ok(output) => {
                    images.extend(output.content.iter().filter_map(|block| match block {
                        ContentBlock::Image(id) => Some(*id),
                        ContentBlock::Text(_) => None,
                    }));
                    Ok(output)
                }
                Err(error) if error.kind == ToolAccessErrorKind::ToolNotFound => Err(error.message),
                Err(error) => break End::Stopped(stopped(error)?.into()),
            };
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
    let result = with(&context, |ctx| match end {
        End::Returned(value) => value
            .restore(&ctx)
            .map_err(|error| error.to_string())
            .and_then(|value| read(&ctx, value)),
        End::Threw(value) => Err(format!("Uncaught {}", thrown(&ctx, &console, value))),
        End::Stopped(text) => Err(text),
    });
    let result = if interrupts.get() > INTERRUPT_LIMIT {
        Err(TOO_LONG.into())
    } else {
        result
    };
    runtime.set_memory_limit(0);
    let log = with(&context, |ctx| lines(&ctx, &console));
    Ok(Run {
        result,
        log,
        images,
        keys,
    })
}

/// Returns a runtime with the limits of a run, which counts its checks for interruption.
fn limited(interrupts: &Rc<Cell<u32>>) -> rquickjs::Result<Runtime> {
    let runtime = Runtime::new()?;
    runtime.set_memory_limit(MEMORY_LIMIT);
    runtime.set_max_stack_size(STACK_LIMIT);
    runtime.set_interrupt_handler(Some(Box::new({
        let interrupts = Rc::clone(interrupts);
        move || {
            interrupts.set(interrupts.get().saturating_add(1));
            interrupts.get() > INTERRUPT_LIMIT
        }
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
    let prelude: Object = eval::<Function>(ctx, "prelude", PRELUDE)?.call((LOG_LIMIT,))?;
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

/// Defines globals from their JSON and starts the script's function, returning its promise or
/// how the run ended if it cannot start.
fn evaluate(
    ctx: &Ctx<'_>,
    code: &str,
    globals: &[(&str, &str)],
) -> Result<Persistent<Promise<'static>>, End> {
    for (name, json) in globals {
        ctx.json_parse(*json)
            .and_then(|value| ctx.globals().set(*name, value))
            .map_err(|error| failure(ctx, error))?;
    }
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
            let Some(calls) = calls.upgrade() else {
                return Err(Exception::throw_internal(&ctx, "The run has ended."));
            };
            let (promise, resolve, reject) = ctx.promise()?;
            calls.borrow_mut().push_back(Call {
                tool: tool.clone(),
                input,
                pending: Pending {
                    input: Persistent::save(&ctx, json),
                    resolve: Persistent::save(&ctx, resolve),
                    reject: Persistent::save(&ctx, reject),
                },
            });
            Ok(promise)
        },
    )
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

/// Resolves a call's promise with the tool's result, or rejects it with an `Error`.
fn deliver(
    ctx: &Ctx<'_>,
    pending: Pending,
    result: Result<ToolOutput, String>,
) -> rquickjs::Result<()> {
    let value = result.and_then(|output| {
        let text = output
            .content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text(text) => Some(text.as_str()),
                ContentBlock::Image(_) => None,
            })
            .collect::<Vec<_>>();
        match (output.is_error, output.structured_content) {
            (true, _) => Err(text.join("\n")),
            (false, Some(json)) => Ok(ctx.json_parse(json)),
            (false, None) if text.is_empty() => Ok(Ok(Value::new_null(ctx.clone()))),
            (false, None) => Ok(text.join("\n").into_js(ctx)),
        }
    });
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

/// Returns the text of a returned value, as it is for a string and otherwise as JSON.
pub fn returned<'js>(ctx: &Ctx<'js>, value: Value<'js>) -> Result<Option<String>, String> {
    if let Some(text) = value.as_string() {
        return text
            .to_string_lossy()
            .map(Some)
            .map_err(|error| error.to_string());
    }
    json(ctx, value)
}

/// Returns the JSON of a returned value, or none for a value that JSON leaves out.
pub fn json<'js>(ctx: &Ctx<'js>, value: Value<'js>) -> Result<Option<String>, String> {
    match ctx
        .json_stringify(value)
        .and_then(|json| json.map(|json| json.to_string()).transpose())
    {
        Ok(json) => Ok(json),
        Err(Error::Exception) => {
            let error = ctx.catch();
            let message = error
                .as_exception()
                .and_then(Exception::message)
                .unwrap_or_default();
            Err(format!(
                "The returned value cannot be converted to JSON: {message}"
            ))
        }
        Err(error) => Err(error.to_string()),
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

/// Returns the message for a run that tool access stopped.
///
/// A run whose calls exceeded the budget or changed since an earlier attempt returns an error to
/// the model. Other errors fail the call with their recovery, so that it is retried.
fn stopped(error: ToolAccessError) -> Result<&'static str, ToolsError> {
    match error.kind {
        ToolAccessErrorKind::BudgetExceeded => Ok(
            "The script's tool calls returned more data than a single run may keep. Split the \
             work into smaller runs.",
        ),
        ToolAccessErrorKind::Conflict => Ok(
            "The run could not be resumed because its tool calls changed. Some calls may \
             already have taken effect.",
        ),
        ToolAccessErrorKind::ToolNotFound
        | ToolAccessErrorKind::ScopeClosed
        | ToolAccessErrorKind::Other => Err(ToolsError {
            kind: ToolsErrorKind::Other,
            recovery: error.recovery,
            message: error.message,
        }),
    }
}

/// Returns an output with the log and text as one text block, followed by the images.
pub fn output(
    log: Vec<String>,
    text: Option<String>,
    images: Vec<BlobId>,
    is_error: bool,
) -> ToolOutput {
    let text = log.into_iter().chain(text).collect::<Vec<_>>().join("\n");
    ToolOutput {
        content: iter::once(ContentBlock::Text(text))
            .chain(images.into_iter().map(ContentBlock::Image))
            .collect(),
        structured_content: None,
        is_error,
    }
}

fn engine_error(error: &Error) -> ToolsError {
    ToolsError {
        kind: ToolsErrorKind::Other,
        recovery: Recovery::Unknown,
        message: format!("the JavaScript engine failed: {error}"),
    }
}
