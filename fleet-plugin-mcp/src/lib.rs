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
mod wasi_http;

pub(crate) use self::{
    authentication::HostCredentials,
    bindings::{
        exports::fleet::providers::tools::{
            Guest, MaxAge, ToolList, Toolkit, ToolsError, ToolsErrorKind,
        },
        fleet::providers::{
            blobs::{self, BlobsErrorKind},
            types::{AgentId, BlobId, ContentBlock, Tool, ToolContext, ToolOutput},
        },
    },
    config::Config,
};
use calling::{Attempt, Block, Output};
use serde_json::{Map, Value};
use sha2::{Digest as _, Sha256};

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

    async fn execute(
        context: ToolContext,
        is_retry: bool,
        input: String,
    ) -> Result<ToolOutput, ToolsError> {
        let config = Config::load().map_err(rejected)?;
        let attempt = if is_retry {
            Attempt::Retry {
                trust_annotations: config.trust_annotations,
            }
        } else {
            Attempt::First
        };
        let arguments =
            serde_json::from_str::<Map<String, Value>>(&input).map_err(|error| ToolsError {
                kind: ToolsErrorKind::Other,
                message: format!("invalid tool input: {error}"),
            })?;
        let output = config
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
            })?;
        store(context.agent_id, output).await
    }

    #[expect(clippy::unused_async_trait_impl, reason = "matches the WIT export")]
    async fn interrupted_output(
        _context: ToolContext,
        _input: String,
    ) -> Result<ToolOutput, ToolsError> {
        Ok(ToolOutput {
            content: vec![ContentBlock::Text(
                "The tool call was interrupted. Its effects may have already occurred.".into(),
            )],
            structured_content: None,
            is_error: true,
        })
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
                            kind: match error.kind {
                                BlobsErrorKind::Denied => ToolsErrorKind::Rejected,
                                _ => ToolsErrorKind::Other,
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
        kind: ToolsErrorKind::Rejected,
        message,
    }
}

fn tools_error(context: &str, error: &client::Error) -> ToolsError {
    ToolsError {
        kind: match error {
            client::Error::UnsafeToRetry => ToolsErrorKind::UnsafeToRetry,
            error if error.is_rejection() => ToolsErrorKind::Rejected,
            _ => ToolsErrorKind::Other,
        },
        message: format!("{context}: {}", error_chain(error)),
    }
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
    use core::time::Duration;

    fn rpc_error(code: i64) -> client::Error {
        client::Error::Rpc(rpc::RpcError {
            code,
            message: "Missing Mcp-Session-Id header".into(),
            data: None,
        })
    }

    #[test]
    fn errors_are_rejections_when_a_person_must_act() {
        let cases = [
            (client::Error::SignIn, ToolsErrorKind::Rejected),
            (client::Error::UnsafeToRetry, ToolsErrorKind::UnsafeToRetry),
            (
                client::Error::Unsupported(
                    "it answered HTTP 404 Not Found without a JSON-RPC error".into(),
                ),
                ToolsErrorKind::Rejected,
            ),
            (
                client::Error::Timeout(Duration::from_secs(300)),
                ToolsErrorKind::Other,
            ),
            (client::Error::Ended, ToolsErrorKind::Other),
            (rpc_error(-32600), ToolsErrorKind::Rejected),
            (rpc_error(-32603), ToolsErrorKind::Other),
            (
                client::Error::Send(Box::new(std::io::Error::other("connection refused"))),
                ToolsErrorKind::Other,
            ),
        ];

        let errors = cases
            .iter()
            .map(|(error, _)| tools_error("could not call echo", error))
            .collect::<Vec<_>>();

        for (error, (_, kind)) in errors.iter().zip(&cases) {
            assert_eq!(error.kind, *kind);
        }
        assert_eq!(
            errors[7].message,
            "could not call echo: could not send the request: connection refused",
        );
    }
}
