//! Offline experiment with Fleet's two octet-stream exec paths.

use super::{Method, Request, Response, Timeouts};
use crate::{
    Config, Sprite, Sprites, WorkspaceCommand,
    bindings::{
        self,
        exports::fleet::probe::backend::Guest,
        fleet::probe::wire::{Command, Event, Input},
    },
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use futures_util::future::{Either, select};
use wit_bindgen::{StreamReader, StreamResult, StreamWriter};

const RUN: &[u8] = include_bytes!("../../../probes/process/run.py");
const CONTROL: &[u8] = include_bytes!("../../../probes/process/control.py");
const BOOT: &str = "import sys\nb=sys.stdin.buffer.read()\nif len(b)!=int(sys.argv[2]): sys.exit(1)\nsource,payload=b.split(b'\\0',1)\nexec(source)";
const BLOCK: usize = 32768;
type Item = Result<Event, String>;

#[expect(clippy::unused_async_trait_impl, reason = "matches the WIT exports")]
impl Guest for Sprites {
    async fn fixed(target: String, id: String, cmd: Command, bytes: Vec<u8>) -> StreamReader<Item> {
        start(target, id, cmd, bytes, None)
    }

    async fn interactive(
        target: String,
        id: String,
        cmd: Command,
        stdin: StreamReader<Input>,
    ) -> StreamReader<Item> {
        start(target, id, cmd, Vec::new(), Some(stdin))
    }

    async fn cancel(target: String, id: String) -> Result<(), String> {
        let (_, sprite) = load(&target)?;
        let mut body = id.into_bytes();
        body.push(0);
        let mut response = sprite.post("cancel", CONTROL, body, 12_000).await?;
        if response.line().await? != "K" {
            return Err("no cancel acknowledgement".into());
        }
        response.finish().await
    }
}

fn load(target: &str) -> Result<(Config, Sprite), String> {
    let provider = crate::config::ProviderConfig::load()?;
    let config = Config::parse(target).map_err(|e| e.message)?;
    let name = config.sprite.clone().ok_or("expected named sprite")?;
    Ok((config, Sprite::new(name, provider.api_beta)))
}

fn start(
    target: String,
    id: String,
    cmd: Command,
    bytes: Vec<u8>,
    stdin: Option<StreamReader<Input>>,
) -> StreamReader<Item> {
    let (mut writer, reader) = bindings::wit_stream::new();
    drop(wit_bindgen::spawn_local(async move {
        let event = run(&target, id, cmd, bytes, stdin, &mut writer).await;
        writer.write_one(event).await;
    }));
    reader
}

async fn run(
    target: &str,
    id: String,
    cmd: Command,
    bytes: Vec<u8>,
    stdin: Option<StreamReader<Input>>,
    writer: &mut StreamWriter<Item>,
) -> Item {
    let (config, sprite) = load(target)?;
    let mut env = crate::workspaces::env(&config)
        .await
        .map_err(|e| e.message)?;
    env.extend(cmd.env);
    let cwd = crate::config::path(crate::config::HOME, cmd.cwd.as_deref().unwrap_or(""))
        .map_err(|e| e.message)?;
    let mut timeout = cmd.timeout_ms;
    if sprite.api_beta.is_some() {
        timeout = timeout.min(super::EXEC_TIMEOUT_MS.saturating_sub(super::REPORT_MS));
    }
    let command = WorkspaceCommand {
        id: id.clone(),
        program: cmd.program,
        args: cmd.args,
        cwd: None,
        env,
        stdin: bytes,
        timeout_ms: timeout,
        output_limit: u64::MAX,
    };
    let payload = crate::exec::body(command, &cwd).map_err(|e| e.message)?;
    let mode = if stdin.is_some() {
        "interactive"
    } else {
        "fixed"
    };
    let mut records = sprite.post(mode, RUN, payload, timeout).await?;
    if records.line().await? != "R" {
        return Err("missing ready".into());
    }
    let download = records.forward(writer);
    let Some(input) = stdin else {
        return download.await;
    };
    let upload = sprite.feed(&id, input);
    match select(core::pin::pin!(download), core::pin::pin!(upload)).await {
        Either::Left((result, _)) => result,
        Either::Right((result, output)) => {
            result?;
            output.await
        }
    }
}

impl Sprite {
    async fn feed(&self, id: &str, mut input: StreamReader<Input>) -> Result<(), String> {
        let mut seq = 0_u64;
        loop {
            let data = match input.next().await.ok_or("stdin abandoned")? {
                Input::Data(bytes) if bytes.is_empty() => continue,
                Input::Data(bytes) if bytes.len() <= BLOCK => bytes,
                Input::Data(_) => return Err("large stdin batch".into()),
                Input::Eof => Vec::new(),
            };
            let body = [id.as_bytes(), &[0], &seq.to_be_bytes(), &data].concat();
            let mut response = self.post("write", CONTROL, body, 12_000).await?;
            let ack = response.line().await?;
            response.finish().await?;
            match ack.as_str() {
                "C" => return Ok(()),
                "K" if data.is_empty() => return Ok(()),
                "K" => seq = seq.saturating_add(1),
                _ => return Err("no stdin acknowledgement".into()),
            }
        }
    }

    async fn post(
        &self,
        op: &str,
        source: &[u8],
        payload: Vec<u8>,
        timeout: u64,
    ) -> Result<Records, String> {
        if source.len().saturating_add(1).saturating_add(payload.len()) > super::EXEC_LIMIT {
            return Err("exec exceeds 10 MiB including wrapper".into());
        }
        let body = [source, &[0], &payload].concat();
        drop(payload);
        let query = super::query(&[
            ("cmd", "python3"),
            ("cmd", "-I"),
            ("cmd", "-c"),
            ("cmd", BOOT),
            ("cmd", op),
            ("cmd", &body.len().to_string()),
            ("stdin", "true"),
        ]);
        let path = if self.api_beta.is_some() {
            let ms = timeout.saturating_add(super::REPORT_MS);
            format!("{}/exec?{query}&timeout_ms={ms}", self.path())
        } else {
            format!("{}/exec?{query}", self.path())
        };
        let mut request = Request::new(Method::Post, path);
        request.content_type = Some("application/octet-stream");
        request.timeouts = Some(Timeouts {
            first_byte: timeout
                .saturating_mul(1_000_000)
                .saturating_add(60 * super::SECOND),
            between_bytes: 60 * super::SECOND,
        });
        let key = super::key().await.map_err(|e| e.message)?;
        let (mut tx, rx) = bindings::wit_stream::new();
        let http =
            super::prepare(&request, self.api_beta.as_deref(), &key, rx).map_err(|e| e.message)?;
        let (short, response) = futures_util::future::join(
            async move {
                let rest = tx.write_all(body).await;
                drop(tx);
                !rest.is_empty()
            },
            super::client::send(http),
        )
        .await;
        let response = super::consume(response).map_err(|e| e.message)?;
        if response.status != 200 {
            return Err(format!("{op}: HTTP {}", response.status));
        }
        if short {
            return Err("short upload".into());
        }
        Ok(Records {
            response,
            chunk: Vec::new().into_iter(),
            dropped: false,
            started: false,
        })
    }
}

struct Records {
    response: Response,
    chunk: std::vec::IntoIter<u8>,
    dropped: bool,
    started: bool,
}

impl Records {
    async fn next(&mut self) -> Option<u8> {
        loop {
            if let Some(b) = self.chunk.next() {
                return Some(b);
            }
            if self.dropped {
                return None;
            }
            let (status, chunk) = self.response.body.read(Vec::with_capacity(16384)).await;
            self.dropped = matches!(status, StreamResult::Dropped);
            self.chunk = chunk.into_iter();
        }
    }

    async fn line(&mut self) -> Result<String, String> {
        let mut line = String::new();
        while line.len() <= 44_000 {
            match self.next().await {
                Some(1) => self.started = true,
                Some(b'\n') if self.started => return Ok(line),
                Some(b @ 32..=126) if self.started => line.push(char::from(b)),
                _ => return Err("wrapper failed or truncated record".into()),
            }
        }
        Err("oversized record".into())
    }

    async fn finish(mut self) -> Result<(), String> {
        if self.next().await != Some(3)
            || self.next().await != Some(0)
            || self.next().await.is_some()
        {
            return Err("bad wrapper exit".into());
        }
        drop(self.response.body);
        self.response
            .trailers
            .await
            .map_err(|e| format!("body: {e}"))?;
        Ok(())
    }

    async fn forward(mut self, output: &mut StreamWriter<Item>) -> Item {
        let (mut stdout, mut stderr) = (0, 0);
        loop {
            let line = self.line().await?;
            if line == "." {
                continue;
            }
            if let Some(exit) = line.strip_prefix('X') {
                let status = exit
                    .strip_suffix(&format!(":{stdout}:{stderr}"))
                    .ok_or("incomplete output")?;
                let event = if status == "timeout" {
                    Event::TimedOut
                } else {
                    Event::Exit(status.parse().map_err(|_| "bad exit")?)
                };
                self.finish().await?;
                return Ok(event);
            }
            let event = if let Some(data) = line.strip_prefix('o') {
                Event::Stdout(decode(data, &mut stdout)?)
            } else if let Some(data) = line.strip_prefix('e') {
                Event::Stderr(decode(data, &mut stderr)?)
            } else {
                return Err("bad record".into());
            };
            if output.write_one(Ok(event)).await.is_some() {
                return Err("reader dropped".into());
            }
        }
    }
}

fn decode(data: &str, count: &mut u64) -> Result<Vec<u8>, String> {
    let (offset, payload) = data.split_once(':').ok_or("bad output")?;
    if offset != count.to_string() {
        return Err("output gap".into());
    }
    let bytes = STANDARD.decode(payload).map_err(|_| "bad base64")?;
    if bytes.is_empty() || bytes.len() > BLOCK {
        return Err("bad block size".into());
    }
    *count = count.saturating_add(bytes.len() as u64);
    Ok(bytes)
}
