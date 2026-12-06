//! A WebAssembly plugin providing the tools of a [Model Context Protocol](https://modelcontextprotocol.io) server.

mod authentication;
mod bindings;
mod calling;
mod client;
mod config;
mod headers;
mod listing;
mod rpc;
mod sse;
mod tasks;
mod wasi_http;

pub(crate) use self::{
    authentication::HostCredentials,
    bindings::{
        exports::fleet::providers::tools::{
            Guest, MaxAge, Recovery, ToolDetach, ToolEvent, ToolList, Toolkit, ToolsError,
            ToolsErrorKind,
        },
        fleet::providers::{
            blobs::{self, BlobsErrorKind},
            tool_calls::{self, ToolCallsErrorKind},
            types::{AgentId, BlobId, ContentBlock, Tool, ToolContext, ToolOutput},
        },
    },
    config::Config,
};
use calling::{Attempt, Block, Called, Output};
use core::time::Duration;
use fleet_core::Timestamp;
use http::StatusCode;
use serde_json::{Map, Value};
use sha2::{Digest as _, Sha256};
use tasks::Task;
use wit_bindgen::{StreamReader, StreamWriter};

struct Mcp;

#[cfg(target_arch = "wasm32")]
bindings::export!(Mcp with_types_in bindings);

impl Guest for Mcp {
    async fn list_tools() -> Result<ToolList, ToolsError> {
        let config = Config::load().map_err(rejected)?;
        let listing = config.client().list_tools().await.map_err(|error| {
            tools_error(
                &format!(
                    "could not list the tools of the MCP server at {}",
                    config.url
                ),
                &error,
            )
        })?;
        let read_only = listing
            .tools
            .iter()
            .filter(|tool| listing::hint(tool, "readOnlyHint"));
        Ok(ToolList {
            toolkits: vec![
                toolkit("default", &listing.tools),
                toolkit("read_only", read_only),
            ],
            tools: listing.tools,
            max_age: MaxAge::Milliseconds(listing::max_age_ms(
                listing.ttl_ms,
                config.tool_list_max_age_seconds,
            )),
        })
    }

    #[expect(clippy::unused_async_trait_impl, reason = "matches the WIT export")]
    async fn execute(
        context: ToolContext,
        is_retry: bool,
        resume: Option<String>,
        input: String,
    ) -> StreamReader<Result<ToolEvent, ToolsError>> {
        let (mut writer, reader) = bindings::wit_stream::new();
        drop(wit_bindgen::spawn_local(async move {
            let output = execute(&context, is_retry, resume, &input, &mut writer).await;
            drop(writer.write_one(output.map(ToolEvent::Output)).await);
        }));
        reader
    }

    async fn interrupted_output(
        _context: ToolContext,
        resume: Option<String>,
        _input: String,
    ) -> Result<ToolOutput, ToolsError> {
        if let Some(id) = resume {
            let config = Config::load().map_err(rejected)?;
            config.client().cancel_task(&id).await.map_err(|error| {
                tools_error(
                    &format!(
                        "could not cancel task {id} on the MCP server at {}",
                        config.url
                    ),
                    &error,
                )
            })?;
        }
        Ok(interrupted())
    }
}

/// Calls a tool and returns its output.
///
/// When the server runs the call as a task, the call binds the task's ID as its task handle,
/// detaches and polls the task until it ends. A retry with the ID resumes polling.
async fn execute(
    context: &ToolContext,
    is_retry: bool,
    resume: Option<String>,
    input: &str,
    writer: &mut StreamWriter<Result<ToolEvent, ToolsError>>,
) -> Result<ToolOutput, ToolsError> {
    let config = Config::load().map_err(rejected)?;
    let client = config.client();
    let (id, delay) = if let Some(id) = resume {
        tool_calls::bind(id.clone()).await.map_err(|error| {
            bind_error(format!(
                "could not bind task {id} to the call: {}",
                error.message
            ))
        })?;
        (id, Duration::ZERO)
    } else {
        let task = match call(&config, context, is_retry, input).await? {
            Called::Output(output) => return store(context.agent_id, output).await,
            Called::Task(task) => task,
        };
        if let Err(error) = tool_calls::bind(task.id.clone()).await {
            let cancelled = client.abandon_task(&task.id).await;
            return match error.kind {
                ToolCallsErrorKind::HandleInUse => Ok(ToolOutput {
                    content: vec![ContentBlock::Text(format!(
                        "The MCP server started task {}, but another running call already uses that task ID. {cancelled}",
                        task.id
                    ))],
                    structured_content: None,
                    is_error: true,
                }),
                _ => Err(bind_error(format!(
                    "could not bind task {} to the call: {}. {cancelled}",
                    task.id, error.message
                ))),
            };
        }
        let detach = ToolDetach {
            output: ToolOutput {
                content: vec![ContentBlock::Text(detached(&task))],
                structured_content: None,
                is_error: false,
            },
            resume: Some(task.id.clone()),
        };
        drop(writer.write_one(Ok(ToolEvent::Detached(detach))).await);
        let delay = task.poll_interval();
        (task.id, delay)
    };
    let output = client.finish_task(&id, delay).await.map_err(|error| {
        tools_error(
            &format!(
                "could not follow task {id} on the MCP server at {}",
                config.url
            ),
            &error,
        )
    })?;
    store(context.agent_id, output).await
}

