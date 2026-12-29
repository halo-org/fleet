mod websocket;

use super::{Command, Response, Sprite, other};
use crate::{
    Sprites, WorkspaceCommand, WorkspaceExit, WorkspacesError, WorkspacesErrorKind,
    bindings::{
        exports::fleet::providers::children::{Child, Guest, GuestChild},
        fleet::providers::types::{OutputChannel, ProcessEvent},
    },
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use core::cell::Cell;
use wit_bindgen::StreamResult;

const PYTHON: &[&str] = &["python3", "-I", "-S", "-c"];
const LAUNCH: &str = include_str!("launch.py");
const SEND: &str = r"import os, socket, sys
key, data = sys.stdin.buffer.read().split(b'\n', 1)
os.chdir(b'/tmp/fleet-exec-' + key)
with socket.socket(socket.AF_UNIX) as s:
    s.connect('input')
    s.sendall(data)
    s.shutdown(socket.SHUT_WR)
    if s.recv(1) == b'1':
        print('sent')
";

impl Guest for Sprites {
    type Child = Session;
}

pub struct Session {
    transport: Transport,
    writable: Cell<bool>,
}

enum Transport {
    Http(Http),
    WebSocket(websocket::Exec),
}

struct Http {
    sprite: Sprite,
    key: String,
    timeout_ms: Option<u64>,
    output: Cell<Option<Reader>>,
}

impl Sprite {
    pub async fn spawn(
        self,
        command: WorkspaceCommand,
        cwd: &str,
        reattach_piped: bool,
    ) -> Result<Child, WorkspacesError> {
        let key = command.id;
        let timeout_ms = command.timeout_ms;
        let mut header = crate::exec::body(
            Command {
                id: key.clone(),
                program: command.program,
                args: command.args,
                env: command.env,
                stdin: Vec::new(),
                timeout_ms,
                output_limit: command.output_limit.map_or(0, |n| n.saturating_add(1)),
            },
            cwd,
        )?;
        if let Some(version) = &self.api_beta {
            let stdin = if command.pipe_stdin {
                websocket::Stdin::piped(reattach_piped, timeout_ms)
            } else {
                websocket::Stdin::Closed
            };
            let exec = self.launch_session(version, header, stdin).await?;
            return Ok(Child::new(Session {
                transport: Transport::WebSocket(exec),
                writable: Cell::new(command.pipe_stdin),
            }));
        }
        header.extend_from_slice(if command.pipe_stdin {
            b"piped"
        } else {
            b"closed"
        });
        let request = self.script(PYTHON, LAUNCH, &header, timeout_ms);
        let response = self.send(&request).await?;
        match response.status {
            200 => (),
            404 => return Err(self.missing(WorkspacesErrorKind::Other, "command").await),
            _ => return Err(response.failure("run command").await),
        }
        let mut reader = Reader {
            response,
            buffer: Vec::new(),
        };
        let writable = match reader.line().await.map_err(other)?.as_deref() {
            Some(b"ready") => command.pipe_stdin,
            Some(_) => return Err(other("Sprites launcher did not start".into())),
            None => false,
        };
        Ok(Child::new(Session {
            writable: Cell::new(writable),
            transport: Transport::Http(Http {
                sprite: self,
                key,
                timeout_ms,
                output: Cell::new(Some(reader)),
            }),
        }))
    }
}

#[expect(
    clippy::future_not_send,
    reason = "the Wasm guest runs both directions on one thread"
)]
impl Http {
    async fn next(&self) -> Result<ProcessEvent, String> {
        let mut reader = self.output.take().ok_or("output closed or busy")?;
        let Some(line) = reader.line().await? else {
            return reader.service_exit().await;
        };
        let event = parse(&line)?;
        if matches!(event, ProcessEvent::Exit(_)) {
            reader.finish().await?;
        } else {
            self.output.set(Some(reader));
        }
        Ok(event)
    }

    async fn write(&self, kind: u8, bytes: &[u8]) -> Result<(), String> {
        let data = [self.key.as_bytes(), &[b'\n', kind], bytes].concat();
        let request = self.sprite.script(PYTHON, SEND, &data, self.timeout_ms);
        let response = self.sprite.send(&request).await.map_err(|e| e.message)?;
        if response.status != 200 {
            return Err(response.failure("write stdin").await.message);
        }
        let mut reader = Reader {
            response,
            buffer: Vec::new(),
        };
        if reader.line().await?.as_deref() != Some(b"sent") {
            return Err("Sprites did not acknowledge stdin".into());
        }
        reader.finish().await
    }
}

