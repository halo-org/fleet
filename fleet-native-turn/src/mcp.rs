use crate::Native;
use fleet_core::{Event, JsonObject, ModelContext, ModelOutput, ModelTool};
use serde_json::{Value, json};
use std::{collections::BTreeSet, io, process::Stdio};
use tokio::{
    io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
};

const VERSION: &str = "2025-06-18";
const FRAME_LIMIT: u64 = 1024 * 1024;

pub struct Process {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    requests: BTreeSet<String>,
}

pub enum Step<'a> {
    Call(Value, &'a ModelTool, JsonObject),
    Complete,
}

impl Process {
    pub async fn start<F: Sync>(
        driver: &Native<F>,
        context: &ModelContext,
        history: &[Event],
    ) -> io::Result<Self> {
        let mut child = Command::new(&driver.program)
            .args(&driver.args)
            .env_clear()
            .current_dir(&driver.cwd)
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let mut process = Self {
            input: child.stdin.take().expect("piped stdin"),
            output: BufReader::new(child.stdout.take().expect("piped stdout")),
            child,
            requests: BTreeSet::new(),
        };
        process
            .send(json!({
                "system": context.system_prompt,
                "history": crate::replay::history(history),
            }))
            .await?;
        let init = process.receive().await?;
        if init.get("method").and_then(Value::as_str) != Some("initialize")
            || init
                .pointer("/params/protocolVersion")
                .and_then(Value::as_str)
                != Some(VERSION)
        {
            return Err(io::Error::other("expected MCP initialize"));
        }
        let id = process.request_id(&init)?;
        process
            .reply(
                &id,
                json!({
                    "protocolVersion": VERSION,
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "fleet", "version": "0"},
                }),
            )
            .await?;
        let ready = process.receive().await?;
        if ready.get("method").and_then(Value::as_str) != Some("notifications/initialized")
            || ready.get("id").is_some()
        {
            return Err(io::Error::other("expected MCP initialized"));
        }
        Ok(process)
    }

    pub async fn next<'a>(
        &mut self,
        tools: &'a [ModelTool],
        output: &mut Vec<ModelOutput>,
    ) -> io::Result<Step<'a>> {
        loop {
            let frame = self.receive().await?;
            let method = frame.get("method").and_then(Value::as_str);
            let params = frame.get("params").unwrap_or(&Value::Null);
            if frame.get("id").is_none() {
                match method {
                    Some("notifications/fleet/text") => {
                        let text = params
                            .get("text")
                            .and_then(Value::as_str)
                            .ok_or_else(|| io::Error::other("missing text"))?;
                        output.push(ModelOutput::Text(text.into()));
                        continue;
                    }
                    Some("notifications/fleet/complete") => {
                        self.input.shutdown().await?;
                        if self.output.fill_buf().await?.is_empty()
                            && self.child.wait().await?.success()
                        {
                            return Ok(Step::Complete);
                        }
                        return Err(io::Error::other("trailing data or unsuccessful exit"));
                    }
                    _ => return Err(io::Error::other("unsupported harness notification")),
                }
            }
            let id = self.request_id(&frame)?;
            let (code, message) = match method {
                Some("tools/list") => {
                    let listing = tools.iter().enumerate().map(|(i, tool)| json!({
                        "name": format!("fleet_{i}"),
                        "description": tool.description.as_deref().unwrap_or_default(),
                        "inputSchema": tool.input_schema,
                        "_meta": {"fleet/key": crate::replay::key(&tool.key), "fleet/async": tool.is_async},
                    })).collect::<Vec<_>>();
                    self.reply(&id, json!({"tools": listing})).await?;
                    continue;
                }
                Some("tools/call") => {
                    let tool = tools.iter().enumerate().find(|(i, _)| {
                        params
                            .get("name")
                            .is_some_and(|name| *name == format!("fleet_{i}"))
                    });
                    let arguments = params
                        .get("arguments")
                        .map_or_else(|| Some(JsonObject::new()), |v| v.as_object().cloned());
                    if let (Some((_, tool)), Some(input)) = (tool, arguments) {
                        return Ok(Step::Call(id, tool, input));
                    }
                    (-32602, "Unknown tool or invalid arguments")
                }
                _ => (-32601, "Method not found"),
            };
            self.send(
                json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}),
            )
            .await?;
        }
    }

    fn request_id(&mut self, frame: &Value) -> io::Result<Value> {
        let id = frame.get("id").unwrap_or(&Value::Null);
        if !(id.is_string() || id.is_i64() || id.is_u64()) || !self.requests.insert(id.to_string())
        {
            return Err(io::Error::other("invalid or duplicate request id"));
        }
        Ok(id.clone())
    }

    pub async fn reply(&mut self, id: &Value, result: Value) -> io::Result<()> {
        self.send(json!({"jsonrpc": "2.0", "id": id, "result": result}))
            .await
    }

    async fn send(&mut self, frame: Value) -> io::Result<()> {
        let mut bytes = serde_json::to_vec(&frame)?;
        bytes.push(b'\n');
        self.input.write_all(&bytes).await
    }

    async fn receive(&mut self) -> io::Result<Value> {
        let mut line = Vec::new();
        (&mut self.output)
            .take(FRAME_LIMIT)
            .read_until(b'\n', &mut line)
            .await?;
        if line.last() != Some(&b'\n') {
            return Err(io::Error::other("incomplete or oversized harness frame"));
        }
        let frame: Value = serde_json::from_slice(&line)?;
        if frame.get("jsonrpc").and_then(Value::as_str) != Some("2.0")
            || !frame.get("method").is_some_and(Value::is_string)
        {
            return Err(io::Error::other("not a JSON-RPC request or notification"));
        }
        Ok(frame)
    }
}
