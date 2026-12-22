//! One stock print process and its stdio MCP server, reached through relay.py.

use fleet_core::{ModelContext, ModelOutput, ToolCall};
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Take, Write},
    os::unix::net::{UnixListener, UnixStream},
    path::Path,
    process::{Child, Command, Stdio},
};
use tempfile::TempDir;

type Failure = Box<dyn std::error::Error + Send + Sync>;
const LIMIT: u64 = 64 * 1024;

pub struct Job {
    pub context: ModelContext,
    home: TempDir,
    child: Child,
    mcp: BufReader<Take<UnixStream>>,
    nonce: u128,
    calls: usize,
    rpc_id: Value,
}

fn configure(home: &Path, system: &str) -> Result<(), Failure> {
    let config = home.join(".gemini/config");
    let cli = home.join(".gemini/antigravity-cli");
    fs::create_dir_all(config.join("agents"))?;
    fs::create_dir(&cli)?;
    fs::create_dir(home.join("work"))?;
    fs::write(
        config.join("agents/limited.md"),
        format!(
            "---
name: limited
description: Check availability
excludeDefaultComponents: true
tools: []
---
{system}
Use call_mcp_tool with ServerName fleet and ToolName stock. Arguments: query (string).
"
        ),
    )?;
    let server = json!({
        "command": "/usr/bin/python3",
        "args": ["-I", "/probe/relay.py", home.join("mcp.sock")],
        "enabledTools": ["stock"],
    });
    fs::write(
        config.join("mcp_config.json"),
        json!({"mcpServers": {"fleet": server}}).to_string(),
    )?;
    let settings = json!({
        "modelProvider": "gemini",
        "permissions": {"allow": ["mcp(fleet/stock)"], "deny": ["command(*)", "write_file(*)"]},
    });
    fs::write(cli.join("settings.json"), settings.to_string())?;
    let hook = json!({"type": "command", "command": "/usr/bin/python3 -I /probe/hook.py"});
    fs::write(
        config.join("hooks.json"),
        json!({"fleet": {"PreInvocation": [hook]}}).to_string(),
    )?;
    Ok(())
}

impl Job {
    pub fn start(context: &ModelContext, task: &str) -> Result<Self, Failure> {
        let home = tempfile::tempdir()?;
        configure(home.path(), &context.system_prompt)?;
        let socket = UnixListener::bind(home.path().join("mcp.sock"))?;
        let mut bytes = [0; 16];
        getrandom::fill(&mut bytes)?;
        let nonce = u128::from_le_bytes(bytes);
        let child = Command::new("/probe/antigravity")
            .args([
                "--no-server",
                "--agent",
                "limited",
                "--disable-slash-commands",
                "--output-format",
                "json",
            ])
            .arg(format!("--print={task}"))
            .current_dir(home.path().join("work"))
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", home.path())
            .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true")
            .env("GEMINI_API_KEY", "offline_dummy")
            .env("GOOGLE_GEMINI_BASE_URL", "http://127.0.0.1:39192")
            .stdin(Stdio::null())
            .stdout(fs::File::create(home.path().join("answer.json"))?)
            .spawn()?;
        println!("agy pid={} started", child.id());
        let stream = socket.accept()?.0;
        Ok(Self {
            context: context.clone(),
            home,
            child,
            mcp: BufReader::new(stream.take(LIMIT)),
            nonce,
            calls: 0,
            rpc_id: Value::Null,
        })
    }

    pub fn token(&self) -> String {
        format!("{:032x}/{}", self.nonce, self.calls)
    }

    fn send(&mut self, reply: Value) -> Result<(), Failure> {
        writeln!(self.mcp.get_mut().get_mut(), "{reply}")?;
        Ok(())
    }

    pub fn resume(&mut self, text: &str, is_error: bool, steer: &[&str]) -> Result<(), Failure> {
        if self.child.try_wait()?.is_some() {
            return Err("agy exited while MCP held".into());
        }
        if !steer.is_empty() {
            fs::write(
                self.home.path().join("steer.json"),
                serde_json::to_vec(steer)?,
            )?;
        }
        let result = json!({"content": [{"type": "text", "text": text}], "isError": is_error});
        println!(
            "agy pid={} answer MCP #{} {result} steer={steer:?}",
            self.child.id(),
            self.rpc_id
        );
        self.send(json!({"jsonrpc": "2.0", "id": self.rpc_id, "result": result}))
    }

    pub fn next(&mut self) -> Result<ModelOutput, Failure> {
        loop {
            let mut line = String::new();
            if self.mcp.read_line(&mut line)? == 0 {
                if self.mcp.get_ref().limit() == 0 {
                    return Err("MCP input limit".into());
                }
                return self.finish();
            }
            let message: Value = serde_json::from_str(&line)?;
            let method = message["method"].as_str().ok_or("missing MCP method")?;
            let Some(id) = message.get("id") else {
                if method == "notifications/cancelled" {
                    return Err("MCP cancelled".into());
                }
                continue;
            };
            let params = &message["params"];
            let tool = &self.context.tools[0];
            let result = match method {
                "initialize" => json!({
                    "protocolVersion": params["protocolVersion"], "capabilities": {"tools": {}},
                    "serverInfo": {"name": "fleet", "version": "0"},
                }),
                "tools/list" => json!({"tools": [{
                    "name": "stock", "description": tool.description, "inputSchema": tool.input_schema,
                }]}),
                "tools/call" => {
                    self.calls += 1;
                    if self.calls > 2 || params["name"] != "stock" {
                        return Err("unexpected MCP call".into());
                    }
                    let input = params["arguments"].as_object().ok_or("no arguments")?;
                    if input.len() != 1 || !params["arguments"]["query"].is_string() {
                        return Err("expected query only".into());
                    }
                    self.rpc_id = id.clone();
                    println!(
                        "agy pid={} conversation={} hold MCP #{id} stock({}) -> {}",
                        self.child.id(),
                        params["_meta"]["antigravity.google/conversation_id"],
                        params["arguments"],
                        self.token()
                    );
                    return Ok(ModelOutput::ToolCall(ToolCall {
                        id: self.token().into(),
                        tool: tool.key.clone(),
                        is_async: false,
                        input: input.clone(),
                    }));
                }
                "ping" => json!({}),
                _ => {
                    self.send(json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "Method not found"}}))?;
                    continue;
                }
            };
            self.send(json!({"jsonrpc": "2.0", "id": id, "result": result}))?;
        }
    }

    fn finish(&mut self) -> Result<ModelOutput, Failure> {
        if !self.child.wait()?.success() {
            return Err("agy failed".into());
        }
        let mut bytes = Vec::new();
        let mut stdout = fs::File::open(self.home.path().join("answer.json"))?.take(LIMIT);
        stdout.read_to_end(&mut bytes)?;
        if stdout.limit() == 0 {
            return Err("agy output limit".into());
        }
        let result: Value = serde_json::from_slice(&bytes)?;
        let answer = result["response"].as_str().unwrap_or_default().trim();
        if result["status"] != "SUCCESS"
            || answer.is_empty()
            || self.home.path().join("steer.json").try_exists()?
        {
            return Err("no successful answer or uncollected steering".into());
        }
        println!("agy pid={} SUCCESS {answer}", self.child.id());
        Ok(ModelOutput::Text(answer.into()))
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