#[expect(
    clippy::future_not_send,
    reason = "the Wasm guest runs both directions on one thread"
)]
impl GuestChild for Session {
    async fn send(&self, data: Option<Vec<u8>>) -> Result<(), String> {
        if !self.writable.replace(false) {
            return Err("stdin closed or busy".into());
        }
        match (&self.transport, &data) {
            (Transport::WebSocket(exec), _) => exec.send(data.as_deref()).await?,
            (Transport::Http(http), Some(bytes)) => {
                for chunk in bytes.chunks(1024 * 1024) {
                    http.write(b'd', chunk).await?;
                }
            }
            (Transport::Http(http), None) => http.write(b'e', &[]).await?,
        }
        self.writable.set(data.is_some());
        Ok(())
    }

    async fn next(&self) -> Result<ProcessEvent, String> {
        match &self.transport {
            Transport::Http(http) => http.next().await,
            Transport::WebSocket(exec) => exec.next().await,
        }
    }
}

// The HTTP exec envelope can split or coalesce records. Only stdout carries data,
// and base64 keeps the envelope's channel tags out of the records.
struct Reader {
    response: Response,
    buffer: Vec<u8>,
}

impl Reader {
    /// Returns None for an exec diagnostic on the wrapper's stderr.
    async fn line(&mut self) -> Result<Option<Vec<u8>>, String> {
        loop {
            if self.buffer.first() == Some(&2) {
                return Ok(None);
            }
            if let Some(line) = record(&mut self.buffer)? {
                if line == b"." {
                    continue;
                }
                return Ok(Some(line));
            }
            let (status, bytes) = self.response.body.read(Vec::with_capacity(16 * 1024)).await;
            if bytes.is_empty() && matches!(status, StreamResult::Dropped) {
                return Err("Sprites exec ended before the next record".into());
            }
            let end = bytes
                .iter()
                .position(|&byte| byte == 3)
                .unwrap_or(bytes.len());
            let (output, status) = bytes.split_at(end);
            self.buffer
                .extend(output.iter().copied().filter(|&byte| byte != 1));
            self.buffer.extend_from_slice(status);
        }
    }

    async fn service_exit(mut self) -> Result<ProcessEvent, String> {
        self.buffer
            .extend(self.response.read(4096).await.map_err(|e| e.message)?);
        let output = crate::exec::parse(&self.buffer).map_err(|e| e.message)?;
        if !matches!(output.exit, WorkspaceExit::TimedOut) {
            return Err("unexpected Sprites exec diagnostic".into());
        }
        Ok(ProcessEvent::Exit(output.exit))
    }

    async fn finish(mut self) -> Result<(), String> {
        self.buffer
            .extend(self.response.read(16).await.map_err(|e| e.message)?);
        if self.buffer != [3, 0] {
            return Err("Sprites launcher failed or returned an invalid status".into());
        }
        Ok(())
    }
}

fn record(buffer: &mut Vec<u8>) -> Result<Option<Vec<u8>>, String> {
    let end = buffer.iter().position(|&byte| byte == b'\n');
    if end.unwrap_or(buffer.len()) > 64 * 1024 {
        return Err("oversized Sprites record".into());
    }
    let Some(end) = end else { return Ok(None) };
    let mut line = buffer.drain(..=end).collect::<Vec<_>>();
    line.pop();
    if let Some(reason) = line.strip_prefix(b"error ") {
        return Err(format!(
            "Sprites launcher failed: {}",
            String::from_utf8_lossy(reason)
        ));
    }
    Ok(Some(line))
}

fn parse(line: &[u8]) -> Result<ProcessEvent, String> {
    const INVALID: &str = "invalid Sprites command record";
    let (tag, value) = str::from_utf8(line)
        .ok()
        .and_then(|s| s.split_once(' '))
        .ok_or(INVALID)?;
    let channel = match tag {
        "1" => OutputChannel::Stdout,
        "2" => OutputChannel::Stderr,
        "exit" => {
            return Ok(ProcessEvent::Exit(match value.parse::<u16>() {
                Ok(256) => WorkspaceExit::TimedOut,
                Ok(code @ 0..=255) => WorkspaceExit::Code(i32::from(code)),
                _ => return Err(INVALID.into()),
            }));
        }
        _ => return Err(INVALID.into()),
    };
    if let Some(count) = value.strip_prefix('-') {
        let count = count
            .parse::<u64>()
            .ok()
            .filter(|&n| n > 0)
            .ok_or(INVALID)?;
        return Ok(ProcessEvent::Omitted((channel, count)));
    }
    let bytes = STANDARD.decode(value).map_err(|_| INVALID)?;
    Ok(match channel {
        OutputChannel::Stdout => ProcessEvent::Stdout(bytes),
        OutputChannel::Stderr => ProcessEvent::Stderr(bytes),
    })
}
