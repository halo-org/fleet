//! JSON-RPC messages of MCP revision 2026-07-28.

use core::fmt;
use serde::Deserialize;
use serde_json::{Map, Value, json};

/// The MCP revision this client speaks.
pub const PROTOCOL_VERSION: &str = "2026-07-28";
/// The identifier of the Tasks extension.
pub const TASKS: &str = "io.modelcontextprotocol/tasks";

/// The request is not valid JSON.
pub const PARSE_ERROR: i64 = -32700;
/// The request is not a valid request.
pub const INVALID_REQUEST: i64 = -32600;
/// The parameters are invalid, including an unknown tool.
pub const INVALID_PARAMS: i64 = -32602;
/// The server does not implement the method.
pub const METHOD_NOT_FOUND: i64 = -32601;
/// The headers do not match the body.
pub const HEADER_MISMATCH: i64 = -32020;
/// The request needs a client capability this client did not declare.
pub const MISSING_CAPABILITY: i64 = -32021;
/// The server does not support the protocol version.
pub const UNSUPPORTED_VERSION: i64 = -32022;

/// The answer to a request.
#[derive(Debug, PartialEq, Eq)]
pub enum Reply {
    /// The request succeeded.
    Result(Map<String, Value>),
    /// The request failed.
    Error(RpcError),
}

/// A JSON-RPC error.
#[derive(Debug, PartialEq, Eq, Deserialize)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    pub data: Option<Value>,
}

/// A message from the server, as it relates to a request.
#[derive(Debug, PartialEq, Eq)]
pub enum Message {
    /// The answer to the request.
    Reply(Reply),
    /// A notification, such as progress.
    Notification,
    /// A request from the server, which this revision does not allow.
    Request(String),
    /// A response to another request.
    Unrelated,
}

/// What a result holds.
#[derive(Debug, PartialEq, Eq)]
pub enum ResultType {
    /// The final result of the request.
    Complete,
    /// A request for input before the request can complete.
    InputRequired,
    /// A task that runs on after the response.
    Task,
}

/// A message that is not a valid JSON-RPC message.
#[derive(Debug, PartialEq, Eq)]
pub struct Malformed(pub &'static str);

/// Returns the body of a request, which declares the Tasks extension when `tasks` is set.
pub fn request(id: u64, method: &str, mut params: Map<String, Value>, tasks: bool) -> Value {
    let capabilities = if tasks {
        json!({ "extensions": { TASKS: {} } })
    } else {
        json!({})
    };
    params.insert(
        "_meta".into(),
        json!({
            "io.modelcontextprotocol/protocolVersion": PROTOCOL_VERSION,
            "io.modelcontextprotocol/clientCapabilities": capabilities,
            "io.modelcontextprotocol/clientInfo": {
                "name": env!("CARGO_PKG_NAME"),
                "title": "Fleet",
                "version": env!("CARGO_PKG_VERSION"),
            },
        }),
    );
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    })
}

/// Classifies a message received for request `id`.
///
/// An error without an ID answers the request, since the server could not read its ID.
pub fn message(message: Value, id: u64) -> Result<Message, Malformed> {
    let Value::Object(mut message) = message else {
        return Err(Malformed("a JSON-RPC message is not an object"));
    };
    if message.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Err(Malformed("a message is not JSON-RPC 2.0"));
    }
    if let Some(method) = message.remove("method") {
        let Value::String(method) = method else {
            return Err(Malformed("a JSON-RPC method is not a string"));
        };
        return Ok(if message.contains_key("id") {
            Message::Request(method)
        } else {
            Message::Notification
        });
    }
    let answers = match message.get("id") {
        Some(Value::Number(number)) => number.as_u64() == Some(id),
        None | Some(Value::Null) => message.contains_key("error"),
        Some(_) => false,
    };
    if !answers {
        return Ok(Message::Unrelated);
    }
    match (message.remove("result"), message.remove("error")) {
        (Some(Value::Object(result)), None) => Ok(Message::Reply(Reply::Result(result))),
        (None, Some(Value::Object(mut error))) => {
            let code = error.get("code").and_then(Value::as_i64);
            let message = error.remove("message");
            match (code, message) {
                (Some(code), Some(Value::String(message))) => {
                    Ok(Message::Reply(Reply::Error(RpcError {
                        code,
                        message,
                        data: error.remove("data"),
                    })))
                }
                _ => Err(Malformed("a JSON-RPC error lacks a code or message")),
            }
        }
        _ => Err(Malformed(
            "a JSON-RPC response lacks a result object or an error object",
        )),
    }
}

/// Returns what a result holds. Results without a type are complete.
pub fn result_type(result: &Map<String, Value>) -> Result<ResultType, String> {
    match result.get("resultType") {
        None => Ok(ResultType::Complete),
        Some(Value::String(result_type)) => match result_type.as_str() {
            "complete" => Ok(ResultType::Complete),
            "input_required" => Ok(ResultType::InputRequired),
            "task" => Ok(ResultType::Task),
            _ => Err(format!("the result type {result_type} is unknown")),
        },
        Some(_) => Err("the result type is not a string".into()),
    }
}

