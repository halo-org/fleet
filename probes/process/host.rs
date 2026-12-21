//! Test-only routing, adapted from explore/provider-process.

mod fixture;
mod transport;

use super::Wasm;
use crate::{WasmCredentials, WasmEnvironment, WasmModels, WasmOrigin, WasmOrigins, WasmState};
use core::{
    convert::Infallible,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};
use fleet_core::{Configured, JsonObject, ModelContext, ModelResponseChunk as Chunk};
use fleet_kit::{Credential, Credentials};
use futures_channel::{mpsc, oneshot};
use futures_util::{FutureExt as _, Sink as _, StreamExt as _, stream::BoxStream};
use std::{fs, time::Instant};
use tokio::{net::TcpListener, time::timeout};
use wasmtime::{
    StoreContextMut,
    component::{
        Destination, HasSelf, Source, StreamConsumer, StreamProducer, StreamReader, StreamResult,
    },
};

mod bindings {
    wasmtime::component::bindgen!({path: "../probes/process/wit", world: "provider"});
}
use bindings::{
    ProviderPre,
    fleet::probe::wire::{Command, Event, Input},
};

const REQUEST_HEADERS: &[&str] = &["authorization", "sprites-api-version"];

type Item = Result<Event, String>;
type Outcome = Result<u8, String>;

struct Sender<T> {
    queue: mpsc::Sender<T>,
    terminal: Option<oneshot::Sender<Outcome>>,
}

trait Transfer {
    fn outcome(&self) -> Option<Outcome>;
}

impl Transfer for Input {
    fn outcome(&self) -> Option<Outcome> {
        None
    }
}

impl Transfer for Item {
    fn outcome(&self) -> Option<Outcome> {
        match self {
            Ok(Event::Exit(code)) => Some(Ok(*code)),
            Err(message) => Some(Err(message.clone())),
            _ => None,
        }
    }
}

impl<T: Transfer + wasmtime::component::Lift + Send + Sync + 'static> StreamConsumer<WasmState>
    for Sender<T>
{
    type Item = T;

    fn poll_consume(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        store: StoreContextMut<WasmState>,
        mut source: Source<'_, T>,
        finish: bool,
    ) -> Poll<wasmtime::Result<StreamResult>> {
        match Pin::new(&mut self.queue).poll_ready(cx) {
            Poll::Ready(Err(_)) if self.terminal.is_none() => {
                return Poll::Ready(Ok(StreamResult::Dropped));
            }
            Poll::Ready(_) => (),
            Poll::Pending if finish => return Poll::Ready(Ok(StreamResult::Cancelled)),
            Poll::Pending => return Poll::Pending,
        }
        let mut next = None;
        source.read(store, &mut next)?;
        if let Some(item) = next {
            if let Some(result) = item.outcome() {
                self.terminal.take().unwrap().send(result).unwrap();
            }
            drop(Pin::new(&mut self.queue).start_send(item));
        }
        Poll::Ready(Ok(StreamResult::Completed))
    }
}

struct Receiver<T> {
    queue: BoxStream<'static, T>,
    _lifetime: Option<oneshot::Sender<()>>,
}

impl<T: wasmtime::component::Lower + Send + Sync + 'static> StreamProducer<WasmState>
    for Receiver<T>
{
    type Item = T;
    type Buffer = Option<T>;

    fn poll_produce<'a>(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        mut store: StoreContextMut<'a, WasmState>,
        mut dest: Destination<'a, T, Option<T>>,
        finish: bool,
    ) -> Poll<wasmtime::Result<StreamResult>> {
        if dest.remaining(&mut store) == Some(0) {
            return Poll::Ready(Ok(StreamResult::Completed));
        }
        match self.queue.poll_next_unpin(cx) {
            Poll::Ready(Some(item)) => {
                dest.set_buffer(Some(item));
                Poll::Ready(Ok(StreamResult::Completed))
            }
            Poll::Ready(None) => Poll::Ready(Ok(StreamResult::Dropped)),
            Poll::Pending if finish => Poll::Ready(Ok(StreamResult::Cancelled)),
            Poll::Pending => Poll::Pending,
        }
    }
}