/// Sends a call, which may return a task.
async fn call(
    config: &Config,
    context: &ToolContext,
    is_retry: bool,
    input: &str,
) -> Result<Called, ToolsError> {
    let attempt = if is_retry {
        Attempt::Retry {
            trust_annotations: config.trust_annotations,
        }
    } else {
        Attempt::First
    };
    let arguments =
        serde_json::from_str::<Map<String, Value>>(input).map_err(|error| ToolsError {
            kind: ToolsErrorKind::Other,
            recovery: Recovery::Unknown,
            message: format!("invalid tool input: {error}"),
        })?;
    config
        .client()
        .call_tool(
            &context.tool.name,
            context.definition.as_ref(),
            &arguments,
            attempt,
        )
        .await
        .map_err(|error| {
            tools_error(
                &format!(
                    "could not call {} on the MCP server at {}",
                    context.tool.name, config.url
                ),
                &error,
            )
        })
}

/// Returns the output that tells the model the call continues as a task.
fn detached(task: &Task) -> String {
    let mut text = format!("Running in the background as task {}.", task.id);
    if let Some(message) = &task.status_message {
        text.push('\n');
        text.push_str(message);
    }
    text
}

fn interrupted() -> ToolOutput {
    ToolOutput {
        content: vec![ContentBlock::Text(
            "The tool call was interrupted. Its effects may have already occurred.".into(),
        )],
        structured_content: None,
        is_error: true,
    }
}

