//! Direct non-TTY exec for public fixture argv on a pre-opened Sprite.

use super::{Sprite, key, query};
use crate::{
    Sprites, WorkspaceExit, WorkspacesError, WorkspacesErrorKind,
    bindings::{
        exports::fleet::providers::children::{Child, Guest, GuestChild},
        fleet::{
            probe::websocket::{self, Message, Socket},
            providers::types::{ProcessEvent, WorkspaceCommand},
        },
    },
};
use core::cell::Cell;

impl Guest for Sprites {
    type Child = Session;
}

pub struct Session {
    socket: Socket,
    legacy: bool,
    writable: Cell<bool>,
}

impl Sprite {
    pub async fn spawn(&self, command: WorkspaceCommand) -> Result<Child, WorkspacesError> {
        let mut args = vec![("cmd", command.program.as_str())];
        args.extend(command.args.iter().map(|s| ("cmd", s.as_str())));
        let mut headers = vec![("authorization".into(), format!("Bearer {}", key().await?))];
        match self.api_beta.as_deref() {
            None => args.extend([("path", command.program.as_str()), ("stdin", "true")]),
            Some("2026-12-01") => headers.push(("sprites-api-version".into(), "2026-12-01".into())),
            Some(_) => {
                return Err(crate::error(
                    WorkspacesErrorKind::InvalidConfiguration,
                    "unsupported exec profile",
                ));
            }
        }
        let path = format!("{}/exec?{}", self.path(), query(&args));
        let error = |message| crate::error(WorkspacesErrorKind::Other, message);
        let socket = websocket::connect(path, headers).await.map_err(error)?;
        let legacy = self.api_beta.is_none();
        if !legacy {
            session_info(socket.receive().await.map_err(error)?).map_err(error)?;
        }
        Ok(Child::new(Session {
            socket,
            legacy,
            writable: Cell::new(true),
        }))
    }
}

fn session_info(message: Message) -> Result<(), String> {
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
    Ok(())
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
        if let Some(bytes) = data {
            for chunk in bytes.chunks(32 * 1024) {
                self.socket
                    .send(Message::Binary([&[0], chunk].concat()))
                    .await?;
            }
            self.writable.set(true);
        } else {
            self.socket.send(Message::Binary(vec![4])).await?;
        }
        Ok(())
    }

    async fn next(&self) -> Result<ProcessEvent, String> {
        loop {
            match self.socket.receive().await? {
                Message::Text(s) if self.legacy && s.starts_with("control:") => (),
                text @ Message::Text(_) if self.legacy => session_info(text)?,
                Message::Text(_) => return Err("unexpected exec control".into()),
                Message::Binary(bytes) => {
                    return match bytes.as_slice() {
                        [1, data @ ..] => Ok(ProcessEvent::Stdout(data.to_vec())),
                        [2, data @ ..] => Ok(ProcessEvent::Stderr(data.to_vec())),
                        [3, status] => {
                            Ok(ProcessEvent::Exit(WorkspaceExit::Code(i32::from(*status))))
                        }
                        _ => Err("invalid exec message".into()),
                    };
                }
            }
        }
    }
}
