//! Runs the MCP plugin against a local MCP server.

#![cfg(test)]
#![expect(
    clippy::significant_drop_tightening,
    reason = "the registry and its providers remain available through the assertions"
)]

mod common;

use core::{
    convert::Infallible,
    future,
    pin::pin,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};
use fleet_core::{
    Agent, ClientStore as _, Configured, ConfiguredTool, ContentBlock, JsonObject, ToolCallId,
    ToolContext, ToolEvent, ToolOutput, Tools,
};
use fleet_kit::{
    Blobs as _, Credential, Credentials, Revision, ToolCalls, ToolCallsErrorKind, ToolCallsState,
};
use fleet_store::Store;
use fleet_wasm::{
    Wasm, WasmBlobs, WasmCapabilities, WasmCredentials, WasmError, WasmRegistry, WasmToolCalls,
};
use futures_util::{
    Stream, StreamExt as _,
    future::{Either, lazy, select},
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fmt,
    io::{BufRead as _, BufReader, Read as _, Write as _},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, Mutex, OnceLock},
    thread::JoinHandle,
};
use tokio::sync::Notify;

const CHALLENGE: &str =
    r#"Bearer resource_metadata="http://127.0.0.1/.well-known/oauth-protected-resource""#;
const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";

/// Loads the plugin from `FLEET_TEST_WASM`, or builds it if that is unset.
fn module() -> &'static [u8] {
    static BYTES: OnceLock<Vec<u8>> = OnceLock::new();
    BYTES.get_or_init(|| {
        let directory = std::env::var_os("FLEET_TEST_WASM").map_or_else(build, PathBuf::from);
        std::fs::read(directory.join("fleet_plugin_mcp.wasm")).unwrap()
    })
}

fn build() -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let target = root.join("target/mcp-fixture");
    let output = Command::new(env!("CARGO"))
        .current_dir(root)
        .args([
            "build",
            "--offline",
            "--locked",
            "-p",
            "fleet-plugin-mcp",
            "--target",
            "wasm32-unknown-unknown",
            "--config",
            "profile.dev.opt-level=1",
        ])
        .arg("--target-dir")
        .arg(&target)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    target.join("wasm32-unknown-unknown/debug")
}

/// A request the server received.
struct Received {
    headers: BTreeMap<String, String>,
    body: Value,
}

struct Response {
    status: u16,
    headers: Vec<(&'static str, String)>,
    body: Vec<String>,
}

/// An MCP server on a local port that records its requests.
#[derive(Clone, Default)]
struct Server {
    received: Arc<Mutex<Vec<Received>>>,
    lists: Arc<Mutex<u32>>,
    /// Notified when the `stall` tool has started its event stream.
    stalled: Arc<Notify>,
    /// Notified when the client has closed that stream.
    closed: Arc<Notify>,
}

/// A running server.
struct Serving {
    url: String,
    stop: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

/// Credentials whose stale token is renewed once the server rejects it.
#[derive(Clone, Default)]
struct Renewing(Arc<Mutex<Vec<Rejection>>>);

/// The token and challenge of a rejected request.
type Rejection = (Option<String>, Option<String>);

/// Tool call access, which records the task handles it binds and refuses handle `taken`. Calls
/// must not read the state.
#[derive(Clone, Default)]
struct Handles(Arc<Mutex<Vec<String>>>);

/// An error of tool call access.
#[derive(Debug)]
struct Refused(ToolCallsErrorKind);

impl Server {
    /// Starts serving connections one at a time.
    fn start(&self) -> Serving {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let server = self.clone();
        let thread = std::thread::spawn(move || {
            for stream in listener.incoming() {
                if stopped.load(Ordering::Relaxed) {
                    break;
                }
                server.serve(stream.unwrap());
            }
        });
        Serving { url, stop, thread }
    }

