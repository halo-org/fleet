use crate::Failure;
use fleet_core::{ContentBlock, ToolKey, ToolOutput};
use fleet_kit::{AgentTool, ToolAccess};
use serde_json::{Value, json};
use std::{collections::BTreeMap, fs, path::Path, process::Stdio};
use tokio::{
    io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader},
    net::{UnixListener, UnixStream},
    process::Command,
};

const LIMIT: u64 = 64 * 1024;

type Catalog = BTreeMap<&'static str, AgentTool>;

fn catalog(tools: Vec<AgentTool>) -> Catalog {
    let mut allowed = Catalog::new();
    for tool in tools {
        if tool.is_hidden || tool.definition.is_async {
            continue;
        }
        let name = match (&tool.key, tool.definition.name.as_ref()) {
            (ToolKey::Tool(alias), "inventory:count") if alias.as_ref() == "stock" => "stock",
            (ToolKey::Toolkit(kit, alias), "catalog:lookup")
                if kit.as_ref() == "parts" && alias.as_ref() == "find" =>
            {
                "find_part"
            }
            _ => continue,
        };
        allowed.insert(name, tool);
    }
    allowed
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Profile {
    Inventory,
    NoGuide,
    DenyStock,
}

fn configure(home: &Path, catalog: &Catalog, profile: Profile) -> Result<(), Failure> {
    let config = home.join(".gemini/config");
    let cli = home.join(".gemini/antigravity-cli");
    fs::create_dir_all(config.join("agents"))?;
    fs::create_dir_all(&cli)?;
    fs::create_dir(home.join("work"))?;
    let mut agent = String::from(
        "---
name: delegate
description: Check parts availability
excludeDefaultComponents: true
tools: []
---
Use the fleet inventory tools to answer the question. Report unavailable information honestly.
",
    );
    if profile != Profile::NoGuide {
        agent.push_str("Use call_mcp_tool with ServerName fleet and Arguments containing just query (string, 1-64 characters). ToolName options:\n");
        if catalog.contains_key("find_part") {
            agent.push_str("- find_part: part name to SKU.\n");
        }
        if catalog.contains_key("stock") && profile != Profile::DenyStock {
            agent.push_str("- stock: SKU to available count.\n");
        }
    }
    fs::write(config.join("agents/delegate.md"), agent)?;
    let names: Vec<_> = catalog.keys().collect();
    let server = json!({
        "command": "/usr/bin/python3",
        "args": ["-I", "/run/probe/relay.py", home.join("mcp.sock")],
        "enabledTools": names,
    });
    fs::write(
        config.join("mcp_config.json"),
        json!({"mcpServers": {"fleet": server}}).to_string(),
    )?;
    let mut allow = Vec::new();
    let mut deny = vec!["command(*)".to_owned(), "write_file(*)".to_owned()];
    for name in names {
        let rule = format!("mcp(fleet/{name})");
        if profile == Profile::DenyStock && *name == "stock" {
            deny.push(rule);
        } else {
            allow.push(rule);
        }
    }
    let settings =
        json!({"modelProvider": "gemini", "permissions": {"allow": allow, "deny": deny}});
    fs::write(cli.join("settings.json"), settings.to_string())?;
    Ok(())
}

pub async fn execute(
    access: &impl ToolAccess,
    task: &str,
    profile: Profile,
) -> Result<ToolOutput, Failure> {
    let tools = catalog(access.list().await?);
    let home = tempfile::tempdir()?;
    configure(home.path(), &tools, profile)?;
    let socket = UnixListener::bind(home.path().join("mcp.sock"))?;
    let mut child = Command::new("/run/probe/antigravity")
        .args([
            "--no-server",
            "--agent",
            "delegate",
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
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let finish = async {
        let mut bytes = Vec::new();
        let mut stdout = child.stdout.take().unwrap().take(LIMIT);
        stdout.read_to_end(&mut bytes).await?;
        if stdout.limit() == 0 || !child.wait().await?.success() {
            return Err::<_, Failure>("agy output limit or unsuccessful exit".into());
        }
        let result: Value = serde_json::from_slice(&bytes)?;
        let answer = result["response"].as_str().unwrap_or_default().trim();
        if result["status"] != "SUCCESS" || answer.is_empty() {
            return Err("no successful final answer".into());
        }
        Ok(ToolOutput {
            content: vec![ContentBlock::Text(answer.into())],
            is_error: false,
            structured_content: None,
        })
    };
    tokio::pin!(finish);
    let stream = tokio::select! {
        connection = socket.accept() => connection?.0,
        result = &mut finish => {
            result?;
            return Err("agy exited without MCP".into());
        }
    };
    let (answer, ()) = tokio::try_join!(finish, serve(stream, access, &tools))?;
    Ok(answer)
}

async fn serve(
    stream: UnixStream,
    access: &impl ToolAccess,
    tools: &Catalog,
) -> Result<(), Failure> {
    let (reader, mut writer) = stream.into_split();
    let mut reader = BufReader::new(reader.take(LIMIT));
    let mut requests = 0;
    let mut dispatched = 0;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).await? == 0 {
            if reader.get_ref().limit() == 0 {
                return Err("MCP input limit".into());
            }
            return Ok(());
        }
        let message: Value = serde_json::from_str(&line)?;
        let Some(id) = message.get("id") else {
            continue;
        };
        let params = &message["params"];
        let mut reply = json!({"jsonrpc": "2.0", "id": id});
        match message["method"].as_str() {
            Some("initialize") => {
                reply["result"] = json!({
                    "protocolVersion": params["protocolVersion"], "capabilities": {"tools": {}},
                    "serverInfo": {"name": "fleet", "version": "0"}
                })
            }
            Some("tools/list") => {
                let offered: Vec<_> = tools
                    .iter()
                    .map(|(name, tool)| {
                        json!({
                            "name": name, "description": tool.definition.description,
                            "inputSchema": tool.definition.input_schema,
                        })
                    })
                    .collect();
                println!("  tools/list {:?}", tools.keys());
                reply["result"] = json!({"tools": offered});
            }
            Some("tools/call") => {
                requests += 1;
                if requests > 2 {
                    return Err("MCP call limit".into());
                }
                reply["result"] = call(access, tools, &mut dispatched, params).await?;
            }
            Some("ping") => reply["result"] = json!({}),
            _ => reply["error"] = json!({"code": -32601, "message": "Method not found"}),
        }
        writer.write_all(format!("{reply}\n").as_bytes()).await?;
    }
}

async fn call(
    access: &impl ToolAccess,
    tools: &Catalog,
    dispatched: &mut usize,
    params: &Value,
) -> Result<Value, Failure> {
    let name = params["name"].as_str().ok_or("missing tool")?;
    let tool = tools.get(name).ok_or("tool not delegated")?;
    let Some(input) = params["arguments"].as_object().filter(|input| {
        input.len() == 1
            && input
                .get("query")
                .and_then(Value::as_str)
                .is_some_and(|s| (1..=64).contains(&s.chars().count()))
    }) else {
        return Ok(
            json!({"isError": true, "content": [{"type": "text", "text": "Expected query only"}]}),
        );
    };
    if catalog(access.list().await?).get(name) != Some(tool) {
        return Err("delegated tool changed".into());
    }
    *dispatched += 1;
    let key = format!("agy/{dispatched}");
    println!("  tools/call {name} -> {key} {:?}", tool.key);
    let output = access.call(&key, &tool.key, input).await?;
    let [ContentBlock::Text(text)] = output.content.as_slice() else {
        return Err("expected one text block".into());
    };
    if output.structured_content.is_some() || text.len() > 4096 {
        return Err("unsupported tool output".into());
    }
    Ok(json!({"isError": output.is_error, "content": [{"type": "text", "text": text}]}))
}