impl RpcError {
    /// Returns the protocol versions an unsupported version error lists.
    pub fn supported_versions(&self) -> Vec<&str> {
        self.data
            .as_ref()
            .and_then(|data| data.get("supported"))
            .and_then(Value::as_array)
            .map(|versions| versions.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default()
    }

    /// Returns the client capabilities a missing capability error names, with each extension
    /// named by its identifier.
    pub fn required_capabilities(&self) -> Vec<&str> {
        self.data
            .as_ref()
            .and_then(|data| data.get("requiredCapabilities"))
            .and_then(Value::as_object)
            .map(|capabilities| {
                capabilities
                    .iter()
                    .flat_map(|(name, capability)| match capability.as_object() {
                        Some(extensions) if name == "extensions" => {
                            extensions.keys().map(String::as_str).collect()
                        }
                        _ => vec![name.as_str()],
                    })
                    .collect()
            })
            .unwrap_or_default()
    }
}

impl fmt::Display for RpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({})", self.message, self.code)
    }
}

impl fmt::Display for Malformed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_carry_the_protocol_metadata() {
        let params = json!({ "name": "echo" }).as_object().unwrap().clone();

        let body = request(3, "tools/call", params.clone(), false);
        let tasks = request(3, "tools/call", params, true);

        assert_eq!(
            tasks["params"]["_meta"]["io.modelcontextprotocol/clientCapabilities"],
            json!({ "extensions": { "io.modelcontextprotocol/tasks": {} } }),
        );
        assert_eq!(
            body,
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "echo",
                    "_meta": {
                        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                        "io.modelcontextprotocol/clientCapabilities": {},
                        "io.modelcontextprotocol/clientInfo": {
                            "name": "fleet-plugin-mcp",
                            "title": "Fleet",
                            "version": "0.0.0",
                        },
                    },
                },
            }),
        );
    }

    #[test]
    fn replies_answer_their_request() {
        let result = message(
            json!({ "jsonrpc": "2.0", "id": 1, "result": { "tools": [] } }),
            1,
        );
        let errors = [
            json!({ "jsonrpc": "2.0", "id": null, "error": { "code": -32022, "message": "Unsupported", "data": { "supported": ["2025-11-25"] } } }),
            json!({ "jsonrpc": "2.0", "error": { "code": -32022, "message": "Unsupported", "data": { "supported": ["2025-11-25"] } } }),
        ];

        assert_eq!(
            result.unwrap(),
            Message::Reply(Reply::Result(
                json!({ "tools": [] }).as_object().unwrap().clone()
            )),
        );
        for error in errors {
            let Message::Reply(Reply::Error(error)) = message(error, 1).unwrap() else {
                panic!("expected an error")
            };
            assert_eq!(error.code, UNSUPPORTED_VERSION);
            assert_eq!(error.supported_versions(), ["2025-11-25"]);
        }
    }

    #[test]
    fn results_are_complete_without_a_type() {
        let cases = [
            (json!({}), Ok(ResultType::Complete)),
            (
                json!({ "resultType": "complete" }),
                Ok(ResultType::Complete),
            ),
            (
                json!({ "resultType": "input_required" }),
                Ok(ResultType::InputRequired),
            ),
            (json!({ "resultType": "task" }), Ok(ResultType::Task)),
            (
                json!({ "resultType": "later" }),
                Err("the result type later is unknown".to_owned()),
            ),
            (
                json!({ "resultType": null }),
                Err("the result type is not a string".to_owned()),
            ),
        ];

        for (result, expected) in cases {
            assert_eq!(result_type(result.as_object().unwrap()), expected);
        }
    }

    #[test]
    fn other_messages_are_classified() {
        let messages = [
            (
                json!({ "jsonrpc": "2.0", "method": "notifications/progress", "params": {} }),
                Message::Notification,
            ),
            (
                json!({ "jsonrpc": "2.0", "id": 1, "method": "roots/list" }),
                Message::Request("roots/list".into()),
            ),
            (
                json!({ "jsonrpc": "2.0", "id": 2, "result": {} }),
                Message::Unrelated,
            ),
            (
                json!({ "jsonrpc": "2.0", "id": "1", "result": {} }),
                Message::Unrelated,
            ),
        ];

        for (value, expected) in messages {
            assert_eq!(message(value, 1).unwrap(), expected);
        }
    }

    #[test]
    fn malformed_replies_are_errors() {
        let messages = [
            (json!([]), "a JSON-RPC message is not an object"),
            (
                json!({ "jsonrpc": "1.0", "id": 1, "result": {} }),
                "a message is not JSON-RPC 2.0",
            ),
            (
                json!({ "jsonrpc": "2.0", "id": 1, "result": [] }),
                "a JSON-RPC response lacks a result object or an error object",
            ),
            (
                json!({ "jsonrpc": "2.0", "id": 1, "result": {}, "error": {} }),
                "a JSON-RPC response lacks a result object or an error object",
            ),
            (
                json!({ "jsonrpc": "2.0", "id": 1, "error": { "code": "x", "message": "y" } }),
                "a JSON-RPC error lacks a code or message",
            ),
        ];

        for (message, error) in messages {
            assert_eq!(super::message(message, 1).unwrap_err(), Malformed(error));
        }
    }
}
