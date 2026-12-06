//! Lists a server's tools as Fleet tools.

use crate::{
    Tool,
    client::{Call, Client, Error, Timer},
    rpc::{self, Reply, ResultType},
};
use fleet_models::{Credentials, Http};
use serde::Deserialize;
use serde_json::{Map, Value};
use std::collections::BTreeSet;

/// The most pages a tool list may have.
pub const MAX_PAGES: usize = 100;
/// The most bytes the pages of a tool list may have together.
pub const MAX_SIZE: usize = 8 * 1024 * 1024;
/// The longest time a list is reused for, in milliseconds.
const MAX_AGE_LIMIT_MS: u64 = 24 * 60 * 60 * 1000;
/// The extension holding a tool's annotations as the server gave them.
pub const ANNOTATIONS: &str = "mcp.annotations";

/// Every page of a tool list.
#[derive(Debug)]
pub struct Listing {
    /// The valid tools, each named once.
    pub tools: Vec<Tool>,
    /// The shortest positive lifetime a page gave, in milliseconds.
    pub ttl_ms: Option<u64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct McpTool {
    name: String,
    title: Option<String>,
    description: Option<String>,
    input_schema: Map<String, Value>,
    output_schema: Option<Map<String, Value>>,
    annotations: Option<Map<String, Value>>,
}

impl<H, C, T> Client<H, C, T>
where
    H: Http + Sync,
    C: Credentials + Sync,
    T: Timer + Sync,
{
    /// Fetches every page of the tool list.
    ///
    /// The pages of a list are fetched with one credential, since the server may list other
    /// tools for another. When the credential changes between pages, as after a renewal,
    /// listing starts over within the same limits.
    pub async fn list_tools(&self) -> Result<Listing, Error> {
        let mut tools = Vec::new();
        let mut ttl_ms = None;
        let mut cursor = None;
        let mut authorization = None;
        let mut size = 0_usize;
        for _ in 0..MAX_PAGES {
            let mut params = Map::new();
            let first = cursor.is_none();
            if let Some(cursor) = cursor.take() {
                params.insert("cursor".into(), Value::String(cursor));
            }
            let call = Call {
                method: "tools/list",
                name: None,
                params,
                headers: &[],
                limit: MAX_SIZE.saturating_sub(size),
                tasks: false,
            };
            let received = self.send(&call).await.map_err(|error| match error {
                Error::TooLarge(_) => Error::ListTooLarge(MAX_SIZE),
                error => error,
            })?;
            size = size.saturating_add(received.size);
            if !first && authorization.as_ref() != Some(&received.authorization) {
                tools.clear();
                ttl_ms = None;
                continue;
            }
            authorization = Some(received.authorization);
            let page = page(received.reply)?;
            tools.extend(page.tools);
            ttl_ms = ttl_ms.into_iter().chain(page.ttl_ms).min();
            cursor = page.next_cursor;
            if cursor.is_none() {
                return Ok(Listing {
                    tools: definitions(tools),
                    ttl_ms,
                });
            }
        }
        Err(Error::TooManyPages(MAX_PAGES))
    }
}

/// Returns how long a list may be reused, in milliseconds.
///
/// The server's lifetime is used up to a day, and otherwise the default.
pub fn max_age_ms(ttl_ms: Option<u64>, default_seconds: u64) -> u64 {
    ttl_ms.map_or_else(
        || default_seconds.saturating_mul(1000),
        |ttl_ms| ttl_ms.min(MAX_AGE_LIMIT_MS),
    )
}

/// Returns whether the server's annotations of a tool set a hint to true.
pub fn hint(tool: &Tool, name: &str) -> bool {
    serde_json::from_str::<Value>(&tool.extensions).is_ok_and(|extensions| {
        extensions
            .get(ANNOTATIONS)
            .and_then(|annotations| annotations.get(name))
            == Some(&Value::Bool(true))
    })
}

struct Page {
    tools: Vec<Value>,
    next_cursor: Option<String>,
    ttl_ms: Option<u64>,
}

fn page(reply: Reply) -> Result<Page, Error> {
    let mut result = match reply {
        Reply::Result(result) => result,
        Reply::Error(error) => return Err(Error::protocol(error)),
    };
    match rpc::result_type(&result).map_err(Error::Malformed)? {
        ResultType::Complete => {}
        ResultType::InputRequired | ResultType::Task => {
            return Err(Error::Malformed(
                "the tool list is not a complete result".into(),
            ));
        }
    }
    let Some(Value::Array(tools)) = result.remove("tools") else {
        return Err(Error::Malformed("the tool list has no tools array".into()));
    };
    let next_cursor = match result.remove("nextCursor") {
        None | Some(Value::Null) => None,
        Some(Value::String(cursor)) => Some(cursor),
        Some(_) => {
            return Err(Error::Malformed(
                "the tool list cursor is not a string".into(),
            ));
        }
    };
    Ok(Page {
        tools,
        next_cursor,
        ttl_ms: result
            .get("ttlMs")
            .and_then(Value::as_u64)
            .filter(|&ttl_ms| ttl_ms > 0),
    })
}

/// Converts the tools, leaving out invalid tools and those named by an earlier tool.
fn definitions(tools: Vec<Value>) -> Vec<Tool> {
    let mut names = BTreeSet::new();
    tools
        .into_iter()
        .filter_map(tool)
        .filter(|tool| names.insert(tool.name.clone()))
        .collect()
}

/// Converts a tool, or returns none when it is invalid.
///
/// A tool is invalid when its name is missing or empty, its input schema is not of type
/// `object`, a field has the wrong type or its header annotations are invalid.
fn tool(definition: Value) -> Option<Tool> {
    let tool = serde_json::from_value::<McpTool>(definition).ok()?;
    if tool.name.is_empty()
        || tool.input_schema.get("type").and_then(Value::as_str) != Some("object")
    {
        return None;
    }
    let input_schema = Value::Object(tool.input_schema);
    crate::headers::mirrored(&input_schema).ok()?;
    let title = tool.title.or_else(|| {
        tool.annotations
            .as_ref()
            .and_then(|annotations| annotations.get("title"))
            .and_then(Value::as_str)
            .map(str::to_owned)
    });
    let mut extensions = Map::new();
    if let Some(title) = &title {
        extensions.insert("fleet.title".into(), title.clone().into());
    }
    if let Some(annotations) = tool.annotations {
        extensions.insert(ANNOTATIONS.into(), Value::Object(annotations));
    }
    Some(Tool {
        name: tool.name,
        description: tool.description.or(title),
        is_async: false,
        input_schema: input_schema.to_string(),
        output_schema: tool
            .output_schema
            .map(|schema| Value::Object(schema).to_string()),
        extensions: Value::Object(extensions).to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::testing::{Script, error, json, result};
    use futures_util::FutureExt as _;
    use serde_json::json;

    fn list(script: &Script) -> Result<Listing, Error> {
        script.client().list_tools().now_or_never().unwrap()
    }

    fn names(listing: &Listing) -> Vec<&str> {
        listing
            .tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect()
    }

    fn tool(name: &str) -> Value {
        json!({ "name": name, "inputSchema": { "type": "object" } })
    }

    #[test]
    fn every_page_is_listed() {
        let script = Script::new([
            result(
                1,
                &json!({ "tools": [tool("a")], "nextCursor": "", "ttlMs": 60_000 }),
            ),
            result(
                2,
                &json!({ "tools": [tool("b")], "nextCursor": "2", "ttlMs": 30_000 }),
            ),
            result(
                3,
                &json!({ "resultType": "complete", "tools": [tool("c")], "nextCursor": null, "ttlMs": 90_000 }),
            ),
        ]);

        let listing = list(&script).unwrap();

        assert_eq!(names(&listing), ["a", "b", "c"]);
        assert_eq!(listing.ttl_ms, Some(30_000));
        let cursors = script
            .bodies()
            .iter()
            .map(|body| body["params"].get("cursor").cloned())
            .collect::<Vec<_>>();
        assert_eq!(cursors, [None, Some(json!("")), Some(json!("2"))]);
    }

    #[test]
    fn lists_are_limited_in_pages_and_size() {
        let pages = Script::new(
            (1..=101).map(|id| result(id, &json!({ "tools": [], "nextCursor": "next" }))),
        );
        let large =
            json!({ "tools": [], "nextCursor": "next", "padding": "a".repeat(5 * 1024 * 1024) });
        let size = Script::new([result(1, &large), result(2, &large)]);

        let pages = list(&pages).unwrap_err();
        let size = list(&size).unwrap_err();

        assert_eq!(pages.to_string(), "the tool list has more than 100 pages");
        assert_eq!(size.to_string(), "the tool list exceeds 8388608 bytes");
        assert!(pages.is_rejection() && size.is_rejection());
    }

    #[test]
    fn listing_fails_on_protocol_errors() {
        let unsupported = Script::new([error(404, 1, -32601, "Method not found")]);
        let malformed = Script::new([result(1, &json!({ "tools": {} }))]);

        let unsupported = list(&unsupported).unwrap_err();
        let malformed = list(&malformed).unwrap_err();

        assert_eq!(
            unsupported.to_string(),
            "the server does not support MCP 2026-07-28 at this URL: Method not found (-32601)",
        );
        assert_eq!(
            malformed.to_string(),
            "the server sent an invalid response: the tool list has no tools array",
        );
    }

    #[test]
    fn tools_keep_their_definitions() {
        let schema = json!({
            "type": "object",
            "properties": { "region": { "type": "string", "x-mcp-header": "Region" } },
        });
        let script = Script::new([result(
            1,
            &json!({
                "tools": [
                    {
                        "name": "create_issue",
                        "title": "Create issue",
                        "description": "Creates an issue.",
                        "inputSchema": schema,
                        "outputSchema": { "type": "object" },
                        "annotations": { "title": "Annotated", "readOnlyHint": false },
                        "icons": [],
                        "_meta": {},
                    },
                    { "name": "titled", "annotations": { "title": "Annotated" }, "inputSchema": { "type": "object" } },
                    tool("plain"),
                ],
                "ttlMs": 0,
            }),
        )]);

        let listing = list(&script).unwrap();

        let tools = listing
            .tools
            .iter()
            .map(|tool| {
                json!({
                    "name": tool.name,
                    "description": tool.description,
                    "is_async": tool.is_async,
                    "input_schema": serde_json::from_str::<Value>(&tool.input_schema).unwrap(),
                    "output_schema": tool.output_schema.as_deref().map(|schema| serde_json::from_str::<Value>(schema).unwrap()),
                    "extensions": serde_json::from_str::<Value>(&tool.extensions).unwrap(),
                })
            })
            .collect::<Vec<_>>();
        assert_eq!(
            tools,
            [
                json!({
                    "name": "create_issue",
                    "description": "Creates an issue.",
                    "is_async": false,
                    "input_schema": schema,
                    "output_schema": { "type": "object" },
                    "extensions": {
                        "fleet.title": "Create issue",
                        "mcp.annotations": { "title": "Annotated", "readOnlyHint": false },
                    },
                }),
                json!({
                    "name": "titled",
                    "description": "Annotated",
                    "is_async": false,
                    "input_schema": { "type": "object" },
                    "output_schema": null,
                    "extensions": {
                        "fleet.title": "Annotated",
                        "mcp.annotations": { "title": "Annotated" },
                    },
                }),
                json!({
                    "name": "plain",
                    "description": null,
                    "is_async": false,
                    "input_schema": { "type": "object" },
                    "output_schema": null,
                    "extensions": {},
                }),
            ],
        );
        assert_eq!(listing.ttl_ms, None);
    }

    #[test]
    fn invalid_and_repeated_tools_are_left_out() {
        let script = Script::new([result(
            1,
            &json!({
                "tools": [
                    { "inputSchema": { "type": "object" } },
                    { "name": 1, "inputSchema": { "type": "object" } },
                    { "name": "", "inputSchema": { "type": "object" } },
                    { "name": "unschematic" },
                    { "name": "listed", "inputSchema": { "type": "array" } },
                    { "name": "titled", "title": 1, "inputSchema": { "type": "object" } },
                    {
                        "name": "header",
                        "inputSchema": {
                            "type": "object",
                            "properties": { "a": { "type": "number", "x-mcp-header": "A" } },
                        },
                    },
                    tool("twice"),
                    { "name": "twice", "inputSchema": { "type": "object", "properties": {} } },
                    { "name": "valid", "inputSchema": { "type": "array" } },
                    tool("valid"),
                ],
            }),
        )]);

        let listing = list(&script).unwrap();

        assert_eq!(names(&listing), ["twice", "valid"]);
        assert_eq!(listing.tools[0].input_schema, r#"{"type":"object"}"#);
    }

    #[test]
    fn lists_start_over_when_the_credential_changes() {
        let unauthorized = http::Response::builder()
            .status(401)
            .body(Vec::new())
            .unwrap();
        let mut script = Script::new([
            result(1, &json!({ "tools": [tool("old")], "nextCursor": "2" })),
            unauthorized,
            result(3, &json!({ "tools": [tool("other")] })),
            result(4, &json!({ "tools": [tool("a")], "nextCursor": "2" })),
            result(5, &json!({ "tools": [tool("b")] })),
        ]);
        script.renew = true;

        let listing = list(&script).unwrap();

        assert_eq!(names(&listing), ["a", "b"]);
        let cursors = script
            .bodies()
            .iter()
            .map(|body| body["params"].get("cursor").cloned())
            .collect::<Vec<_>>();
        assert_eq!(
            cursors,
            [
                None,
                Some(json!("2")),
                Some(json!("2")),
                None,
                Some(json!("2"))
            ],
        );
    }

    #[test]
    fn lists_are_reused_for_the_shortest_positive_lifetime_or_the_default() {
        let cases = [
            (Some(60_000), 60_000),
            (None, 900_000),
            (Some(u64::MAX), 86_400_000),
        ];

        for (ttl_ms, max_age_ms) in cases {
            assert_eq!(super::max_age_ms(ttl_ms, 900), max_age_ms);
        }
        let mixed = Script::new([
            result(1, &json!({ "tools": [], "nextCursor": "1", "ttlMs": 5000 })),
            result(2, &json!({ "tools": [], "nextCursor": "2", "ttlMs": 0 })),
            result(3, &json!({ "tools": [], "nextCursor": "3" })),
            result(4, &json!({ "tools": [], "ttlMs": -1 })),
        ]);
        let missing = Script::new([json(
            200,
            &json!({ "jsonrpc": "2.0", "id": 1, "result": { "tools": [], "ttlMs": 0 } }),
        )]);
        assert_eq!(list(&mixed).unwrap().ttl_ms, Some(5000));
        assert_eq!(list(&missing).unwrap().ttl_ms, None);
    }
}
