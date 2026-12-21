//! Scratch export on the actual plugin. The host binds an already open workspace.

use super::{Sprite, key, query};
use crate::{
    Sprites, WorkspaceCommand, WorkspaceId,
    bindings::{
        self,
        exports::fleet::probe::backend::Guest,
        fleet::probe::{
            websocket::{self, Message, Socket},
            wire::{Command, Event, Input},
        },
    },
};
use futures_util::future::{Either, select};
use wit_bindgen::{StreamReader, StreamWriter};

type Item = Result<Event, String>;

#[derive(serde::Deserialize)]
struct Target {
    origin: String,
    workspace: String,
    workspace_id: [u64; 2],
    directory: String,
    version: Option<String>,
}

impl Guest for Sprites {
    #[expect(clippy::unused_async_trait_impl, reason = "matches the WIT export")]
    async fn run(target: String, cmd: Command, stdin: StreamReader<Input>) -> StreamReader<Item> {
        let (mut writer, reader) = bindings::wit_stream::new();
        drop(wit_bindgen::spawn_local(async move {
            let result = run(&target, cmd, stdin, &mut writer).await;
            writer.write_one(result).await;
        }));
        reader
    }

    async fn cancel(target: String, id: String) -> Result<(), String> {
        Target::parse(&target)?.cancel(&id).await
    }
}

impl Target {
    async fn cancel(&self, id: &str) -> Result<(), String> {
        let (socket, _) = self.connect(None).await?;
        let body = format!("{}\0", self.execution(id));
        header(&socket, body.as_bytes()).await?;
        socket.send(Message::Binary(vec![4])).await?;
        loop {
            match socket.receive().await? {
                text @ Message::Text(_) if self.version.is_none() => legacy(text)?,
                Message::Binary(b) if b == [3, 0] => return Ok(()),
                _ => return Err("cancellation not acknowledged".into()),
            }
        }
    }

    fn parse(json: &str) -> Result<Self, String> {
        serde_json::from_str(json).map_err(|e| e.to_string())
    }

    fn config(&self) -> Result<crate::Config, String> {
        crate::Config::parse(&self.workspace).map_err(|e| e.message)
    }

    fn execution(&self, id: &str) -> String {
        let [high, low] = self.workspace_id;
        crate::workspaces::execution(&WorkspaceId { high, low }, id)
    }

    async fn body(&self, cmd: Command) -> Result<Vec<u8>, String> {
        let cwd = crate::config::path(&self.directory, cmd.cwd.as_deref().unwrap_or(""))
            .map_err(|e| e.message)?;
        let mut env = crate::workspaces::env(&self.config()?)
            .await
            .map_err(|e| e.message)?;
        env.extend(cmd.env);
        let command = WorkspaceCommand {
            id: self.execution(&cmd.id),
            program: cmd.program,
            args: cmd.args,
            env,
            cwd: None,
            stdin: Vec::new(),
            timeout_ms: cmd.timeout_ms,
            output_limit: 0,
        };
        crate::exec::body(command, &cwd).map_err(|e| e.message)
    }

    async fn connect(
        &self,
        attach: Option<(&str, u64)>,
    ) -> Result<(Socket, Option<String>), String> {
        let sprite = Sprite::new(self.config()?.sprite.ok_or("missing sprite")?, None);
        let key = key().await.map_err(|e| e.message)?;
        let mut headers = vec![("authorization".into(), format!("Bearer {key}"))];
        let mut args = ["python3", "-I", "-S", "-c", include_str!("launch.py")]
            .map(|arg| ("cmd", arg))
            .to_vec();
        let offset;
        match self.version.as_deref() {
            Some("2026-12-01") => {
                headers.push(("sprites-api-version".into(), "2026-12-01".into()));
                if let Some((id, bytes)) = attach {
                    offset = bytes.to_string();
                    args = vec![("id", id), ("output_offset", &offset)];
                }
            }
            None if attach.is_none() => args.extend([("path", "python3"), ("stdin", "true")]),
            _ => return Err("unsupported version".into()),
        }
        let url = format!("{}{}/exec?{}", self.origin, sprite.path(), query(&args));
        let socket = websocket::connect(url, headers).await?;
        let id = if self.version.is_some() {
            let id = session(socket.receive().await?)?;
            if attach.is_some_and(|(expected, _)| expected != id) {
                return Err("wrong exec session".into());
            }
            Some(id)
        } else {
            None
        };
        Ok((socket, id))
    }
}

async fn run(
    target: &str,
    cmd: Command,
    stdin: StreamReader<Input>,
    writer: &mut StreamWriter<Item>,
) -> Item {
    let target = Target::parse(target)?;
    let command_id = cmd.id.clone();
    let body = target.body(cmd).await?;
    let (socket, id) = target.connect(None).await?;
    match exchange(&target, socket, id, &body, stdin, writer).await {
        Ok(event) => Ok(event),
        Err(error) => match target.cancel(&command_id).await {
            Ok(()) => Err(error),
            Err(cleanup) => Err(format!("{error}; cleanup unconfirmed: {cleanup}")),
        },
    }
}

