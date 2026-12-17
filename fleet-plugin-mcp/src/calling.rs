//! Calls tools and maps their results.

use crate::{
    Tool,
    client::{Call, Client, Error, Timer},
    headers::InvalidArgument,
    listing,
    rpc::{self, Reply, ResultType},
    tasks::Task,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use fleet_models::{Credentials, Http};
use serde::Deserialize;
use serde_json::{Map, Value};

/// The most bytes a tool result may have.
pub const MAX_SIZE: usize = 32 * 1024 * 1024;

/// The output of a tool call, with attachments still to be stored.
#[derive(Debug, PartialEq, Eq)]
pub struct Output {
    pub content: Vec<Block>,
    pub structured_content: Option<String>,
    pub is_error: bool,
}

/// What a tool call returned.
#[derive(Debug, PartialEq, Eq)]
pub enum Called {
    /// The output of the call.
    Output(Output),
    /// A task the server runs the call as.
    Task(Task),
}

/// Whether a call may have run before.
#[derive(Clone, Copy, Debug)]
pub enum Attempt {
    /// The call has not run before.
    First,
    /// The call may have run before.
    ///
    /// It runs again only for tools whose trusted annotations mark them read-only or
    /// idempotent.
    Retry { trust_annotations: bool },
}

/// A content block of an output.
#[derive(Debug, PartialEq, Eq)]
pub enum Block {
    Text(String),
    Attachment { media_type: String, data: Vec<u8> },
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CallResult {
    content: Vec<Value>,
    #[serde(default)]
    is_error: bool,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Content {
    Text {
        text: String,
    },
    Image {
        data: String,
        #[serde(rename = "mimeType")]
        mime_type: String,
    },
    Audio {
        data: String,
        #[serde(rename = "mimeType")]
        mime_type: String,
    },
    ResourceLink {
        uri: String,
        name: String,
    },
    Resource {
        resource: Resource,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Resource {
    uri: String,
    mime_type: Option<String>,
    text: Option<String>,
    blob: Option<String>,
}

impl<H, C, T> Client<H, C, T>
where
    H: Http + Sync,
    C: Credentials + Sync,
    T: Timer + Sync,
{
    /// Calls a tool, mirroring arguments into headers as its definition describes.
    ///
    /// When the server reports mismatched headers, the tools are listed again and the call is
    /// sent once more with headers from the new definition, if that definition still allows
    /// the attempt. The call declares the Tasks extension, so the server may run it as a task.
    pub async fn call_tool(
        &self,
        name: &str,
        definition: Option<&Tool>,
        arguments: &Map<String, Value>,
        attempt: Attempt,
    ) -> Result<Called, Error> {
        if !attempt.allows(definition) {
            return Err(Error::UnsafeToRetry);
        }
        let headers =
            match definition.map_or_else(|| Ok(Vec::new()), |tool| mirror(tool, arguments)) {
                Ok(headers) => headers,
                Err(error) => return Ok(Output::error(error.to_string()).into()),
            };
        let reply = match self.call(name, arguments, &headers).await? {
            Reply::Error(error) if error.code == rpc::HEADER_MISMATCH => {
                let listing = match self.list_tools().await {
                    Err(Error::Capabilities(capabilities)) => {
                        return Ok(unsupported_capabilities(&capabilities).into());
                    }
                    listing => listing?,
                };
                let Some(tool) = listing.tools.iter().find(|tool| tool.name == name) else {
                    return Ok(Output::error("The MCP server no longer lists this tool.").into());
                };
                if !attempt.allows(Some(tool)) {
                    return Err(Error::UnsafeToRetry);
                }
                let headers = match mirror(tool, arguments) {
                    Ok(headers) => headers,
                    Err(error) => return Ok(Output::error(error.to_string()).into()),
                };
                match self.call(name, arguments, &headers).await? {
                    Reply::Error(error) if error.code == rpc::HEADER_MISMATCH => {
                        return Err(Error::HeaderMismatch(error));
                    }
                    reply => reply,
                }
            }
            reply => reply,
        };
        output(reply)
    }

    async fn call(
        &self,
        name: &str,
        arguments: &Map<String, Value>,
        headers: &[(String, String)],
    ) -> Result<Reply, Error> {
        let mut params = Map::new();
        params.insert("name".into(), name.into());
        params.insert("arguments".into(), Value::Object(arguments.clone()));
        let call = Call {
            method: "tools/call",
            name: Some(name),
            params,
            headers,
            limit: MAX_SIZE,
            tasks: true,
        };
        Ok(self.send(&call).await?.reply)
    }
}

impl Output {
    /// Returns an error output the model sees.
    pub fn error(text: impl Into<String>) -> Self {
        Self {
            content: vec![Block::Text(text.into())],
            structured_content: None,
            is_error: true,
        }
    }
}

impl From<Output> for Called {
    fn from(output: Output) -> Self {
        Self::Output(output)
    }
}

impl Attempt {
    /// Returns whether the attempt may call the tool with this definition.
    fn allows(self, definition: Option<&Tool>) -> bool {
        match self {
            Self::First => true,
            Self::Retry { trust_annotations } => {
                trust_annotations
                    && definition.is_some_and(|tool| {
                        listing::hint(tool, "readOnlyHint") || listing::hint(tool, "idempotentHint")
                    })
            }
        }
    }
}

/// Returns the headers mirroring the arguments as a definition describes.
///
/// A definition whose annotations are invalid mirrors nothing.
fn mirror(
    tool: &Tool,
    arguments: &Map<String, Value>,
) -> Result<Vec<(String, String)>, InvalidArgument> {
    let mirrored = serde_json::from_str(&tool.input_schema)
        .ok()
        .and_then(|schema| crate::headers::mirrored(&schema).ok())
        .unwrap_or_default();
    crate::headers::headers(&mirrored, arguments)
}

fn output(reply: Reply) -> Result<Called, Error> {
    let result = match reply {
        Reply::Result(result) => result,
        Reply::Error(error) if error.code == rpc::INVALID_PARAMS => {
            let mut text = format!("The MCP server rejected the call: {}", error.message);
            if let Some(data) = error.data.filter(|data| !data.is_null()) {
                text.push_str("\n\nDetails: ");
                text.push_str(&data.to_string());
            }
            return Ok(Output::error(text).into());
        }
        Reply::Error(error) => {
            return match Error::protocol(error) {
                Error::Capabilities(capabilities) => {
                    Ok(unsupported_capabilities(&capabilities).into())
                }
                error => Err(error),
            };
        }
    };
    match rpc::result_type(&result).map_err(Error::Malformed)? {
        ResultType::Complete => complete(result).map(Called::Output),
        ResultType::InputRequired => Ok(Output::error(input_required(
            result.get("inputRequests").and_then(Value::as_object),
        ))
        .into()),
        ResultType::Task => serde_json::from_value(Value::Object(result))
            .map(Called::Task)
            .map_err(|error| Error::Malformed(format!("the task is invalid: {error}"))),
    }
}

pub fn supports_audio(media_type: &str) -> bool {
    matches!(media_type, "audio/wav" | "audio/mp4" | "audio/mpeg")
}

fn unsupported_capabilities(capabilities: &[String]) -> Output {
    Output::error(if capabilities.is_empty() {
        "This tool needs a client capability that Fleet does not support yet. Try another approach."
            .into()
    } else {
        format!(
            "This tool needs client capabilities that Fleet does not support yet: {}. Try another approach.",
            capabilities.join(", "),
        )
    })
}

/// Returns the output of a tool result.
pub fn complete(mut result: Map<String, Value>) -> Result<Output, Error> {
    let structured_content = result
        .remove("structuredContent")
        .map(|content| content.to_string());
    let call = serde_json::from_value::<CallResult>(Value::Object(result))
        .map_err(|error| Error::Malformed(format!("the tool result is invalid: {error}")))?;
    let mut has_text = false;
    let mut content = Vec::with_capacity(call.content.len().saturating_add(1));
    for block in call.content {
        let kind = block
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let block = serde_json::from_value::<Content>(block).map_err(|error| {
            Error::Malformed(format!(
                "a content block of type {kind} is invalid: {error}"
            ))
        })?;
        content.push(match block {
            Content::Text { text } => {
                has_text = true;
                Block::Text(text)
            }
            Content::Image { data, mime_type } => Block::Attachment {
                data: STANDARD.decode(data).map_err(|error| {
                    Error::Malformed(format!("an image is not valid base64: {error}"))
                })?,
                media_type: mime_type,
            },
            Content::Audio { data, mime_type } if supports_audio(&mime_type) => {
                Block::Attachment {
                    data: STANDARD.decode(data).map_err(|error| {
                        Error::Malformed(format!("audio is not valid base64: {error}"))
                    })?,
                    media_type: mime_type,
                }
            }
            Content::Audio { mime_type, .. } => Block::Text(format!(
                "Audio of type {mime_type} was omitted because Fleet does not support its format."
            )),
            Content::ResourceLink { uri, name } => {
                Block::Text(format!("Resource link {name}: {uri}"))
            }
            Content::Resource { resource } => match resource {
                Resource {
                    text: Some(text), ..
                } => Block::Text(text),
                Resource {
                    uri,
                    mime_type,
                    blob: Some(_),
                    ..
                } => Block::Text(format!(
                    "Resource {uri} of type {} was omitted because Fleet does not support binary resources yet.",
                    mime_type.as_deref().unwrap_or("unknown"),
                )),
                Resource { .. } => {
                    return Err(Error::Malformed(
                        "an embedded resource has neither text nor a blob".into(),
                    ));
                }
            },
        });
    }
    if let Some(structured_content) = structured_content.as_ref().filter(|_| !has_text) {
        content.push(Block::Text(structured_content.clone()));
    }
    Ok(Output {
        content,
        structured_content,
        is_error: call.is_error,
    })
}

/// Describes input requests Fleet cannot answer for the model.
pub fn input_required(requests: Option<&Map<String, Value>>) -> String {
    let requests = requests
        .map(|requests| {
            let mut needs = requests
                .values()
                .map(
                    |request| match request.get("method").and_then(Value::as_str) {
                        Some("elicitation/create") => "user input".to_owned(),
                        Some("sampling/createMessage") => "a model response".to_owned(),
                        Some("roots/list") => "the client's roots".to_owned(),
                        Some(method) => method.to_owned(),
                        None => "an unknown request".to_owned(),
                    },
                )
                .collect::<Vec<_>>();
            needs.sort();
            needs.dedup();
            needs
        })
        .unwrap_or_default();
    if requests.is_empty() {
        "This tool asked to continue in another request, which Fleet does not support yet. Try another approach.".into()
    } else {
        format!(
            "This tool asked for {}, which Fleet does not support yet. Try another approach.",
            requests.join(" and "),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        client::testing::{Script, error, json, result},
        listing::ANNOTATIONS,
    };
    use futures_util::FutureExt as _;
    use serde_json::json;

    fn arguments(arguments: &Value) -> Map<String, Value> {
        arguments.as_object().unwrap().clone()
    }

    fn call(script: &Script, definition: Option<&Tool>, input: &Value) -> Result<Output, Error> {
        retry(script, definition, input, Attempt::First)
    }

    fn retry(
        script: &Script,
        definition: Option<&Tool>,
        input: &Value,
        attempt: Attempt,
    ) -> Result<Output, Error> {
        match send(script, definition, input, attempt)? {
            Called::Output(output) => Ok(output),
            Called::Task(task) => panic!("unexpected task: {task:?}"),
        }
    }

    fn send(
        script: &Script,
        definition: Option<&Tool>,
        input: &Value,
        attempt: Attempt,
    ) -> Result<Called, Error> {
        script
            .client()
            .call_tool("regional", definition, &arguments(input), attempt)
            .now_or_never()
            .unwrap()
    }

    fn definition(schema: &Value, annotations: Option<Value>) -> Tool {
        Tool {
            name: "regional".into(),
            description: None,
            is_async: false,
            input_schema: schema.to_string(),
            output_schema: None,
            extensions: annotations
                .map_or_else(
                    || json!({}),
                    |annotations| json!({ ANNOTATIONS: annotations }),
                )
                .to_string(),
        }
    }

    fn mapped(result: &Value) -> Result<Output, Error> {
        match output(Reply::Result(arguments(result)))? {
            Called::Output(output) => Ok(output),
            Called::Task(task) => panic!("unexpected task: {task:?}"),
        }
    }

    fn text(text: &str) -> Block {
        Block::Text(text.into())
    }

    fn region_schema() -> Value {
        json!({
            "type": "object",
            "properties": { "region": { "type": "string", "x-mcp-header": "Region" } },
        })
    }

    fn region_headers(script: &Script) -> Vec<Option<String>> {
        script
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request| request.headers()["mcp-method"] == "tools/call")
            .map(|request| {
                request
                    .headers()
                    .get("mcp-param-region")
                    .map(|value| value.to_str().unwrap().to_owned())
            })
            .collect()
    }

    #[test]
    fn calls_mirror_arguments_from_the_definition() {
        let script = Script::new([
            result(1, &json!({ "content": [] })),
            result(1, &json!({ "content": [] })),
        ]);
        let definition = definition(&region_schema(), None);

        call(&script, Some(&definition), &json!({ "region": "eu" })).unwrap();
        call(&script, None, &json!({ "region": "eu" })).unwrap();

        assert_eq!(region_headers(&script), [Some("eu".to_owned()), None]);
        assert_eq!(
            script.bodies()[0]["params"]["arguments"],
            json!({ "region": "eu" })
        );
    }

    #[test]
    fn header_mismatches_list_the_tools_and_retry_once() {
        let listed = json!({ "tools": [{ "name": "regional", "inputSchema": region_schema() }] });
        let retried = Script::new([
            error(400, 1, -32020, "Missing Mcp-Param-Region"),
            result(2, &listed),
            result(
                3,
                &json!({ "content": [{ "type": "text", "text": "done" }] }),
            ),
        ]);
        let repeated = Script::new([
            error(400, 1, -32020, "Missing Mcp-Param-Region"),
            result(2, &listed),
            error(400, 3, -32020, "Missing Mcp-Param-Region"),
        ]);
        let unlisted = Script::new([
            error(400, 1, -32020, "Missing Mcp-Param-Region"),
            result(2, &json!({ "tools": [] })),
        ]);
        let input = json!({ "region": "eu" });

        let output = call(&retried, None, &input).unwrap();
        let error = call(&repeated, None, &input).unwrap_err();
        let removed = call(&unlisted, None, &input).unwrap();

        assert_eq!(output.content, [text("done")]);
        assert_eq!(region_headers(&retried), [None, Some("eu".to_owned())]);
        assert!(error.is_rejection());
        assert_eq!(
            error.to_string(),
            "the server rejected the mirrored headers again after the tools were listed again: Missing Mcp-Param-Region (-32020)",
        );
        assert_eq!(
            removed,
            Output::error("The MCP server no longer lists this tool.")
        );
    }

    #[test]
    fn invalid_mirrored_arguments_go_back_to_the_model() {
        let script = Script::new([]);
        let definition = definition(&region_schema(), None);

        let output = call(&script, Some(&definition), &json!({ "region": 1 })).unwrap();

        assert_eq!(output, Output::error("Argument region must be a string."));
        assert!(script.requests.lock().unwrap().is_empty());
    }

    #[test]
    fn content_blocks_keep_their_order() {
        let output = mapped(&json!({
            "content": [
                { "type": "text", "text": "Before" },
                { "type": "image", "data": "iVBORw==", "mimeType": "image/png" },
                { "type": "audio", "data": "AAAA", "mimeType": "audio/wav" },
                { "type": "resource_link", "uri": "file:///a.txt", "name": "a.txt", "mimeType": "text/plain" },
                { "type": "resource", "resource": { "uri": "file:///b.txt", "text": "Embedded" } },
                { "type": "resource", "resource": { "uri": "file:///c.pdf", "mimeType": "application/pdf", "blob": "AAAA" } },
                { "type": "resource", "resource": { "uri": "file:///d", "blob": "AAAA" } },
            ],
            "isError": true,
        }))
        .unwrap();

        assert_eq!(
            output,
            Output {
                content: vec![
                    text("Before"),
                    Block::Attachment {
                        media_type: "image/png".into(),
                        data: b"\x89PNG".to_vec(),
                    },
                    Block::Attachment {
                        media_type: "audio/wav".into(),
                        data: vec![0, 0, 0]
                    },
                    text("Resource link a.txt: file:///a.txt"),
                    text("Embedded"),
                    text(
                        "Resource file:///c.pdf of type application/pdf was omitted because Fleet does not support binary resources yet."
                    ),
                    text(
                        "Resource file:///d of type unknown was omitted because Fleet does not support binary resources yet."
                    ),
                ],
                structured_content: None,
                is_error: true,
            },
        );
    }

    #[test]
    fn structured_content_is_copied_into_text_without_any() {
        let cases = [
            (json!({ "content": [] }), None, vec![]),
            (
                json!({ "content": [], "structuredContent": null }),
                Some("null"),
                vec![text("null")],
            ),
            (
                json!({ "content": [], "structuredContent": 42 }),
                Some("42"),
                vec![text("42")],
            ),
            (
                json!({
                    "content": [{ "type": "resource_link", "uri": "file:///a", "name": "a" }],
                    "structuredContent": { "count": 1 },
                }),
                Some(r#"{"count":1}"#),
                vec![text("Resource link a: file:///a"), text(r#"{"count":1}"#)],
            ),
            (
                json!({
                    "content": [{ "type": "text", "text": "One issue" }],
                    "structuredContent": { "count": 1 },
                }),
                Some(r#"{"count":1}"#),
                vec![text("One issue")],
            ),
        ];

        for (result, structured_content, content) in cases {
            let output = mapped(&result).unwrap();
            assert_eq!(output.structured_content.as_deref(), structured_content);
            assert_eq!(output.content, content);
            assert!(!output.is_error);
        }
    }

    #[test]
    fn unsupported_requests_go_back_to_the_model() {
        let cases = [
            (
                Reply::Error(rpc::RpcError {
                    code: rpc::INVALID_PARAMS,
                    message: "Unknown tool: regional".into(),
                    data: None,
                }),
                "The MCP server rejected the call: Unknown tool: regional",
            ),
            (
                Reply::Error(rpc::RpcError {
                    code: rpc::INVALID_PARAMS,
                    message: "Invalid params".into(),
                    data: Some(json!({ "errors": [{ "path": "", "message": "missing message" }] })),
                }),
                "The MCP server rejected the call: Invalid params\n\nDetails: {\"errors\":[{\"message\":\"missing message\",\"path\":\"\"}]}",
            ),
            (
                Reply::Error(rpc::RpcError {
                    code: rpc::MISSING_CAPABILITY,
                    message: "Missing capability".into(),
                    data: Some(
                        json!({ "requiredCapabilities": { "sampling": {}, "elicitation": {} } }),
                    ),
                }),
                "This tool needs client capabilities that Fleet does not support yet: elicitation, sampling. Try another approach.",
            ),
            (
                Reply::Error(rpc::RpcError {
                    code: rpc::MISSING_CAPABILITY,
                    message: "Missing capability".into(),
                    data: Some(json!({
                        "requiredCapabilities": {
                            "roots": {},
                            "extensions": { "com.example/approvals": {} },
                        },
                    })),
                }),
                "This tool needs client capabilities that Fleet does not support yet: com.example/approvals, roots. Try another approach.",
            ),
            (
                Reply::Result(arguments(&json!({
                    "resultType": "input_required",
                    "inputRequests": {
                        "a": { "method": "elicitation/create", "params": {} },
                        "b": { "method": "roots/list" },
                    },
                    "requestState": "state",
                }))),
                "This tool asked for the client's roots and user input, which Fleet does not support yet. Try another approach.",
            ),
            (
                Reply::Result(arguments(
                    &json!({ "resultType": "input_required", "requestState": "state" }),
                )),
                "This tool asked to continue in another request, which Fleet does not support yet. Try another approach.",
            ),
        ];

        for (reply, message) in cases {
            assert_eq!(output(reply).unwrap(), Output::error(message).into());
        }
    }

    #[test]
    fn calls_declare_tasks_and_may_return_one() {
        let task = json!({
            "resultType": "task",
            "taskId": "786f",
            "status": "working",
            "statusMessage": "Queued.",
            "createdAt": "2026-11-25T10:30:00Z",
            "lastUpdatedAt": "2026-11-25T10:30:00Z",
            "ttlMs": null,
            "pollIntervalMs": 2000,
        });
        let script = Script::new([result(1, &task)]);

        let started = send(&script, None, &json!({}), Attempt::First).unwrap();

        assert_eq!(
            started,
            Called::Task(Task {
                id: "786f".into(),
                status_message: Some("Queued.".into()),
                poll_interval_ms: Some(2000),
            }),
        );
        assert_eq!(
            script.bodies()[0]["params"]["_meta"]["io.modelcontextprotocol/clientCapabilities"],
            json!({ "extensions": { "io.modelcontextprotocol/tasks": {} } }),
        );
    }

    #[test]
    fn other_failures_are_errors() {
        let cases = [
            (
                Reply::Error(rpc::RpcError {
                    code: rpc::UNSUPPORTED_VERSION,
                    message: "Unsupported protocol version".into(),
                    data: Some(json!({ "supported": ["2025-11-25"], "requested": "2026-07-28" })),
                }),
                true,
                "the server does not support MCP 2026-07-28 at this URL: it supports 2025-11-25",
            ),
            (
                Reply::Error(rpc::RpcError {
                    code: rpc::METHOD_NOT_FOUND,
                    message: "Method not found".into(),
                    data: None,
                }),
                true,
                "the server does not support MCP 2026-07-28 at this URL: Method not found (-32601)",
            ),
            (
                Reply::Error(rpc::RpcError {
                    code: -32603,
                    message: "Internal error".into(),
                    data: None,
                }),
                false,
                "the server answered with an error: Internal error (-32603)",
            ),
            (
                Reply::Result(arguments(&json!({ "resultType": "later", "content": [] }))),
                false,
                "the server sent an invalid response: the result type later is unknown",
            ),
            (
                Reply::Result(arguments(&json!({ "content": [{ "type": "text" }] }))),
                false,
                "the server sent an invalid response: a content block of type text is invalid: missing field `text`",
            ),
            (
                Reply::Result(arguments(
                    &json!({ "content": [{ "type": "image", "data": "!", "mimeType": "image/png" }] }),
                )),
                false,
                "the server sent an invalid response: an image is not valid base64: Invalid symbol 33, offset 0.",
            ),
            (
                Reply::Result(arguments(
                    &json!({ "content": [{ "type": "audio", "mimeType": "audio/wav" }] }),
                )),
                false,
                "the server sent an invalid response: a content block of type audio is invalid: missing field `data`",
            ),
            (
                Reply::Result(arguments(
                    &json!({ "content": [{ "type": "video", "uri": "file:///a.mp4" }] }),
                )),
                false,
                "the server sent an invalid response: a content block of type video is invalid: unknown variant `video`, expected one of `text`, `image`, `audio`, `resource_link`, `resource`",
            ),
            (
                Reply::Result(arguments(&json!({ "structuredContent": {} }))),
                false,
                "the server sent an invalid response: the tool result is invalid: missing field `content`",
            ),
            (
                Reply::Result(arguments(
                    &json!({ "resultType": "task", "status": "working" }),
                )),
                false,
                "the server sent an invalid response: the task is invalid: missing field `taskId`",
            ),
        ];

        for (reply, rejection, message) in cases {
            let error = output(reply).unwrap_err();
            assert_eq!(error.to_string(), message);
            assert_eq!(error.is_rejection(), rejection, "{message}");
        }
    }

    #[test]
    fn retries_need_trusted_annotations_of_safe_tools() {
        let read_only = definition(&json!({}), Some(json!({ "readOnlyHint": true })));
        let idempotent = definition(
            &json!({}),
            Some(json!({ "idempotentHint": true, "destructiveHint": true })),
        );
        let destructive = definition(&json!({}), Some(json!({ "readOnlyHint": false })));
        let unannotated = definition(&json!({}), None);
        let trusted = Attempt::Retry {
            trust_annotations: true,
        };
        let untrusted = Attempt::Retry {
            trust_annotations: false,
        };
        let cases = [
            (Attempt::First, None, true),
            (trusted, Some(&read_only), true),
            (trusted, Some(&idempotent), true),
            (trusted, Some(&destructive), false),
            (trusted, Some(&unannotated), false),
            (trusted, None, false),
            (untrusted, Some(&read_only), false),
            (untrusted, Some(&idempotent), false),
        ];

        for (attempt, definition, allowed) in cases {
            assert_eq!(attempt.allows(definition), allowed, "{attempt:?}");
        }
    }

    #[test]
    fn retries_follow_the_definition_listed_after_a_header_mismatch() {
        let listed = json!({
            "tools": [{
                "name": "regional",
                "inputSchema": { "type": "object" },
                "annotations": { "readOnlyHint": false },
            }],
        });
        let missing_capability = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "error": {
                "code": -32021,
                "message": "Missing capability",
                "data": { "requiredCapabilities": { "roots": {} } },
            },
        });
        let mismatch = || error(400, 1, -32020, "Missing Mcp-Param-Region");
        let changed = Script::new([mismatch(), result(2, &listed)]);
        let unlistable = Script::new([mismatch(), json(400, &missing_capability)]);
        let read_only = definition(&json!({}), Some(json!({ "readOnlyHint": true })));
        let trusted = Attempt::Retry {
            trust_annotations: true,
        };

        let error = retry(&changed, Some(&read_only), &json!({}), trusted).unwrap_err();
        let output = retry(&unlistable, Some(&read_only), &json!({}), trusted).unwrap();

        assert!(matches!(error, Error::UnsafeToRetry), "{error:?}");
        assert_eq!(changed.requests.lock().unwrap().len(), 2);
        assert_eq!(
            output,
            Output::error(
                "This tool needs client capabilities that Fleet does not support yet: roots. Try another approach."
            ),
        );
    }
}
