#![cfg_attr(
    not(test),
    expect(
        clippy::cfg_not_test,
        reason = "native tests substitute the Wasm imports"
    )
)]

#[cfg(test)]
mod tests;

use super::{LAUNCH, ProcessEvent, Sprite};
use crate::{
    WorkspacesError, WorkspacesErrorKind,
    bindings::fleet::providers::{
        credentials,
        websockets::{Fault, Message},
    },
    sprites::{AUTHORITY, CONNECTION, SECOND, other, query, rejected},
};
#[cfg(not(test))]
use crate::{
    bindings::{
        fleet::providers::websockets::{Socket, connect},
        wasi::clocks::monotonic_clock,
    },
    sprites::key,
};
use core::{cell::Cell, pin::pin};
use futures_util::future::{self, Either};
use sha2::{Digest as _, Sha256};
use std::sync::Arc;
#[cfg(test)]
use tests::{Socket, connect, key, monotonic_clock};

const START: &str = r#"IFS= read -r -d '' script && exec python3 -I -S -c "$script" stream"#;
const STOP: &str =
    r#"IFS= read -r -d '' script && IFS= read -r -d '' id && exec bash -c "$script" bash "$id""#;

#[derive(serde::Deserialize)]
struct Greeting {
    r#type: String,
    tty: bool,
    session_id: String,
}

pub(super) enum Stdin {
    Closed,
    Piped,
    Reattach,
}

pub(super) struct Exec {
    input: Cell<Option<Arc<Socket>>>,
    output: Cell<Option<Reader>>,
}

struct Reader {
    socket: Arc<Socket>,
    buffer: Vec<u8>,
    offset: u64,
    resume: Option<Resume>,
}

struct Resume {
    url: String,
    version: String,
    session: String,
    credential: [u8; 32],
    digest: Vec<u8>,
    next_attempt: u64,
}

impl Stdin {
    pub(super) const fn piped(reattach: bool, timeout_ms: Option<u64>) -> Self {
        if reattach && timeout_ms.is_none() {
            Self::Reattach
        } else {
            Self::Piped
        }
    }
}

