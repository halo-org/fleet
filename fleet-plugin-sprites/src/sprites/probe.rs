//! Scratch transport, not registered by Fleet. One preselected open sprite.

use super::{Method, Request, Timeouts, client, consume, key, prepare, query};
use crate::{
    Sprites,
    bindings::{
        self,
        exports::fleet::probe::backend::Guest,
        fleet::probe::wire::{Command, Event},
    },
};
use futures_util::future::{Either, select};
use wit_bindgen::{StreamReader, StreamResult, StreamWriter};

const RUN: &str = include_str!("../../../probes/process/run.sh");
type Item = Result<Event, String>;

enum Input {
    Fixed(Vec<u8>),
    Duplex(StreamReader<Vec<u8>>),
}

#[expect(clippy::unused_async_trait_impl, reason = "matches the WIT exports")]
impl Guest for Sprites {
    async fn fixed(target: String, id: String, cmd: Command, input: Vec<u8>) -> StreamReader<Item> {
        start(&target, &id, &cmd, Input::Fixed(input))
    }

    async fn duplex(
        target: String,
        id: String,
        cmd: Command,
        input: StreamReader<Vec<u8>>,
    ) -> StreamReader<Item> {
        start(&target, &id, &cmd, Input::Duplex(input))
    }

    async fn cancel(target: String, id: String) -> Result<(), String> {
        let path = path(&target, crate::exec::CANCEL, &id, None)?;
        match send(path, Input::Fixed(Vec::new()), None).await? {
            0 => Ok(()),
            code => Err(format!("cancel exited {code}")),
        }
    }
}

fn start(target: &str, id: &str, cmd: &Command, input: Input) -> StreamReader<Item> {
    let path = path(target, RUN, id, Some(cmd));
    let (mut writer, reader) = bindings::wit_stream::new();
    drop(wit_bindgen::spawn_local(async move {
        let event = match path {
            Ok(path) => send(path, input, Some(&mut writer)).await.map(Event::Exit),
            Err(e) => Err(e),
        };
        writer.write_one(event).await;
    }));
    reader
}

fn path(target: &str, script: &str, id: &str, cmd: Option<&Command>) -> Result<String, String> {
    let config = crate::Config::parse(target).map_err(|e| e.message)?;
    let sprite = crate::Sprite::new(config.sprite.ok_or("expected named sprite")?, None);
    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) {
        return Err("bad ID".into());
    }
    let mut args = vec![
        ("cmd", "bash"),
        ("cmd", "-c"),
        ("cmd", script),
        ("cmd", "bash"),
        ("cmd", id),
        ("frames", "length"),
        ("stdin", "true"),
    ];
    if let Some(cmd) = cmd {
        args.push(("cmd", &cmd.program));
        args.extend(cmd.args.iter().map(|s| ("cmd", s.as_str())));
    }
    Ok(format!("{}/exec?{}", sprite.path(), query(&args)))
}

async fn send(
    path: String,
    input: Input,
    mut output: Option<&mut StreamWriter<Item>>,
) -> Result<u8, String> {
    let mut request = Request::new(Method::Post, path);
    request.content_type = Some("application/octet-stream");
    request.timeouts = Some(Timeouts {
        first_byte: 5 * super::SECOND,
        between_bytes: 5 * super::SECOND,
    });
    let (mut body, contents) = bindings::wit_stream::new();
    let key = key().await.map_err(|e| e.message)?;
    let http = prepare(&request, None, &key, contents).map_err(|e| e.message)?;
    let upload = async move {
        match input {
            Input::Fixed(data) => {
                if !body.write_all(data).await.is_empty() {
                    return Err("short input".to_owned());
                }
            }
            Input::Duplex(mut data) => {
                while let Some(chunk) = data.next().await {
                    if !body.write_all(chunk).await.is_empty() {
                        return Err("short input".to_owned());
                    }
                }
            }
        }
        drop(body);
        Ok(())
    };
    let download = async {
        let response = client::send(http).await.map_err(|e| format!("send: {e}"))?;
        if response.get_status_code() != 200 {
            return Err(format!("HTTP {}", response.get_status_code()));
        }
        if response.get_headers().get("sprites-exec-frames") != [b"length"] {
            return Err("no framing; command may have run".into());
        }
        let mut response = consume(Ok(response)).map_err(|e| e.message)?;
        let mut bytes = Vec::new();
        let mut exit = None;
        loop {
            let (status, chunk) = response.body.read(Vec::with_capacity(16384)).await;
            bytes.extend(chunk);
            while let Some(frame) = decode(&mut bytes)? {
                if exit.is_some() {
                    return Err("output after exit".into());
                }
                if let Event::Exit(code) = frame {
                    exit = Some(code);
                } else if let Some(writer) = output.as_mut()
                    && writer.write_one(Ok(frame)).await.is_some()
                {
                    return Err("reader dropped".into());
                }
            }
            if matches!(status, StreamResult::Dropped) {
                break;
            }
        }
        drop(response.body);
        response.trailers.await.map_err(|e| format!("body: {e}"))?;
        if !bytes.is_empty() {
            return Err("truncated frame".into());
        }
        exit.ok_or_else(|| "missing exit".into())
    };
    match select(core::pin::pin!(upload), core::pin::pin!(download)).await {
        Either::Left((result, output)) => {
            result?;
            output.await
        }
        Either::Right((result, _)) => Err(format!("exit {} before stdin EOF", result?)),
    }
}

fn decode(bytes: &mut Vec<u8>) -> Result<Option<Event>, String> {
    let &[id, a, b, c, d, ..] = bytes.as_slice() else {
        return Ok(None);
    };
    let size = u32::from_be_bytes([a, b, c, d]) as usize;
    if size > 1024 * 1024 {
        return Err("oversized frame".into());
    }
    let end = 5 + size;
    let Some(payload) = bytes.get(5..end) else {
        return Ok(None);
    };
    let event = match (id, payload) {
        (1, data) => Event::Stdout(data.to_vec()),
        (2, data) => Event::Stderr(data.to_vec()),
        (3, &[code]) => Event::Exit(code),
        _ => return Err("bad frame".into()),
    };
    bytes.drain(..end);
    Ok(Some(event))
}
