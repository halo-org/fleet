#[cfg(not(feature = "ws-probe"))]
mod http;
#[cfg(feature = "ws-probe")]
mod websocket;

use super::{Command, Sprite};
use crate::{
    Sprites, WorkspaceCommand, WorkspaceExit, WorkspacesError,
    bindings::{
        exports::fleet::providers::children::{Child, Guest},
        fleet::providers::types::{OutputChannel, ProcessEvent},
    },
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
#[cfg(not(feature = "ws-probe"))]
use http::Session;
#[cfg(feature = "ws-probe")]
use websocket::Session;

const LAUNCH: &str = include_str!("launch.py");

impl Guest for Sprites {
    type Child = Session;
}

impl Sprite {
    pub async fn spawn(
        self,
        command: WorkspaceCommand,
        cwd: &str,
    ) -> Result<Child, WorkspacesError> {
        #[cfg(not(feature = "ws-probe"))]
        let timeout_ms = self.timeout(command.timeout_ms);
        #[cfg(feature = "ws-probe")]
        let timeout_ms = command.timeout_ms;
        let key = command.id;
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
        header.extend_from_slice(if command.pipe_stdin {
            b"piped"
        } else {
            b"closed"
        });
        #[cfg(not(feature = "ws-probe"))]
        let session = self
            .launch(key, timeout_ms, header, command.pipe_stdin)
            .await?;
        #[cfg(feature = "ws-probe")]
        let session = self.launch(&header, command.pipe_stdin).await?;
        Ok(Child::new(session))
    }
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