    fn serve(&self, stream: TcpStream) {
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert_eq!(line, "POST /mcp HTTP/1.1\r\n");
        let mut headers = BTreeMap::new();
        loop {
            line.clear();
            reader.read_line(&mut line).unwrap();
            let Some((name, value)) = line.trim_end().split_once(':') else {
                break;
            };
            headers.insert(name.to_ascii_lowercase(), value.trim().to_owned());
        }
        let mut body = vec![0; headers["content-length"].parse().unwrap()];
        reader.read_exact(&mut body).unwrap();
        let received = Received {
            headers,
            body: serde_json::from_slice(&body).unwrap(),
        };
        let response = self.respond(&received);
        self.received.lock().unwrap().push(received);

        let mut stream = stream;
        write!(
            stream,
            "HTTP/1.1 {} Status\r\nconnection: close\r\n",
            response.status
        )
        .unwrap();
        for (name, value) in &response.headers {
            write!(stream, "{name}: {value}\r\n").unwrap();
        }
        stream.write_all(b"\r\n").unwrap();
        for chunk in response.body {
            stream.write_all(chunk.as_bytes()).unwrap();
            stream.flush().unwrap();
        }
        if self.received.lock().unwrap().last().unwrap().body["params"]["name"] == "stall" {
            self.stalled.notify_one();
            while reader.read(&mut [0; 64]).unwrap_or_default() > 0 {}
            self.closed.notify_one();
        }
    }

    fn respond(&self, received: &Received) -> Response {
        if received.headers.get("authorization").map(String::as_str) != Some("Bearer fresh") {
            return Response {
                status: 401,
                headers: vec![("www-authenticate", CHALLENGE.into())],
                body: Vec::new(),
            };
        }
        let id = &received.body["id"];
        let params = &received.body["params"];
        let method = received.body["method"].as_str().unwrap();
        assert_eq!(received.headers["mcp-method"], method);
        assert_eq!(received.headers["mcp-protocol-version"], "2026-07-28");
        assert_eq!(
            params["_meta"]["io.modelcontextprotocol/protocolVersion"],
            "2026-07-28"
        );
        let tasks = params["_meta"]["io.modelcontextprotocol/clientCapabilities"]["extensions"]
            .get("io.modelcontextprotocol/tasks")
            .is_some();
        assert_eq!(tasks, method != "tools/list");
        if let Some(task) = params.get("taskId").and_then(Value::as_str) {
            assert_eq!(received.headers["mcp-name"], task);
            return self.task(id, method, task);
        }
        if method == "tools/list" {
            let first = params.get("cursor").is_none();
            let mut lists = self.lists.lock().unwrap();
            if first {
                *lists = lists.saturating_add(1);
            }
            return json(id, &tools(first, *lists > 1));
        }
        let name = params["name"].as_str().unwrap();
        assert_eq!(received.headers["mcp-name"], name);
        let arguments = &params["arguments"];
        let text = |text: String| json!({ "content": [{ "type": "text", "text": text }] });
        let mirrored = |header: &str, argument: &str| {
            if received.headers.get(header)
                == arguments[argument].as_str().map(str::to_owned).as_ref()
            {
                json(id, &text(format!("{argument} {}", arguments[argument])))
            } else {
                error(
                    400,
                    id,
                    -32020,
                    &format!("{header} does not match {argument}"),
                )
            }
        };
        match name {
            "echo" => json(id, &text(format!("echo {}", arguments["message"]))),
            "stream" => Response {
                status: 200,
                headers: vec![("content-type", "text/event-stream".into())],
                body: vec![
                    ": keep-alive\n\n".into(),
                    "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{\"progress\":1}}\n\n".into(),
                    format!("data: {{\"jsonrpc\":\"2.0\",\"id\":{id},\n"),
                    "data: \"result\":{\"content\":[{\"type\":\"text\",\"text\":\"streamed\"}]}}\n\n".into(),
                ],
            },
            "regional" => mirrored("mcp-param-region", "region"),
            "relocated" => mirrored("mcp-param-zone", "zone"),
            "stall" => Response {
                status: 200,
                headers: vec![("content-type", "text/event-stream".into())],
                body: vec![": keep-alive\n\n".into()],
            },
            "slow" => {
                let mut task = task(arguments["task"].as_str().unwrap(), "working");
                task["resultType"] = "task".into();
                task["statusMessage"] = "Queued.".into();
                json(id, &task)
            }
            "image" => json(
                id,
                &json!({
                    "content": [
                        { "type": "image", "data": PNG, "mimeType": "image/png" },
                        { "type": "image", "data": PNG, "mimeType": "application/octet-stream" },
                    ],
                }),
            ),
            _ => error(400, id, -32602, &format!("Unknown tool: {name}")),
        }
    }