const fn bind_error(message: String) -> ToolsError {
    ToolsError {
        kind: ToolsErrorKind::Other,
        recovery: Recovery::Unknown,
        message,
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

/// Stores the output's images as blobs.
///
/// Images Fleet cannot store or does not recognize as images become a note in their place.
async fn store(agent_id: AgentId, output: Output) -> Result<ToolOutput, ToolsError> {
    let mut content = Vec::with_capacity(output.content.len());
    for block in output.content {
        content.push(match block {
            Block::Text(text) => ContentBlock::Text(text),
            Block::Image { media_type, data } => {
                let id = blob_id(agent_id, &media_type, &data);
                match blobs::put(id, media_type.clone(), data).await {
                    Ok(metadata) if metadata.image.is_some() => ContentBlock::Image(id),
                    Ok(_) => ContentBlock::Text(format!(
                        "An image of type {media_type} was omitted because Fleet does not support its format."
                    )),
                    Err(error)
                        if matches!(
                            error.kind,
                            BlobsErrorKind::InvalidData | BlobsErrorKind::TooLarge
                        ) =>
                    {
                        ContentBlock::Text(format!(
                            "An image of type {media_type} was omitted because Fleet could not store it: {}",
                            error.message
                        ))
                    }
                    Err(error) => {
                        return Err(ToolsError {
                            kind: ToolsErrorKind::Other,
                            recovery: match error.kind {
                                BlobsErrorKind::Denied => Recovery::Never,
                                _ => Recovery::Unknown,
                            },
                            message: format!(
                                "could not store an image of the tool result: {}",
                                error.message
                            ),
                        });
                    }
                }
            }
        });
    }
    Ok(ToolOutput {
        content,
        structured_content: output.structured_content,
        is_error: output.is_error,
    })
}

/// Returns a blob ID derived from the agent and the image, so a repeated image is stored once.
fn blob_id(agent_id: AgentId, media_type: &str, content: &[u8]) -> BlobId {
    let digest = Sha256::new()
        .chain_update(agent_id.high.to_be_bytes())
        .chain_update(agent_id.low.to_be_bytes())
        .chain_update(media_type)
        .chain_update([0])
        .chain_update(content)
        .finalize();
    let id = u128::from_be_bytes(*digest.first_chunk().expect("digest has 16 bytes"));
    BlobId {
        high: u64::try_from(id >> 64).expect("high bits fit in u64"),
        low: u64::try_from(id & u128::from(u64::MAX)).expect("low bits fit in u64"),
    }
}

const fn rejected(message: String) -> ToolsError {
    ToolsError {
        kind: ToolsErrorKind::Other,
        recovery: Recovery::Never,
        message,
    }
}

fn tools_error(context: &str, error: &client::Error) -> ToolsError {
    ToolsError {
        kind: match error {
            client::Error::UnsafeToRetry => ToolsErrorKind::UnsafeToRetry,
            _ => ToolsErrorKind::Other,
        },
        recovery: recovery(error, now),
        message: format!("{context}: {}", error_chain(error)),
    }
}

/// Returns when retrying may succeed, using the time a rate limited or unavailable server names.
fn recovery(error: &client::Error, now: fn() -> Timestamp) -> Recovery {
    match error {
        error if error.is_rejection() => Recovery::Never,
        client::Error::Unavailable {
            status: StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE,
            retry_after: Some(retry_after),
            ..
        } => fleet_models::retry_after(retry_after, now())
            .map_or(Recovery::Unknown, |until| Recovery::At(until.into())),
        _ => Recovery::Unknown,
    }
}

/// Reads the host's wall clock.
fn now() -> Timestamp {
    let instant = bindings::wasi::clocks::system_clock::now();
    let since_epoch = u64::try_from(instant.seconds).map_or(Duration::ZERO, |seconds| {
        Duration::new(seconds, instant.nanoseconds)
    });
    u64::try_from(since_epoch.as_millis())
        .unwrap_or(u64::MAX)
        .into()
}

fn error_chain(error: &dyn core::error::Error) -> String {
    let mut message = error.to_string();
    let mut source = error.source();
    while let Some(error) = source {
        message.push_str(": ");
        message.push_str(&error.to_string());
        source = error.source();
    }
    message
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rpc_error(code: i64) -> client::Error {
        client::Error::Rpc(rpc::RpcError {
            code,
            message: "Missing Mcp-Session-Id header".into(),
            data: None,
        })
    }

    fn core(recovery: Recovery) -> fleet_core::Recovery {
        match recovery {
            Recovery::Never => fleet_core::Recovery::Never,
            Recovery::Unknown => fleet_core::Recovery::Unknown,
            Recovery::At(until) => fleet_core::Recovery::At(until.into()),
        }
    }

    #[test]
    fn errors_are_final_when_a_person_must_act() {
        use fleet_core::Recovery::{Never, Unknown};

        let cases = [
            (client::Error::SignIn, ToolsErrorKind::Other, Never),
            (
                client::Error::UnsafeToRetry,
                ToolsErrorKind::UnsafeToRetry,
                Unknown,
            ),
            (
                client::Error::Unsupported(
                    "it answered HTTP 404 Not Found without a JSON-RPC error".into(),
                ),
                ToolsErrorKind::Other,
                Never,
            ),
            (
                client::Error::Timeout(Duration::from_secs(300)),
                ToolsErrorKind::Other,
                Unknown,
            ),
            (client::Error::Ended, ToolsErrorKind::Other, Unknown),
            (rpc_error(-32600), ToolsErrorKind::Other, Never),
            (rpc_error(-32603), ToolsErrorKind::Other, Unknown),
            (
                client::Error::Send(Box::new(std::io::Error::other("connection refused"))),
                ToolsErrorKind::Other,
                Unknown,
            ),
        ];

        let errors = cases
            .iter()
            .map(|(error, ..)| tools_error("could not call echo", error))
            .collect::<Vec<_>>();

        for (error, (_, kind, recovery)) in errors.iter().zip(&cases) {
            assert_eq!(error.kind, *kind);
            assert_eq!(core(error.recovery), *recovery);
        }
        assert_eq!(
            errors[7].message,
            "could not call echo: could not send the request: connection refused",
        );
    }

    #[test]
    fn rate_limits_report_when_to_retry() {
        let unavailable = |status, retry_after: Option<&str>| client::Error::Unavailable {
            status,
            retry_after: retry_after.map(str::to_owned),
            message: String::new(),
        };
        let at = fleet_core::Recovery::At(1_030_000.into());
        let cases = [
            (unavailable(StatusCode::TOO_MANY_REQUESTS, Some("30")), at),
            (unavailable(StatusCode::SERVICE_UNAVAILABLE, Some("30")), at),
            (
                unavailable(StatusCode::BAD_GATEWAY, Some("30")),
                fleet_core::Recovery::Unknown,
            ),
            (
                unavailable(StatusCode::TOO_MANY_REQUESTS, Some("0")),
                fleet_core::Recovery::Unknown,
            ),
            (
                unavailable(StatusCode::TOO_MANY_REQUESTS, None),
                fleet_core::Recovery::Unknown,
            ),
        ];

        for (error, expected) in cases {
            assert_eq!(core(recovery(&error, || 1_000_000.into())), expected);
        }
    }
}