#[derive(Clone)]
struct Route {
    backend: ProviderPre<WasmState>,
    environment: WasmEnvironment,
    grant: Option<WasmOrigin>,
    target: String,
}

impl Route {
    fn models(
        self,
        wasm: &Wasm,
        model: &wasmtime::component::Component,
    ) -> (WasmModels, mpsc::UnboundedReceiver<Outcome>) {
        let (reports, results) = mpsc::unbounded();
        let mut linker = Wasm::linker(&wasm.engine).unwrap();
        linker
            .instance("fleet:probe/remote")
            .unwrap()
            .func_wrap(
                "run",
                move |mut store, (cmd, input): (Command, StreamReader<Input>)| {
                    let (tx, rx) = mpsc::channel(0);
                    input.pipe(
                        &mut store,
                        Sender {
                            queue: tx,
                            terminal: None,
                        },
                    )?;
                    let (output, events) = mpsc::channel(0);
                    let (guard, dropped) = oneshot::channel();
                    let route = self.clone();
                    let reports = reports.clone();
                    tokio::spawn(async move {
                        let stdin = Receiver {
                            queue: rx.take_until(dropped).boxed(),
                            _lifetime: None,
                        };
                        let run = route.execute(cmd, stdin, output);
                        let result = match timeout(Duration::from_secs(6), run).await {
                            Ok(Ok(result)) => result,
                            Ok(Err(e)) => Err(format!("backend trap: {e:#}")),
                            Err(_) => Err("backend deadline".into()),
                        };
                        reports.unbounded_send(result).unwrap();
                    });
                    let reader = Receiver {
                        queue: events.boxed(),
                        _lifetime: Some(guard),
                    };
                    Ok((StreamReader::new(store, reader)?,))
                },
            )
            .unwrap();
        let models = WasmModels::new(
            linker.instantiate_pre(model).unwrap(),
            WasmEnvironment::default(),
            None,
        )
        .unwrap();
        (models, results)
    }

    async fn execute(
        self,
        cmd: Command,
        stdin: Receiver<Input>,
        output: mpsc::Sender<Item>,
    ) -> wasmtime::Result<Outcome> {
        let mut state = WasmState::new(self.environment, None);
        *state.websocket() = self.grant;
        let mut store = state.into_store(self.backend.engine());
        let instance = self.backend.instantiate_async(&mut store).await?;
        store
            .run_concurrent(async |accessor| {
                let input = accessor.with(|mut a| StreamReader::new(&mut a, stdin))?;
                let stream = instance
                    .fleet_probe_backend()
                    .call_run(accessor, self.target, cmd, input)
                    .await?;
                let (done, finished) = oneshot::channel();
                accessor.with(|mut a| {
                    stream.pipe(
                        &mut a,
                        Sender {
                            queue: output,
                            terminal: Some(done),
                        },
                    )
                })?;
                finished.await.map_err(wasmtime::Error::msg)
            })
            .await?
    }
}

struct Fixture;
#[expect(
    clippy::unused_async_trait_impl,
    reason = "fixture for the async credential port"
)]
impl Credentials for Fixture {
    type Error = Infallible;
    async fn get(&self, name: &str) -> Result<Option<Credential>, Infallible> {
        assert_eq!(name, "sprites");
        Ok(Some(Credential::ApiKey("offline".into())))
    }
    async fn reject(&self, _: &str, _: Option<&str>, _: Option<&str>) -> Result<bool, Infallible> {
        panic!("no retry")
    }
}