    /// Answers a request for a task. Task `gone` is unknown, and others complete when polled again.
    fn task(&self, id: &Value, method: &str, task_id: &str) -> Response {
        let polls = self
            .requests()
            .into_iter()
            .filter(|request| *request == ("tasks/get".into(), task_id.into()))
            .count();
        match (method, task_id) {
            ("tasks/cancel", _) => json(id, &json!({})),
            (_, "gone") => error(400, id, -32602, "Task not found"),
            _ if polls == 0 => json(id, &task(task_id, "working")),
            _ => {
                let mut task = task(task_id, "completed");
                task["result"] = json!({ "content": [{ "type": "text", "text": format!("finished {task_id}") }] });
                json(id, &task)
            }
        }
    }

    /// Returns the method and `Mcp-Name` header of each accepted request other than listing.
    fn requests(&self) -> Vec<(String, String)> {
        self.received
            .lock()
            .unwrap()
            .iter()
            .filter(|received| {
                received.headers.get("authorization").map(String::as_str) == Some("Bearer fresh")
                    && received.body["method"] != "tools/list"
            })
            .map(|received| {
                (
                    received.body["method"].as_str().unwrap().into(),
                    received.headers["mcp-name"].clone(),
                )
            })
            .collect()
    }

    /// Returns the values of a header in calls, in order.
    fn mirrored(&self, header: &str) -> Vec<Option<String>> {
        self.received
            .lock()
            .unwrap()
            .iter()
            .filter(|received| received.body["method"] == "tools/call")
            .map(|received| received.headers.get(header).cloned())
            .collect()
    }
}

impl Serving {
    /// Stops serving, failing if the server failed.
    fn stop(self) {
        self.stop.store(true, Ordering::Relaxed);
        drop(TcpStream::connect(
            self.url
                .trim_start_matches("http://")
                .trim_end_matches("/mcp"),
        ));
        self.thread.join().unwrap();
    }
}

impl Credentials for Renewing {
    type Error = Infallible;

    fn get(
        &self,
        name: &str,
    ) -> impl Future<Output = Result<Option<Credential>, Self::Error>> + Send {
        assert_eq!(name, "server");
        let token = if self.0.lock().unwrap().is_empty() {
            "stale"
        } else {
            "fresh"
        };
        future::ready(Ok(Some(Credential::OAuth {
            access_token: token.into(),
            id_token: None,
        })))
    }

    fn reject(
        &self,
        name: &str,
        token: Option<&str>,
        challenge: Option<&str>,
    ) -> impl Future<Output = Result<bool, Self::Error>> + Send {
        assert_eq!(name, "server");
        let mut rejected = self.0.lock().unwrap();
        rejected.push((token.map(Into::into), challenge.map(Into::into)));
        future::ready(Ok(rejected.len() == 1))
    }
}

impl Handles {
    /// Returns access for every call.
    fn tool_calls(&self) -> WasmToolCalls {
        let handles = self.clone();
        WasmToolCalls::new(move |_, _| handles.clone())
    }
}

impl ToolCalls for Handles {
    type Error = Refused;

