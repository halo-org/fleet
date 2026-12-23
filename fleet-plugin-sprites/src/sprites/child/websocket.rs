use super::{LAUNCH, ProcessEvent, Sprite};
use crate::{
    WorkspacesError, WorkspacesErrorKind,
    bindings::{
        fleet::providers::{
            credentials,
            websockets::{self, Fault, Message, Socket},
        },
        wasi::clocks::monotonic_clock,
    },
    sprites::{AUTHORITY, CONNECTION, SECOND, key, other, query, rejected},
};
use core::{cell::Cell, pin::pin};
use futures_util::future::{self, Either};

const START: &str = r#"IFS= read -r -d '' script && exec python3 -I -S -c "$script" stream"#;
const STOP: &str =
    r#"IFS= read -r -d '' script && IFS= read -r -d '' id && exec bash -c "$script" bash "$id""#;

#[derive(serde::Deserialize)]
struct Greeting {
    r#type: String,
    tty: bool,
    session_id: String,
}

pub(super) struct Exec {
    socket: Socket,
    output: Cell<Option<Vec<u8>>>,
}

impl Sprite {
    async fn connect(&self, version: &str, bootstrap: &str) -> Result<Socket, WorkspacesError> {
        let args = query(&[("cmd", "bash"), ("cmd", "-c"), ("cmd", bootstrap)]);
        let url = format!("wss://{AUTHORITY}{}/exec?{args}", self.path());
        let token = key().await?;
        let headers = vec![
            ("authorization".into(), format!("Bearer {token}")),
            ("sprites-api-version".into(), version.into()),
        ];
        let socket = match websockets::connect(url, headers).await {
            Ok(socket) => socket,
            Err(Fault::Rejected(response)) => {
                if response.status == 404 {
                    return Err(crate::error(
                        WorkspacesErrorKind::NotFound,
                        "Sprite not found",
                    ));
                }
                if rejected(response.status, response.challenge.as_deref()) {
                    credentials::reject(CONNECTION.into(), Some(token), response.challenge)
                        .await
                        .map_err(other)?;
                }
                return Err(other(format!(
                    "Sprites WebSocket upgrade returned HTTP {}",
                    response.status
                )));
            }
            Err(error) => return Err(other(fault(error))),
        };
        let Message::Text(text) = io(socket.receive()).await.map_err(other)? else {
            return Err(other("missing Sprites session_info".into()));
        };
        let info = serde_json::from_str::<Greeting>(&text)
            .map_err(|_| other("invalid Sprites session_info".into()))?;
        if info.r#type != "session_info" || info.tty || info.session_id.is_empty() {
            return Err(other("expected non-TTY Sprites session_info".into()));
        }
        Ok(socket)
    }

    pub(super) async fn launch_session(
        &self,
        version: &str,
        header: &[u8],
        piped: bool,
    ) -> Result<Exec, WorkspacesError> {
        let size = u32::try_from(header.len()).map_err(|_| other("command too large".into()))?;
        let socket = self.connect(version, START).await?;
        let input = [LAUNCH.as_bytes(), &[0], &size.to_be_bytes(), header].concat();
        write(&socket, &input).await.map_err(other)?;
        if !piped {
            eof(&socket).await.map_err(other)?;
        }
        let mut buffer = Vec::new();
        if line(&socket, &mut buffer).await.map_err(other)? != b"ready" {
            return Err(other("Sprites launcher did not start".into()));
        }
        Ok(Exec {
            socket,
            output: Cell::new(Some(buffer)),
        })
    }

    pub async fn cancel_session(&self, version: &str, id: &str) -> Result<(), WorkspacesError> {
        let socket = match self.connect(version, STOP).await {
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

#[expect(
    clippy::future_not_send,
    reason = "the Wasm guest runs both directions on one thread"
)]
impl Exec {
    pub(super) async fn send(&self, data: Option<&[u8]>) -> Result<(), String> {
        match data {
            Some(bytes) => write(&self.socket, bytes).await,
            None => eof(&self.socket).await,
        }
    }

    pub(super) async fn next(&self) -> Result<ProcessEvent, String> {
        let mut buffer = self.output.take().ok_or("output closed or busy")?;
        let event = super::parse(&line(&self.socket, &mut buffer).await?)?;
        if matches!(event, ProcessEvent::Exit(_)) {
            if !buffer.is_empty() {
                return Err("extra Sprites output after exit".into());
            }
            finish(&self.socket).await?;
        } else {
            self.output.set(Some(buffer));
        }
        Ok(event)
    }
}

fn fault(error: Fault) -> String {
    let reason = match error {
        Fault::Denied => "access denied. Approve wss://api.sprites.dev in websockets",
        Fault::InvalidRequest => "invalid request",
        Fault::Rejected(response) => {
            return format!("Sprites WebSocket rejected: HTTP {}", response.status);
        }
        Fault::Timeout => "timed out",
        Fault::Busy => "busy",
        Fault::TooLarge => "message too large",
        Fault::Closed(Some(status)) => {
            let detail = match status.reason.as_str() {
                "token expired" => ": token expired",
                "sprite_restarting" => ": Sprite restarting",
                "server_restarting" => ": server restarting",
                "sprite_not_running" => ": Sprite not running",
                _ => "",
            };
            return format!("Sprites WebSocket closed with code {}{detail}", status.code);
        }
        Fault::Closed(None) => "closed",
        Fault::Transport => "transport failed",
    };
    format!("Sprites WebSocket {reason}")
}

// The supervisor sends keepalives even for silent commands. A transport stall
// is not a command timeout and does not establish whether the process exited.
async fn io<T>(operation: impl Future<Output = Result<T, Fault>>) -> Result<T, String> {
    let timer = monotonic_clock::wait_for(60 * SECOND);
    match future::select(pin!(operation), pin!(timer)).await {
        Either::Left((result, _)) => result.map_err(fault),
        Either::Right(((), _)) => Err(fault(Fault::Timeout)),
    }
}

async fn write(socket: &Socket, bytes: &[u8]) -> Result<(), String> {
    for chunk in bytes.chunks(32 * 1024) {
        io(socket.send(Some(Message::Binary([&[0], chunk].concat())))).await?;
    }
    Ok(())
}

async fn eof(socket: &Socket) -> Result<(), String> {
    io(socket.send(Some(Message::Binary(vec![4])))).await
}

async fn binary(socket: &Socket) -> Result<Vec<u8>, String> {
    match io(socket.receive()).await? {
        Message::Binary(bytes) => Ok(bytes),
        Message::Text(_) => Err("unexpected Sprites exec control".into()),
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
    match binary(socket).await?.as_slice() {
        [3, 0] => Ok(()),
        [3, code] => Err(format!("Sprites wrapper exited {code}")),
        [2, data @ ..] => Err(diagnostic(data)),
        _ => Err("invalid Sprites wrapper status".into()),
    }
}

async fn line(socket: &Socket, buffer: &mut Vec<u8>) -> Result<Vec<u8>, String> {
    loop {
        if let Some(line) = super::record(buffer)? {
            if line == b"." {
                continue;
            }
            return Ok(line);
        }
        match binary(socket).await?.as_slice() {
            [1, bytes @ ..] => buffer.extend_from_slice(bytes),
            [2, bytes @ ..] => return Err(diagnostic(bytes)),
            _ => return Err("invalid or premature Sprites exec status".into()),
        }
    }
}
