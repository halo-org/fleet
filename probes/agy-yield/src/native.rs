//! One stock print process and its stdio MCP server, reached through relay.py.

use fleet_core::{ModelContext, ModelOutput, ToolCall};
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Take, Write},
    os::unix::net::{UnixListener, UnixStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
};

type Failure = Box<dyn std::error::Error + Send + Sync>;
const LIMIT: u64 = 64 * 1024;

pub struct Job {
    pub context: ModelContext,
    home: PathBuf,
    conversation: Option<String>,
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
    let mut hooks = json!({"PreInvocation": [hook]});
    if Path::new("crash.sock").try_exists()? {
        hooks["PostToolUse"] = json!([{"matcher": "*", "hooks": [hook]}]);
    }
    fs::write(
        config.join("hooks.json"),
        json!({"fleet": hooks}).to_string(),
    )?;
    Ok(())
}

fn valid_id(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

impl Job {
    pub fn start(context: &ModelContext, task: &str) -> Result<Self, Failure> {
        let home = std::env::current_dir()?.join("home");
        configure(&home, &context.system_prompt)?;
        Self::launch(context, home, task, None)
    }

    pub fn recover(
        context: &ModelContext,
        conversation: &str,
        call_id: &str,
        text: &str,
        steer: &[&str],
    ) -> Result<Self, Failure> {
        if !valid_id(conversation) {
            return Err("invalid conversation id".into());
        }
        let home = std::env::current_dir()?.join("home");
        let mail = home.join("steer.json");
        if mail.try_exists()? {
            if fs::read(&mail)? != serde_json::to_vec(steer)? {
                return Err("unreconciled steering".into());
            }
            fs::remove_file(mail)?;
        }
        fs::remove_file(home.join("mcp.sock"))?;
        let mut task = format!(
            "Fleet: task interrupted. Stock call {call_id} completed: {text}\n\
             Do not repeat this call, even if marked canceled. Continue from this result."
        );
        for message in steer {
            task.push_str("\nUser update: ");
            task.push_str(message);
        }
        println!("agy --resume {conversation} with new user request: {task}");
        Self::launch(context, home, &task, Some(conversation))
    }

    fn launch(
        context: &ModelContext,
        home: PathBuf,
        task: &str,
        conversation: Option<&str>,
    ) -> Result<Self, Failure> {
        let mut command = Command::new("/probe/antigravity");
        if let Some(id) = conversation {
            command.args(["--resume", id]);
        }
        let socket = UnixListener::bind(home.join("mcp.sock"))?;
        let mut bytes = [0; 16];
        getrandom::fill(&mut bytes)?;
        let nonce = u128::from_le_bytes(bytes);
        let child = command
            .args([
                "--no-server",
                "--agent",
                "limited",
                "--disable-slash-commands",
                "--output-format",
                "json",
            ])
            .arg(format!("--print={task}"))
            .current_dir(home.join("work"))
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &home)
            .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true")
            .env("GEMINI_API_KEY", "offline_dummy")
            .env("GOOGLE_GEMINI_BASE_URL", "http://127.0.0.1:39192")
            .stdin(Stdio::null())
            .stdout(fs::File::create(home.join("answer.json"))?)
            .spawn()?;
        println!("agy pid={} started", child.id());
        let stream = socket.accept()?.0;
        Ok(Self {
            context: context.clone(),
            conversation: conversation.map(str::to_owned),
            home,
            child,
            mcp: BufReader::new(stream.take(LIMIT)),
            nonce,
            calls: 0,
            rpc_id: Value::Null,
        })
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    fn call_id(&self) -> String {
        format!("{:032x}/{}", self.nonce, self.calls)
    }

    pub fn token(&self) -> String {
        format!("{}/{}", self.conversation.as_ref().unwrap(), self.call_id())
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
            fs::write(self.home.join("steer.json"), serde_json::to_vec(steer)?)?;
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
                    let conversation = params["_meta"]["antigravity.google/conversation_id"]
                        .as_str()
                        .ok_or("missing conversation id")?;
                    if !valid_id(conversation)
                        || self
                            .conversation
                            .as_deref()
                            .is_some_and(|id| id != conversation)
                    {
                        return Err("invalid or changed conversation id".into());
                    }
                    self.conversation = Some(conversation.to_owned());
                    self.rpc_id = id.clone();
                    println!(
                        "agy pid={} conversation={} hold MCP #{id} stock({}) -> {}",
                        self.child.id(),
                        conversation,
                        params["arguments"],
                        self.token()
                    );
                    return Ok(ModelOutput::ToolCall(ToolCall {
                        id: self.call_id().into(),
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
        let mut stdout = fs::File::open(self.home.join("answer.json"))?.take(LIMIT);
        stdout.read_to_end(&mut bytes)?;
        if stdout.limit() == 0 {
            return Err("agy output limit".into());
        }
        let result: Value = serde_json::from_slice(&bytes)?;
        if let Some(id) = &self.conversation
            && result["conversation_id"] != *id
        {
            return Err("wrong conversation in print result".into());
        }
        let answer = result["response"].as_str().unwrap_or_default().trim();
        if result["status"] != "SUCCESS"
            || answer.is_empty()
            || self.home.join("steer.json").try_exists()?
        {
            return Err("no successful answer or uncollected steering".into());
        }
        println!(
            "agy pid={} conversation={} SUCCESS {answer}",
            self.child.id(),
            result["conversation_id"]
        );
        Ok(ModelOutput::Text(answer.into()))
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
