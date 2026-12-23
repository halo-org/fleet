use super::{LAUNCH, ProcessEvent, Sprite};
use crate::{
    WorkspacesError, WorkspacesErrorKind,
    bindings::{
        exports::fleet::providers::children::GuestChild,
        fleet::probe::websocket::{self, ConnectError, Message, Socket},
        fleet::providers::credentials,
    },
    sprites::{AUTHORITY, CONNECTION, key, other, query, rejected},
};
use core::cell::Cell;

const START: &str = r#"IFS= read -r -d '' script && exec python3 -I -S -c "$script" stream"#;
const STOP: &str =
    r#"IFS= read -r -d '' script && IFS= read -r -d '' id && exec bash -c "$script" bash "$id""#;

#[derive(serde::Deserialize)]
struct Greeting {
    r#type: String,
    tty: bool,
    session_id: String,
}

pub struct Session {
    socket: Socket,
    writable: Cell<bool>,
    output: Cell<Option<Vec<u8>>>,
}

impl Sprite {
    async fn connect(&self, bootstrap: &str) -> Result<Socket, WorkspacesError> {
        let args = query(&[("cmd", "bash"), ("cmd", "-c"), ("cmd", bootstrap)]);
        let url = format!("wss://{AUTHORITY}{}/exec?{args}", self.path());
        if self.api_beta.as_deref() != Some("2026-12-01") {
            return Err(other("WebSocket probe requires Sprites 2".into()));
        }
        let token = key().await?;
        let headers = vec![
            ("authorization".into(), format!("Bearer {token}")),
            ("sprites-api-version".into(), "2026-12-01".into()),
        ];
        let socket = match websocket::connect(url, headers).await {
            Ok(socket) => socket,
            Err(ConnectError::Failure(message)) => return Err(other(message)),
            Err(ConnectError::Rejected((404, _))) => {
                return Err(crate::error(
                    WorkspacesErrorKind::NotFound,
                    "Sprite not found",
                ));
            }
            Err(ConnectError::Rejected((status, challenge))) => {
                if rejected(status, challenge.as_deref()) {
                    credentials::reject(CONNECTION.into(), Some(token), challenge)
                        .await
                        .map_err(other)?;
                }
                return Err(other(format!("WebSocket upgrade HTTP {status}")));
            }
        };
        let Message::Text(text) = socket.receive().await.map_err(other)? else {
            return Err(other("missing session_info".into()));
        };
        let info = serde_json::from_str::<Greeting>(&text)
            .map_err(|_| other("invalid session_info".into()))?;
        if info.r#type != "session_info" || info.tty || info.session_id.is_empty() {
            return Err(other("expected non-TTY session_info".into()));
        }
        Ok(socket)
    }

    pub(super) async fn launch(
        &self,
        header: &[u8],
        piped: bool,
    ) -> Result<Session, WorkspacesError> {
        let size = u32::try_from(header.len()).map_err(|_| other("command too large".into()))?;
        let socket = self.connect(START).await?;
        let input = [LAUNCH.as_bytes(), &[0], &size.to_be_bytes(), header].concat();
        write(&socket, &input).await.map_err(other)?;
        if !piped {
            eof(&socket).await.map_err(other)?;
        }
        let mut buffer = Vec::new();
        if line(&socket, &mut buffer).await.map_err(other)? != b"ready" {
            return Err(other("Sprites launcher did not start".into()));
        }
        Ok(Session {
            socket,
            writable: Cell::new(piped),
            output: Cell::new(Some(buffer)),
        })
    }

    pub async fn cancel(&self, id: &str) -> Result<(), WorkspacesError> {
        let socket = match self.connect(STOP).await {
            Err(WorkspacesError {
                kind: WorkspacesErrorKind::NotFound,
                ..
            }) => return Ok(()),
            result => result?,
        };
        let input = [crate::exec::CANCEL.as_bytes(), &[0], id.as_bytes(), &[0]].concat();
        write(&socket, &input).await.map_err(other)?;
        eof(&socket).await.map_err(other)?;
        finish(&socket).await.map_err(other)
    }
}

async fn write(socket: &Socket, bytes: &[u8]) -> Result<(), String> {
    for chunk in bytes.chunks(32 * 1024) {
        socket.send(Message::Binary([&[0], chunk].concat())).await?;
    }
    Ok(())
}

async fn eof(socket: &Socket) -> Result<(), String> {
    socket.send(Message::Binary(vec![4])).await
}

async fn binary(socket: &Socket) -> Result<Vec<u8>, String> {
    match socket.receive().await? {
        Message::Binary(bytes) => Ok(bytes),
        Message::Text(_) => Err("unexpected exec control".into()),
    }
}

fn diagnostic(bytes: &[u8]) -> String {
    let bytes = bytes.get(..4096).unwrap_or(bytes);
    format!(
        "Sprites wrapper failed: {}",
        String::from_utf8_lossy(bytes).trim()
    )
}

async fn finish(socket: &Socket) -> Result<(), String> {
    let mut stderr = Vec::new();
    loop {
        match binary(socket).await?.as_slice() {
            [2, data @ ..] => {
                stderr.extend(data.iter().take(4096_usize.saturating_sub(stderr.len())));
            }
            [3, 0] => return Ok(()),
            [3, _] if !stderr.is_empty() => return Err(diagnostic(&stderr)),
            [3, code] => return Err(format!("Sprites wrapper exited {code}")),
            _ => return Err("invalid Sprites wrapper status".into()),
        }
    }
}

async fn line(socket: &Socket, buffer: &mut Vec<u8>) -> Result<Vec<u8>, String> {
    loop {
        let end = buffer.iter().position(|&b| b == b'\n');
        if end.unwrap_or(buffer.len()) > 64 * 1024 {
            return Err("oversized Sprites record".into());
        }
        if let Some(end) = end {
            let mut line = buffer.drain(..=end).collect::<Vec<_>>();
            line.pop();
            if let Some(reason) = line.strip_prefix(b"error ") {
                return Err(format!(
                    "Sprites launcher failed: {}",
                    String::from_utf8_lossy(reason)
                ));
            }
            if line != b"." {
                return Ok(line);
            }
        } else {
            match binary(socket).await?.as_slice() {
                [1, bytes @ ..] => buffer.extend_from_slice(bytes),
                [2, bytes @ ..] => return Err(diagnostic(bytes)),
                _ => return Err("invalid or premature exec status".into()),
            }
        }
    }
}

#[expect(clippy::future_not_send, reason = "single-threaded Wasm guest")]
impl GuestChild for Session {
    async fn send(&self, data: Option<Vec<u8>>) -> Result<(), String> {
        if !self.writable.replace(false) {
            return Err("stdin closed or busy".into());
        }
        if let Some(bytes) = data {
            write(&self.socket, &bytes).await?;
            self.writable.set(true);
        } else {
            eof(&self.socket).await?;
        }
        Ok(())
    }

    async fn next(&self) -> Result<ProcessEvent, String> {
        let mut buffer = self.output.take().ok_or("output closed or busy")?;
        let event = super::parse(&line(&self.socket, &mut buffer).await?)?;
        if matches!(event, ProcessEvent::Exit(_)) {
            if !buffer.is_empty() {
                return Err("extra output after exit".into());
            }
            finish(&self.socket).await?;
        } else {
            self.output.set(Some(buffer));
        }
        Ok(event)
    }
}