async fn exchange(
    target: &Target,
    socket: Socket,
    id: Option<String>,
    body: &[u8],
    stdin: StreamReader<Input>,
    writer: &mut StreamWriter<Item>,
) -> Item {
    header(&socket, body).await?;
    let mut output = Output::default();
    let result = {
        let upload = send(&socket, stdin);
        let download = output.receive(&socket, writer, id.is_none());
        match select(core::pin::pin!(upload), core::pin::pin!(download)).await {
            Either::Left((result, download)) => {
                result?;
                download.await
            }
            Either::Right((result, _)) => return result,
        }
    };
    if let (Some(id), Err(error)) = (id, &result)
        && matches!(
            error.as_str(),
            "WebSocket closed 1012" | "WebSocket closed 1013" | "WebSocket lost"
        )
    {
        drop(socket);
        let (attached, _) = target.connect(Some((&id, output.offset))).await?;
        return output.receive(&attached, writer, false).await;
    }
    result
}

fn legacy(message: Message) -> Result<(), String> {
    if let Message::Text(text) = &message {
        if text.starts_with("control:") {
            return Ok(());
        }
        let value: serde_json::Value =
            serde_json::from_str(text).map_err(|_| "invalid exec control")?;
        if value
            .get("type")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|kind| kind != "session_info")
        {
            return Ok(());
        }
    }
    session(message).map(drop)
}

fn session(message: Message) -> Result<String, String> {
    #[derive(serde::Deserialize)]
    struct Greeting {
        r#type: String,
        tty: bool,
        session_id: String,
    }
    let Message::Text(text) = message else {
        return Err("expected session_info".into());
    };
    let info: Greeting = serde_json::from_str(&text).map_err(|_| "invalid session_info")?;
    if info.r#type != "session_info" || info.tty || info.session_id.is_empty() {
        return Err("expected non-TTY session_info".into());
    }
    Ok(info.session_id)
}

async fn header(socket: &Socket, body: &[u8]) -> Result<(), String> {
    if body.len() > 1024 * 1024 {
        return Err("launch header too large".into());
    }
    let size = u32::try_from(body.len())
        .expect("header at most 1 MiB")
        .to_be_bytes();
    data(socket, &[size.as_slice(), body].concat()).await
}

async fn data(socket: &Socket, bytes: &[u8]) -> Result<(), String> {
    for chunk in bytes.chunks(32 * 1024) {
        socket.send(Message::Binary([&[0], chunk].concat())).await?;
    }
    Ok(())
}

async fn send(socket: &Socket, mut stdin: StreamReader<Input>) -> Result<(), String> {
    while let Some(item) = stdin.next().await {
        match item {
            Input::Data(bytes) => data(socket, &bytes).await?,
            Input::Eof => return socket.send(Message::Binary(vec![4])).await,
        }
    }
    core::future::pending().await
}

#[derive(Default)]
struct Output {
    offset: u64,
    pending: Vec<u8>,
    terminal: Option<Event>,
}

impl Output {
    async fn receive(
        &mut self,
        socket: &Socket,
        writer: &mut StreamWriter<Item>,
        v1: bool,
    ) -> Item {
        loop {
            let bytes = match socket.receive().await? {
                text @ Message::Text(_) if v1 => {
                    legacy(text)?;
                    continue;
                }
                Message::Text(_) => return Err("unexpected exec control".into()),
                Message::Binary(bytes) => bytes,
            };
            match bytes.as_slice() {
                [1, data @ ..] => {
                    writer.write_one(Ok(Event::Stdout(data.to_vec()))).await;
                }
                [2, data @ ..] => self.stderr(data, writer).await?,
                [3, 0] => {
                    return self
                        .terminal
                        .take()
                        .ok_or_else(|| "missing command status".into());
                }
                [3, _] => return Err("launcher failed".into()),
                _ => return Err("invalid exec message".into()),
            }
            let len = u64::try_from(bytes.len().saturating_sub(1)).expect("length fits in u64");
            self.offset = self
                .offset
                .checked_add(len)
                .ok_or("output offset overflow")?;
        }
    }

    async fn stderr(&mut self, data: &[u8], writer: &mut StreamWriter<Item>) -> Result<(), String> {
        self.pending.extend_from_slice(data);
        let mut rest = self.pending.as_slice();
        while !rest.is_empty() {
            if self.terminal.is_some() {
                return Err("data after command status".into());
            }
            let [hi, lo, payload @ ..] = rest else { break };
            let len = usize::from(u16::from_be_bytes([*hi, *lo]));
            if len == 0 {
                let [hi, lo, tail @ ..] = payload else { break };
                self.terminal = Some(match [*hi, *lo] {
                    [0, code] => Event::Exit(code),
                    [1, 0] => Event::TimedOut,
                    _ => return Err("invalid command status".into()),
                });
                rest = tail;
            } else {
                let Some((bytes, tail)) = payload.split_at_checked(len) else {
                    break;
                };
                writer.write_one(Ok(Event::Stderr(bytes.to_vec()))).await;
                rest = tail;
            }
        }
        self.pending
            .drain(..self.pending.len().saturating_sub(rest.len()));
        Ok(())
    }
}