impl Sprite {
    async fn open(
        &self,
        version: &str,
        bootstrap: &str,
        token: String,
    ) -> Result<Socket, WorkspacesError> {
        let args = query(&[("cmd", "bash"), ("cmd", "-c"), ("cmd", bootstrap)]);
        let url = format!("wss://{AUTHORITY}{}/exec?{args}", self.path());
        match connect(url, headers(version, &token)).await {
            Ok(socket) => Ok(socket),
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
                Err(other(format!(
                    "Sprites WebSocket upgrade returned HTTP {}",
                    response.status
                )))
            }
            Err(error) => Err(other(fault(error))),
        }
    }

    pub(super) async fn launch_session(
        &self,
        version: &str,
        mut header: Vec<u8>,
        stdin: Stdin,
    ) -> Result<Exec, WorkspacesError> {
        header.extend_from_slice(match stdin {
            Stdin::Closed => b"closed",
            Stdin::Piped => b"piped",
            Stdin::Reattach => b"reattach",
        });
        let size = u32::try_from(header.len()).map_err(|_| other("command too large".into()))?;
        let token = key().await?;
        let credential = Sha256::digest(&token).into();
        let socket = self.open(version, START, token).await?;
        let session = greeting(&socket).await.map_err(other)?;
        if matches!(stdin, Stdin::Reattach) && (session.trim().is_empty() || session.len() > 128) {
            return Err(other("invalid Sprites session ID".into()));
        }
        let input = [LAUNCH.as_bytes(), &[0], &size.to_be_bytes(), &header].concat();
        write(&socket, &input).await.map_err(other)?;
        if matches!(stdin, Stdin::Closed) {
            eof(&socket).await.map_err(other)?;
        }
        let mut reader = Reader {
            socket: Arc::new(socket),
            buffer: Vec::new(),
            offset: 0,
            resume: None,
        };
        let ready = reader
            .line()
            .await
            .map_err(|error| other(error.message()))?;
        if matches!(stdin, Stdin::Reattach) {
            let digest = ready
                .strip_prefix(b"ready ")
                .filter(|seed| seed.len() == 64 && seed.iter().all(u8::is_ascii_hexdigit))
                .ok_or_else(|| other("missing Sprites output seed".into()))?;
            reader.resume = Some(Resume {
                url: format!("wss://{AUTHORITY}{}/exec", self.path()),
                version: version.into(),
                session,
                credential,
                digest: digest.to_vec(),
                next_attempt: 0,
            });
        } else if ready != b"ready" {
            return Err(other("Sprites launcher did not start".into()));
        }
        Ok(Exec {
            input: Cell::new(Some(reader.socket.clone())),
            output: Cell::new(Some(reader)),
        })
    }

    pub async fn cancel_session(&self, version: &str, id: &str) -> Result<(), WorkspacesError> {
        let socket = match self.open(version, STOP, key().await?).await {
            Err(WorkspacesError {
                kind: WorkspacesErrorKind::NotFound,
                ..
            }) => return Ok(()),
            result => result?,
        };
        greeting(&socket).await.map_err(other)?;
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
        let socket = self.input.take().ok_or("Sprites stdin unavailable")?;
        if let Some(bytes) = data {
            write(&socket, bytes).await?;
            self.input.set(Some(socket));
            Ok(())
        } else {
            eof(&socket).await
        }
    }

    pub(super) async fn next(&self) -> Result<ProcessEvent, String> {
        let mut reader = self.output.take().ok_or("output closed or busy")?;
        let event = loop {
            let line = match reader.line().await {
                Ok(line) => line,
                Err(ReadError::Receive(error)) => self.recover(&mut reader, error).await?,
                Err(ReadError::Invalid(message)) => return Err(message),
            };
            if line != b"." {
                break super::parse(&line)?;
            }
        };
        if matches!(event, ProcessEvent::Exit(_)) {
            if !reader.buffer.is_empty() {
                return Err("extra Sprites output after exit".into());
            }
            finish(&reader.socket).await?;
        } else {
            self.output.set(Some(reader));
        }
        Ok(event)
    }

    async fn recover(&self, reader: &mut Reader, error: Fault) -> Result<Vec<u8>, String> {
        let disconnected = matches!(&error, Fault::Transport)
            || matches!(&error, Fault::Closed(Some(status)) if matches!(status.code, 1012 | 1013));
        let reason = format!("{} reading at output byte {}", fault(error), reader.offset);
        let Some(mut resume) = reader.resume.take() else {
            return Err(reason);
        };
        if !disconnected || monotonic_clock::now() < resume.next_attempt {
            return Err(reason);
        }
        // The writer holds this socket until the whole send has flushed. It
        // never returns it after EOF, a failed write or a cancelled send.
        if self.input.take().is_none() {
            return Err(format!("{reason}; stdin not idle"));
        }
        let timer = monotonic_clock::wait_for(20 * SECOND);
        let attempt = async {
            reader.socket = Arc::new(resume.attach(reader.offset).await?);
            resume.next_attempt = monotonic_clock::now().saturating_add(60 * SECOND);
            reader.resume = Some(resume);
            reader.line().await.map_err(ReadError::message)
        };
        let line = match future::select(pin!(timer), pin!(attempt)).await {
            Either::Left(_) => return Err(format!("{reason}; reattach timed out")),
            Either::Right((result, _)) => {
                result.map_err(|e| format!("{reason}; reattach failed: {e}"))?
            }
        };
        self.input.set(Some(reader.socket.clone()));
        Ok(line)
    }
}

impl Resume {
    async fn attach(&self, offset: u64) -> Result<Socket, String> {
        let token = key().await.map_err(|_| "Sprites credential unavailable")?;
        if Sha256::digest(&token).as_slice() != self.credential {
            return Err("Sprites credential changed".into());
        }
        let args = query(&[
            ("id", &self.session),
            ("output_offset", &offset.to_string()),
        ]);
        let socket = connect(
            format!("{}?{args}", self.url),
            headers(&self.version, &token),
        )
        .await
        .map_err(fault)?;
        if greeting(&socket).await? != self.session {
            return Err("Sprites session mismatch".into());
        }
        Ok(socket)
    }