    fn set_turn_end(
        &self,
        _: &str,
        _: &str,
        _: bool,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send {
        self.finish_turn()
    }
    fn request_turn_end(
        &self,
        _: &str,
    ) -> impl Future<Output = Result<String, Self::Error>> + Send {
        future::ready(Err(Refused(ToolCallsErrorKind::Other)))
    }
    fn withdraw_turn_end(&self, _: &str) -> impl Future<Output = Result<(), Self::Error>> + Send {
        self.finish_turn()
    }

    fn finish_turn(&self) -> impl Future<Output = Result<(), Self::Error>> + Send {
        future::ready(Err(Refused(ToolCallsErrorKind::Other)))
    }

    fn bind(&self, task_handle: &str) -> impl Future<Output = Result<(), Self::Error>> + Send {
        if task_handle == "taken" {
            return future::ready(Err(Refused(ToolCallsErrorKind::HandleInUse)));
        }
        self.0.lock().unwrap().push(task_handle.into());
        future::ready(Ok(()))
    }

    fn state(
        &self,
        _: Option<Revision>,
        _: &[String],
    ) -> impl Future<Output = Result<ToolCallsState, Self::Error>> + Send {
        lazy(|_| -> Result<ToolCallsState, Self::Error> {
            panic!("the call read the tool call state")
        })
    }

    fn interrupt(
        &self,
        _: &str,
        _: &[ToolCallId],
    ) -> impl Future<Output = Result<(), Self::Error>> + Send {
        future::pending()
    }
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "refused: {}", self.0)
    }
}

impl core::error::Error for Refused {}

impl fleet_core::Error<ToolCallsErrorKind> for Refused {
    fn kind(&self) -> ToolCallsErrorKind {
        self.0
    }
}

/// Returns a page of the tool list. Only later lists mirror `zone` into a header.
fn tools(first: bool, relisted: bool) -> Value {
    let schema = |properties: Value| json!({ "type": "object", "properties": properties });
    let string = |header: Option<&str>| {
        header.map_or_else(
            || json!({ "type": "string" }),
            |header| json!({ "type": "string", "x-mcp-header": header }),
        )
    };
    if first {
        return json!({
            "tools": [
                { "name": "echo", "description": "Echoes a message.", "inputSchema": schema(json!({ "message": string(None) })), "annotations": { "readOnlyHint": true } },
                { "name": "image", "title": "Image", "inputSchema": schema(json!({})), "annotations": { "readOnlyHint": false } },
            ],
            "nextCursor": "",
            "ttlMs": 60_000,
            "cacheScope": "private",
        });
    }
    json!({
        "tools": [
            { "name": "stream", "inputSchema": schema(json!({})) },
            { "name": "regional", "inputSchema": schema(json!({ "region": string(Some("Region")) })) },
            { "name": "relocated", "inputSchema": schema(json!({ "zone": string(relisted.then_some("Zone")) })) },
            { "name": "missing", "inputSchema": schema(json!({})) },
            { "name": "stall", "inputSchema": schema(json!({})) },
            { "name": "slow", "inputSchema": schema(json!({ "task": string(None) })) },
            { "name": "invalid", "inputSchema": schema(json!({ "count": { "type": "number", "x-mcp-header": "Count" } })) },
        ],
        "ttlMs": 0,
        "cacheScope": "private",
    })
}

/// Returns a task with a status, which asks to be polled again after a millisecond.
fn task(id: &str, status: &str) -> Value {
    json!({
        "taskId": id,
        "status": status,
        "createdAt": "2026-11-25T10:30:00Z",
        "lastUpdatedAt": "2026-11-25T10:30:00Z",
        "ttlMs": null,
        "pollIntervalMs": 1,
    })
}

/// Returns a result, which is complete unless it has another type.
fn json(id: &Value, result: &Value) -> Response {
    let mut result = result.clone();
    result
        .as_object_mut()
        .unwrap()
        .entry("resultType")
        .or_insert("complete".into());
    let body = json!({ "jsonrpc": "2.0", "id": id, "result": result }).to_string();
    Response {
        status: 200,
        headers: vec![
            ("content-type", "application/json".into()),
            ("content-length", body.len().to_string()),
        ],
        body: vec![body],
    }
}

fn error(status: u16, id: &Value, code: i64, message: &str) -> Response {
    let body = json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
        .to_string();
    Response {
        status,
        headers: vec![
            ("content-type", "application/json".into()),
            ("content-length", body.len().to_string()),
        ],
        body: vec![body],
    }
}

/// Runs a test with a registry holding an `mcp` provider of a new server.
fn run(test: impl AsyncFnOnce(&WasmRegistry, &Server, &Renewing, &Store)) {
    run_with(Handles::default().tool_calls(), test);
}

/// Runs a test with a provider given `tool_calls`.
fn run_with(
    tool_calls: WasmToolCalls,
    test: impl AsyncFnOnce(&WasmRegistry, &Server, &Renewing, &Store),
) {
    let server = Server::default();
    let serving = server.start();
    let url = serving.url.clone();
    let credentials = Renewing::default();
    let store = Store::memory().unwrap();
    let wasm = Wasm::new().unwrap();
    let component = wasm.compile(module()).unwrap();
    let config = json!({ "url": url, "timeout_seconds": 30 });
    let blob_store = store.clone();
    let provider = wasm
        .provider(
            &component,
            config.as_object().unwrap(),
            WasmCapabilities {
                http: vec![url.trim_end_matches("/mcp").parse().unwrap()],
                credentials: Some(WasmCredentials::new(credentials.clone())),
                blobs: Some(
                    WasmBlobs::new(store.clone())
                        .with_agents(move |id, _| blob_store.agent_blobs(id)),
                ),
                tool_calls: Some(tool_calls),
                call_state: Some(common::call_state()),
                ..WasmCapabilities::default()
            },
        )
        .unwrap();
    let registry = WasmRegistry::new();
    registry.insert("mcp", provider).unwrap();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(test(&registry, &server, &credentials, &store));
    serving.stop();
}

/// Returns the context of a call to a tool through the `default` toolkit.
fn context(name: &str) -> ToolContext {
    ToolContext {
        tool: ConfiguredTool::Toolkit(
            Configured {
                name: "mcp:default".into(),
                config: JsonObject::new(),
            },
            name.into(),
        ),
        agent_id: 1.into(),
        call_id: name.into(),
        role_extensions: JsonObject::new(),
    }
}

/// Calls a tool through the `default` toolkit.
async fn call(registry: &WasmRegistry, name: &str, input: Value) -> Result<ToolOutput, WasmError> {
    tool_output(registry.execute(&context(name), false, input.as_object().unwrap())).await
}

/// Starts a task but drops the stream before recording the detach.
async fn start_task(registry: &WasmRegistry, task: &str) {
    let input = json!({ "task": task });
    let context = ToolContext {
        call_id: task.into(),
        ..context("slow")
    };
    let mut events = pin!(registry.execute(&context, false, input.as_object().unwrap()));
    let first = events.next().await.unwrap().unwrap();
    assert!(matches!(first, ToolEvent::Detached(_)));
}

async fn slow(registry: &WasmRegistry, is_retry: bool, task: &str) -> Vec<ToolEvent> {
    let input = json!({ "task": task });
    let context = ToolContext {
        call_id: task.into(),
        ..context("slow")
    };
    registry
        .execute(&context, is_retry, input.as_object().unwrap())
        .map(Result::unwrap)
        .collect()
        .await
}

/// Returns the output that ends a tool's execution.
async fn tool_output(
    events: impl Stream<Item = Result<ToolEvent, WasmError>>,
) -> Result<ToolOutput, WasmError> {
    let mut events = pin!(events);
    loop {
        match events.next().await.expect("tools end with an output")? {
            ToolEvent::Output(output) => return Ok(output),
            ToolEvent::Detached(_) => {}
            ToolEvent::Suspended(suspension) => panic!("unexpected suspension: {suspension:?}"),
        }
    }
}

fn text(output: &ToolOutput) -> Value {
    json!({
        "text": output
            .content
            .iter()
            .map(|block| match block {
                ContentBlock::Text(text) => text.clone(),
                ContentBlock::Attachment(a) => format!("image {}", a.blob_id),
            })
            .collect::<Vec<_>>(),
        "is_error": output.is_error,
    })
}

#[test]
fn toolkits_group_the_listed_tools() {
    run(async |registry, server, credentials, _| {
        let tools = ["mcp:echo".into(), "mcp:invalid".into()];
        let toolkits = ["mcp:default".into(), "mcp:read_only".into()];

        let (tools, toolkits) = Tools::load(registry, &tools, &toolkits).await.unwrap();

        let tools = tools
            .into_iter()
            .map(|tool| tool.name.to_string())
            .collect::<Vec<_>>();
        let toolkits = toolkits
            .into_iter()
            .map(|toolkit| {
                let tools = toolkit
                    .tools
                    .into_iter()
                    .map(|(alias, tool)| (alias.to_string(), tool.name.to_string()))
                    .collect::<Vec<_>>();
                (toolkit.name.to_string(), tools)
            })
            .collect::<BTreeMap<_, _>>();
        assert_eq!(
            json!({ "tools": tools, "toolkits": toolkits }),
            json!({
                "tools": ["mcp:echo"],
                "toolkits": {
                    "mcp:default": [
                        ["echo", "mcp:echo"],
                        ["image", "mcp:image"],
                        ["missing", "mcp:missing"],
                        ["regional", "mcp:regional"],
                        ["relocated", "mcp:relocated"],
                        ["slow", "mcp:slow"],
                        ["stall", "mcp:stall"],
                        ["stream", "mcp:stream"],
                    ],
                    "mcp:read_only": [["echo", "mcp:echo"]],
                },
            }),
        );
        assert_eq!(
            *credentials.0.lock().unwrap(),
            [(Some("stale".into()), Some(CHALLENGE.into()))],
        );
        let cursors = server
            .received
            .lock()
            .unwrap()
            .iter()
            .map(|received| received.body["params"].get("cursor").cloned())
            .collect::<Vec<_>>();
        assert_eq!(cursors, [None, None, Some(json!(""))]);
    });
}

#[test]
fn calls_are_answered_as_json_or_event_streams() {
    run(async |registry, _, _, _| {
        let echo = call(registry, "echo", json!({ "message": "hi" }))
            .await
            .unwrap();
        let stream = call(registry, "stream", json!({})).await.unwrap();
        let missing = call(registry, "missing", json!({})).await.unwrap();

        assert_eq!(
            text(&echo),
            json!({ "text": ["echo \"hi\""], "is_error": false })
        );
        assert_eq!(
            text(&stream),
            json!({ "text": ["streamed"], "is_error": false })
        );
        assert_eq!(
            text(&missing),
            json!({
                "text": ["The MCP server rejected the call: Unknown tool: missing"],
                "is_error": true,
            }),
        );
    });
}

#[test]
fn arguments_are_mirrored_into_headers_from_the_latest_definition() {
    run(async |registry, server, _, _| {
        let regional = call(registry, "regional", json!({ "region": "eu-west" }))
            .await
            .unwrap();
        let relocated = call(registry, "relocated", json!({ "zone": "b" }))
            .await
            .unwrap();

        assert_eq!(
            text(&regional),
            json!({ "text": ["region \"eu-west\""], "is_error": false })
        );
        assert_eq!(
            text(&relocated),
            json!({ "text": ["zone \"b\""], "is_error": false })
        );
        assert_eq!(
            server.mirrored("mcp-param-region"),
            [Some("eu-west".into()), None, None]
        );
        assert_eq!(
            server.mirrored("mcp-param-zone"),
            [None, None, Some("b".into())]
        );
        assert_eq!(*server.lists.lock().unwrap(), 2);
    });
}

#[test]
fn recognized_images_are_stored_as_blobs() {
    run(async |registry, _, _, store| {
        store
            .create_agent(
                "create",
                &Agent {
                    id: 1.into(),
                    role: Configured {
                        name: "assistant".into(),
                        config: JsonObject::new(),
                    },
                    extensions: JsonObject::new(),
                },
                None,
            )
            .await
            .unwrap();
        let output = call(registry, "image", json!({})).await.unwrap();

        let [ContentBlock::Attachment(a), ContentBlock::Text(note)] = output.content.as_slice()
        else {
            panic!("expected an image and a note: {output:?}")
        };
        assert_eq!(
            note,
            "An attachment of type application/octet-stream was omitted because Fleet does not support its format.",
        );
        let metadata = store.get(a.blob_id).await.unwrap().unwrap();
        assert_eq!(metadata.media_type, "image/png");
        assert_eq!(
            metadata.image.map(|image| (image.width, image.height)),
            Some((1, 1))
        );
    });
}

#[test]
fn retries_are_refused_without_trusted_annotations() {
    run(async |registry, server, _, _| {
        let context = ToolContext {
            tool: ConfiguredTool::Tool(Configured {
                name: "mcp:echo".into(),
                config: JsonObject::new(),
            }),
            agent_id: 1.into(),
            call_id: "retry".into(),
            role_extensions: JsonObject::new(),
        };

        let output = tool_output(registry.execute(&context, true, &JsonObject::new()))
            .await
            .unwrap();

        assert!(output.is_error);
        assert_eq!(
            output.content,
            [ContentBlock::Text(
                "The tool call was interrupted. Its effects may have already occurred.".into()
            )]
        );
        assert_eq!(server.mirrored("mcp-name"), Vec::<Option<String>>::new());
    });
}

#[test]
fn dropping_a_call_closes_its_request() {
    run(async |registry, server, _, _| {
        {
            let call = pin!(call(registry, "stall", json!({})));
            let stalled = pin!(server.stalled.notified());
            if let Either::Left((output, _)) = select(call, stalled).await {
                panic!("the call ended: {output:?}");
            }
        }

        tokio::time::timeout(Duration::from_secs(10), server.closed.notified())
            .await
            .unwrap();
    });
}

#[test]
fn tasks_detach_with_their_id_and_end_with_their_result() {
    let handles = Handles::default();
    run_with(handles.tool_calls(), async |registry, server, _, _| {
        let events = slow(registry, false, "786f").await;

        let [ToolEvent::Detached(detach), ToolEvent::Output(output)] = events.as_slice() else {
            panic!("expected a detach and an output: {events:?}")
        };
        assert_eq!(
            text(detach),
            json!({ "text": ["Running in the background as task 786f.\nQueued."], "is_error": false }),
        );
        assert_eq!(
            text(output),
            json!({ "text": ["finished 786f"], "is_error": false })
        );
        assert_eq!(*handles.0.lock().unwrap(), ["786f"]);
        assert_eq!(
            server.requests(),
            [
                ("tools/call".into(), "slow".into()),
                ("tasks/get".into(), "786f".into()),
                ("tasks/get".into(), "786f".into()),
            ],
        );
    });
}

#[test]
fn retried_tasks_resume_polling_without_calling_the_tool() {
    let handles = Handles::default();
    run_with(handles.tool_calls(), async |registry, server, _, _| {
        start_task(registry, "786f").await;
        let resumed = slow(registry, true, "786f").await;
        start_task(registry, "gone").await;
        let gone = slow(registry, true, "gone").await;

        let [ToolEvent::Detached(running), ToolEvent::Output(resumed)] = resumed.as_slice() else {
            panic!("expected an output: {resumed:?}")
        };
        let [ToolEvent::Detached(_), ToolEvent::Output(gone)] = gone.as_slice() else {
            panic!("expected an output: {gone:?}")
        };
        assert_eq!(
            text(running),
            json!({"text": ["Running in the background as task 786f."], "is_error": false})
        );
        assert_eq!(
            text(resumed),
            json!({ "text": ["finished 786f"], "is_error": false })
        );
        assert_eq!(
            text(gone),
            json!({
                "text": [
                    "The MCP server no longer knows task gone: Task not found\n\nThe task's effects may have occurred, but its result is lost."
                ],
                "is_error": true,
            }),
        );
        assert_eq!(*handles.0.lock().unwrap(), ["786f", "786f", "gone", "gone"]);
        assert_eq!(
            server.requests(),
            [
                ("tools/call".into(), "slow".into()),
                ("tasks/get".into(), "786f".into()),
                ("tasks/get".into(), "786f".into()),
                ("tools/call".into(), "slow".into()),
                ("tasks/get".into(), "gone".into()),
            ],
        );
    });
}

#[test]
fn tasks_whose_id_is_in_use_are_cancelled() {
    let handles = Handles::default();
    run_with(handles.tool_calls(), async |registry, server, _, _| {
        let events = slow(registry, false, "taken").await;

        let [ToolEvent::Output(output)] = events.as_slice() else {
            panic!("expected only an output: {events:?}")
        };
        assert_eq!(
            text(output),
            json!({
                "text": [
                    "The MCP server started task taken, but another running call already uses that task ID. Fleet asked the MCP server to cancel task taken."
                ],
                "is_error": true,
            }),
        );
        assert_eq!(
            server.requests(),
            [
                ("tools/call".into(), "slow".into()),
                ("tasks/cancel".into(), "taken".into()),
            ],
        );
    });
}

#[test]
fn tasks_need_no_tool_calls_grant() {
    let handles = Handles::default();
    let tool_calls = handles.tool_calls().bind_only();
    run_with(tool_calls, async |registry, server, _, _| {
        let events = slow(registry, false, "786f").await;

        let [ToolEvent::Detached(_), ToolEvent::Output(output)] = events.as_slice() else {
            panic!("expected a detach and an output: {events:?}")
        };
        assert_eq!(
            text(output),
            json!({ "text": ["finished 786f"], "is_error": false })
        );
        assert_eq!(*handles.0.lock().unwrap(), ["786f"]);
        assert_eq!(
            server.requests(),
            [
                ("tools/call".into(), "slow".into()),
                ("tasks/get".into(), "786f".into()),
                ("tasks/get".into(), "786f".into()),
            ],
        );
    });
}

#[test]
fn interrupting_a_task_cancels_it() {
    run(async |registry, server, _, _| {
        let input = json!({ "task": "786f" });
        let input = input.as_object().unwrap();

        start_task(registry, "786f").await;
        let task = ToolContext {
            call_id: "786f".into(),
            ..context("slow")
        };
        let resumed = registry.interrupt(&task, input).await.unwrap();
        let fresh = registry.interrupt(&context("slow"), input).await.unwrap();

        let interrupted = json!({
            "text": ["The tool call was interrupted. Its effects may have already occurred."],
            "is_error": true,
        });
        assert_eq!(text(&resumed), interrupted);
        assert_eq!(text(&fresh), interrupted);
        assert_eq!(
            server.requests(),
            [
                ("tools/call".into(), "slow".into()),
                ("tasks/cancel".into(), "786f".into())
            ]
        );
    });
}
