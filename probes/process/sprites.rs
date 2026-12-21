//! Extra export on the scratch build only. Assumes an already open named Sprite.

use super::{Sprite, key, query};
use crate::{
    Sprites,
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
    version: Option<String>,
}

#[expect(clippy::unused_async_trait_impl, reason = "matches the WIT export")]
impl Guest for Sprites {
    async fn run(target: String, cmd: Command, stdin: StreamReader<Input>) -> StreamReader<Item> {
        let (mut writer, reader) = bindings::wit_stream::new();
        drop(wit_bindgen::spawn_local(async move {
            let result = run(&target, &cmd, stdin, &mut writer).await;
            writer.write_one(result.map(Event::Exit)).await;
        }));
        reader
    }
}

async fn run(
    target: &str,
    cmd: &Command,
    stdin: StreamReader<Input>,
    writer: &mut StreamWriter<Item>,
) -> Result<u8, String> {
    let target: Target = serde_json::from_str(target).map_err(|e| e.to_string())?;
    let config = crate::Config::parse(&target.workspace).map_err(|e| e.message)?;
    let sprite = Sprite::new(config.sprite.ok_or("missing sprite")?, None);
    let mut args = vec![("cmd", cmd.program.as_str())];
    args.extend(cmd.args.iter().map(|s| ("cmd", s.as_str())));
    let key = key().await.map_err(|e| e.message)?;
    let mut headers = vec![("authorization".into(), format!("Bearer {key}"))];
    match target.version.as_deref() {
        Some("2026-12-01") => headers.push(("sprites-api-version".into(), "2026-12-01".into())),
        None => args.extend([("path", cmd.program.as_str()), ("stdin", "true")]),
        _ => return Err("unsupported version".into()),
    }
    let url = format!("{}{}/exec?{}", target.origin, sprite.path(), query(&args));
    let (socket, capabilities) =
        websocket::connect(url, headers, "x-sprite-capabilities".into()).await?;
    let signal = if target.version.is_some() {
        session(socket.receive().await?)?;
        true
    } else {
        capabilities.is_some_and(|s| s.split(',').any(|cap| cap.trim() == "signal"))
    };
    let upload = send(&socket, stdin, signal);
    let download = receive(&socket, writer, target.version.is_none());
    match select(core::pin::pin!(upload), core::pin::pin!(download)).await {
        Either::Left((result, output)) => {
            result?;
            output.await
        }
        Either::Right((result, _)) => result,
    }
}

fn session(message: Message) -> Result<(), String> {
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

async fn send(socket: &Socket, mut stdin: StreamReader<Input>, signal: bool) -> Result<(), String> {
    let mut open = true;
    loop {
        match stdin.next().await {
            Some(Input::Data(bytes)) if open => {
                for chunk in bytes.chunks(32 * 1024) {
                    socket.send(Message::Binary([&[0], chunk].concat())).await?;
                }
            }
            Some(Input::Eof) if open => {
                socket.send(Message::Binary(vec![4])).await?;
                open = false;
            }
            Some(Input::Kill) | None => {
                if !signal {
                    return Err("no WebSocket signal capability; process may still run".into());
                }
                return socket
                    .send(Message::Text(r#"{"type":"signal","signal":"KILL"}"#.into()))
                    .await;
            }
            Some(_) => return Err("stdin already closed".into()),
        }
    }
}

async fn receive(
    socket: &Socket,
    writer: &mut StreamWriter<Item>,
    legacy: bool,
) -> Result<u8, String> {
    loop {
        let event = match socket.receive().await? {
            Message::Text(s) if legacy && s.starts_with("control:") => continue,
            text @ Message::Text(_) if legacy => {
                session(text)?;
                continue;
            }
            Message::Text(_) => return Err("unexpected exec control".into()),
            Message::Binary(bytes) => match bytes.as_slice() {
                [1, data @ ..] => Event::Stdout(data.to_vec()),
                [2, data @ ..] => Event::Stderr(data.to_vec()),
                [3, status] => return Ok(*status),
                _ => return Err("invalid exec message".into()),
            },
        };
        writer.write_one(Ok(event)).await;
    }
}