    fn verify(&mut self, line: &[u8]) -> Result<Vec<u8>, String> {
        const GAP: &str = "discontinuous Sprites output";
        let (digest, data) = line.split_at_checked(64).ok_or(GAP)?;
        let data = data.strip_prefix(b" ").ok_or(GAP)?;
        let hash = Sha256::new()
            .chain_update(&self.digest)
            .chain_update(data)
            .chain_update(b"\n")
            .finalize();
        if digest != format!("{hash:x}").as_bytes() {
            return Err(GAP.into());
        }
        self.digest = digest.to_vec();
        Ok(data.to_vec())
    }
}

fn headers(version: &str, token: &str) -> Vec<(String, String)> {
    vec![
        ("authorization".into(), format!("Bearer {token}")),
        ("sprites-api-version".into(), version.into()),
    ]
}

async fn greeting(socket: &Socket) -> Result<String, String> {
    let Message::Text(text) = io(socket.receive()).await.map_err(fault)? else {
        return Err("missing Sprites session_info".into());
    };
    let info =
        serde_json::from_str::<Greeting>(&text).map_err(|_| "invalid Sprites session_info")?;
    if info.r#type != "session_info" || info.tty || info.session_id.is_empty() {
        return Err("expected non-TTY Sprites session_info".into());
    }
    Ok(info.session_id)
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
async fn io<T>(operation: impl Future<Output = Result<T, Fault>>) -> Result<T, Fault> {
    let timer = monotonic_clock::wait_for(60 * SECOND);
    match future::select(pin!(operation), pin!(timer)).await {
        Either::Left((result, _)) => result,
        Either::Right(((), _)) => Err(Fault::Timeout),
    }
}

async fn write(socket: &Socket, bytes: &[u8]) -> Result<(), String> {
    for chunk in bytes.chunks(32 * 1024) {
        io(socket.send(Some(Message::Binary([&[0], chunk].concat()))))
            .await
            .map_err(fault)?;
    }
    Ok(())
}

async fn eof(socket: &Socket) -> Result<(), String> {
    io(socket.send(Some(Message::Binary(vec![4]))))
        .await
        .map_err(fault)
}

fn diagnostic(bytes: &[u8]) -> String {
    let bytes = bytes.get(..4096).unwrap_or(bytes);
    format!(
        "Sprites wrapper failed: {}",
        String::from_utf8_lossy(bytes).trim()
    )
}

async fn finish(socket: &Socket) -> Result<(), String> {
    let Message::Binary(bytes) = io(socket.receive()).await.map_err(fault)? else {
        return Err("unexpected Sprites exec control".into());
    };
    match bytes.as_slice() {
        [3, 0] => Ok(()),
        [3, code] => Err(format!("Sprites wrapper exited {code}")),
        [2, data @ ..] => Err(diagnostic(data)),
        _ => Err("invalid Sprites wrapper status".into()),
    }
}

enum ReadError {
    Receive(Fault),
    Invalid(String),
}

impl ReadError {
    fn message(self) -> String {
        match self {
            Self::Receive(error) => fault(error),
            Self::Invalid(message) => message,
        }
    }
}

impl Reader {
    async fn line(&mut self) -> Result<Vec<u8>, ReadError> {
        use ReadError::Invalid;
        loop {
            let record = super::record(&mut self.buffer).map_err(|message| {
                if self.resume.is_some() {
                    Invalid("invalid Sprites output".into())
                } else {
                    Invalid(message)
                }
            })?;
            if let Some(line) = record {
                if self.resume.is_none() && line == b"." {
                    continue;
                }
                return match &mut self.resume {
                    Some(resume) => resume.verify(&line).map_err(Invalid),
                    None => Ok(line),
                };
            }
            let message = io(self.socket.receive())
                .await
                .map_err(ReadError::Receive)?;
            let Message::Binary(bytes) = message else {
                return Err(Invalid("unexpected Sprites exec control".into()));
            };
            match bytes.as_slice() {
                [1, data @ ..] if !data.is_empty() || self.resume.is_none() => {
                    self.offset = self
                        .offset
                        .checked_add(data.len() as u64)
                        .ok_or_else(|| Invalid("Sprites offset overflow".into()))?;
                    self.buffer.extend_from_slice(data);
                }
                [2, data @ ..] if self.resume.is_none() => return Err(Invalid(diagnostic(data))),
                _ => return Err(Invalid("invalid or premature Sprites exec status".into())),
            }
        }
    }
}