#[test]
#[ignore = "build both guests first; see probes/process/README.md"]
fn websocket_process() {
    let wasm = Wasm::new().unwrap();
    let load = |name| {
        let file = format!("../target/wasm32-unknown-unknown/release/{name}.wasm");
        wasm.compile(&fs::read(file).unwrap()).unwrap().component
    };
    let sprites = load("fleet_plugin_sprites");
    let model = load("probe_model");
    let mut linker = Wasm::linker(&wasm.engine).unwrap();
    transport::websocket::add_to_linker::<_, HasSelf<_>>(&mut linker, |state| state).unwrap();
    let backend = ProviderPre::new(linker.instantiate_pre(&sprites).unwrap()).unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        for version in [None, Some("2026-12-01")] {
            for mode in [
                "duplex",
                "bash",
                "early",
                "kill",
                "drop",
                "after-eof",
                "unsupported",
                "bad",
                "lost",
                "unauthorized",
                "denied",
                "no-key",
                "redirect",
                "tty",
            ] {
                if mode == "unsupported" && version.is_some() {
                    continue;
                }
                let case = run(&wasm, &model, &backend, version, mode);
                timeout(Duration::from_secs(9), case).await.unwrap();
            }
        }
    });
}

async fn run(
    wasm: &Wasm,
    model: &wasmtime::component::Component,
    backend: &ProviderPre<WasmState>,
    version: Option<&str>,
    mode: &str,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let origin: WasmOrigin = format!("http://{address}").parse().unwrap();
    let route = Route {
        backend: backend.clone(),
        environment: WasmEnvironment {
            origins: WasmOrigins::new(vec![origin.clone()]),
            credentials: (mode != "no-key").then(|| WasmCredentials::new(Fixture)),
            ..Default::default()
        },
        grant: (mode != "denied").then_some(origin),
        target: serde_json::json!({
            "origin": format!("ws://{address}"),
            "workspace": r#"{"sprite":"fixture"}"#,
            "version": version,
        })
        .to_string(),
    };
    let (models, mut reports) = route.models(wasm, model);
    let started = Instant::now();
    let client = async {
        let result = generate(models, mode).await;
        (result, reports.next().await.unwrap())
    };
    let server = fixture::serve(&listener, version, mode);
    let ((result, outcome), ()) = futures_util::future::join(client, server).await;
    assert!(listener.accept().now_or_never().is_none());
    let status = outcome
        .as_ref()
        .map_or_else(Clone::clone, |code| format!("exit {code}"));
    eprintln!(
        "{} {mode} +{}ms: {status}",
        version.unwrap_or("legacy"),
        started.elapsed().as_millis()
    );
    match mode {
        "duplex" | "bash" => {
            assert!(result.unwrap().ends_with("done\n"));
            assert_eq!(outcome.unwrap(), 0);
        }
        "early" => {
            assert!(result.unwrap_err().contains("peer exited 9"));
            assert_eq!(outcome.unwrap(), 9);
        }
        "drop" | "after-eof" => {
            assert_eq!(result.unwrap(), "running\n");
            assert_eq!(outcome.unwrap(), 137);
        }
        "kill" => {
            assert!(result.unwrap_err().contains("peer exited 137"));
            assert_eq!(outcome.unwrap(), 137);
        }
        _ => {
            let expected = match mode {
                "unsupported" => "no WebSocket signal",
                "bad" => "invalid exec message",
                "lost" => "WebSocket closed 1012",
                "unauthorized" => "upgrade HTTP 401",
                "denied" => "WebSocket origin denied",
                "no-key" => "not granted credentials",
                "redirect" => "upgrade HTTP 302",
                "tty" => "expected non-TTY",
                _ => unreachable!(),
            };
            assert!(result.unwrap_err().contains(expected));
            assert!(outcome.unwrap_err().contains(expected));
        }
    }
}

async fn generate(models: WasmModels, mode: &str) -> Result<String, String> {
    let context = ModelContext {
        model: Configured {
            name: mode.into(),
            config: JsonObject::new(),
        },
        agent_id: 1.into(),
        system_prompt: "prompt\n".into(),
        tools: Vec::new(),
        role_extensions: JsonObject::new(),
    };
    let mut stream = Box::pin(models.generate(mode, &context, None, &[]));
    let mut text = String::new();
    loop {
        match stream.next().await.unwrap().map_err(|e| e.to_string())? {
            Chunk::TextDelta(_, delta) => {
                text.push_str(&delta);
                if matches!(mode, "drop" | "after-eof") {
                    return Ok(text);
                }
            }
            Chunk::ResponseEnd(_) => return Ok(text),
            _ => (),
        }
    }
}
