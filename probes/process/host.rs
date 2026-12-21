//! Runs in fleet-wasm's unit tests to reuse its linker and actual generation path.

use super::Wasm;
use crate::{WasmCredentials, WasmEnvironment, WasmModels, WasmOrigins, WasmState};
use core::{
    convert::Infallible,
    pin::Pin,
    sync::atomic::{AtomicU64, Ordering},
    task::{Context, Poll},
    time::Duration,
};
use fleet_core::{Configured, JsonObject, ModelContext, ModelResponseChunk as Chunk};
use fleet_kit::{Credential, Credentials};
use futures_channel::{mpsc, oneshot};
use futures_util::{
    Sink as _, Stream as _, StreamExt as _,
    future::{self, Either},
};
use std::{fs, path::Path, sync::Arc, time::Instant};
use tokio::time::timeout;
use wasmtime::{
    StoreContextMut,
    component::{
        Destination, Linker, Source, StreamConsumer, StreamProducer, StreamReader, StreamResult,
    },
};

mod bindings {
    wasmtime::component::bindgen!({path: "../probes/process/wit", world: "provider"});
}
use bindings::{
    ProviderPre,
    fleet::probe::wire::{Command, Event, Input as Write},
};

type Item = Result<Event, String>;

struct Sender<T> {
    queue: mpsc::Sender<T>,
    observe: Box<dyn FnMut(&T) + Send>,
}

struct Receiver<T> {
    queue: mpsc::Receiver<T>,
    _lifetime: Option<oneshot::Sender<()>>,
}

impl<T: wasmtime::component::Lift + Send + Sync + 'static> StreamConsumer<WasmState> for Sender<T> {
    type Item = T;

    fn poll_consume(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        store: StoreContextMut<WasmState>,
        mut source: Source<'_, T>,
        finish: bool,
    ) -> Poll<wasmtime::Result<StreamResult>> {
        match Pin::new(&mut self.queue).poll_ready(cx) {
            Poll::Ready(Ok(())) => (),
            Poll::Ready(Err(_)) => return Poll::Ready(Ok(StreamResult::Dropped)),
            Poll::Pending if finish => return Poll::Ready(Ok(StreamResult::Cancelled)),
            Poll::Pending => return Poll::Pending,
        }
        let mut next = None;
        source.read(store, &mut next)?;
        if let Some(item) = next {
            (self.observe)(&item);
            if Pin::new(&mut self.queue).start_send(item).is_err() {
                return Poll::Ready(Ok(StreamResult::Dropped));
            }
        }
        Poll::Ready(Ok(StreamResult::Completed))
    }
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
        match Pin::new(&mut self.queue).poll_next(cx) {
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
    target: String,
    next: Arc<AtomicU64>,
    reports: mpsc::UnboundedSender<wasmtime::Result<&'static str>>,
}

enum Input {
    Fixed(Vec<u8>),
    Interactive(Receiver<Write>),
}

impl Route {
    fn link(&self, linker: &mut Linker<WasmState>) -> wasmtime::Result<()> {
        let mut remote = linker.instance("fleet:probe/remote")?;
        let route = self.clone();
        remote.func_wrap("fixed", move |store, (cmd, input)| {
            Ok((route.start(store, cmd, Input::Fixed(input))?,))
        })?;
        let route = self.clone();
        remote.func_wrap(
            "interactive",
            move |mut store, (cmd, input): (Command, StreamReader<Write>)| {
                let (tx, rx) = mpsc::channel(0);
                input.pipe(
                    &mut store,
                    Sender {
                        queue: tx,
                        observe: Box::new(|_| ()),
                    },
                )?;
                let input = Input::Interactive(Receiver {
                    queue: rx,
                    _lifetime: None,
                });
                Ok((route.start(store, cmd, input)?,))
            },
        )
    }

    fn start(
        &self,
        store: StoreContextMut<WasmState>,
        cmd: Command,
        input: Input,
    ) -> wasmtime::Result<StreamReader<Item>> {
        let id = self.next.fetch_add(1, Ordering::Relaxed).to_string();
        let (tx, rx) = mpsc::channel(0);
        let (guard, dropped) = oneshot::channel();
        let route = self.clone();
        tokio::spawn(async move {
            let outcome = {
                let limit =
                    Duration::from_millis(cmd.timeout_ms).saturating_add(Duration::from_secs(70));
                let work = route.execute(id.clone(), cmd, input, tx);
                match timeout(limit, future::select(Box::pin(work), dropped)).await {
                    Ok(Either::Left((Ok(true), _))) => "exit",
                    Ok(Either::Left((Ok(false), _))) => "failure",
                    Ok(Either::Left((Err(e), _))) => {
                        eprintln!("backend trap: {e:#}");
                        "trap"
                    }
                    Ok(Either::Right(_)) => "abandoned",
                    Err(_) => "deadline",
                }
            };
            let report = if outcome == "exit" {
                Ok(outcome)
            } else {
                timeout(Duration::from_secs(15), route.cancel(id))
                    .await
                    .map_err(wasmtime::Error::new)
                    .and_then(|result| result.map(|()| outcome))
            };
            route.reports.unbounded_send(report).unwrap();
        });
        StreamReader::new(
            store,
            Receiver {
                queue: rx,
                _lifetime: Some(guard),
            },
        )
    }

    async fn execute(
        &self,
        id: String,
        cmd: Command,
        input: Input,
        tx: mpsc::Sender<Item>,
    ) -> wasmtime::Result<bool> {
        let mut store =
            WasmState::new(self.environment.clone(), None).into_store(self.backend.engine());
        let instance = self.backend.instantiate_async(&mut store).await?;
        store
            .run_concurrent(async |accessor| {
                let provider = instance.fleet_probe_backend();
                let stream = match input {
                    Input::Fixed(data) => {
                        provider
                            .call_fixed(accessor, self.target.clone(), id, cmd, data)
                            .await?
                    }
                    Input::Interactive(data) => {
                        let stream = accessor.with(|mut a| StreamReader::new(&mut a, data))?;
                        provider
                            .call_interactive(accessor, self.target.clone(), id, cmd, stream)
                            .await?
                    }
                };
                let (done, finished) = oneshot::channel();
                let mut done = Some(done);
                let observe = Box::new(move |item: &Item| {
                    if matches!(item, Ok(Event::Exit(_) | Event::TimedOut) | Err(_)) {
                        done.take().unwrap().send(item.is_ok()).unwrap();
                    }
                });
                accessor.with(|mut a| stream.pipe(&mut a, Sender { queue: tx, observe }))?;
                Ok(finished.await.unwrap_or(false))
            })
            .await?
    }

    async fn cancel(&self, id: String) -> wasmtime::Result<()> {
        let mut store =
            WasmState::new(self.environment.clone(), None).into_store(self.backend.engine());
        let instance = self.backend.instantiate_async(&mut store).await?;
        store
            .run_concurrent(async |accessor| {
                instance
                    .fleet_probe_backend()
                    .call_cancel(accessor, self.target.clone(), id)
                    .await
            })
            .await??
            .map_err(wasmtime::Error::msg)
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

fn providers(
    wasm: &Wasm,
    port: u16,
) -> (
    WasmModels,
    mpsc::UnboundedReceiver<wasmtime::Result<&'static str>>,
) {
    let load = |name| {
        let file = format!("../target/wasm32-unknown-unknown/release/{name}.wasm");
        wasm.compile(&fs::read(file).unwrap()).unwrap().component
    };
    let sprites = load("fleet_plugin_sprites");
    let model = load("probe_model");
    let (reports, results) = mpsc::unbounded();
    let route = Route {
        backend: ProviderPre::new(wasm.linker.instantiate_pre(&sprites).unwrap()).unwrap(),
        environment: WasmEnvironment {
            config: std::env::var("FIXTURE_CONFIG").unwrap().into(),
            origins: WasmOrigins::fixture(port),
            credentials: Some(WasmCredentials::new(Fixture)),
            ..Default::default()
        },
        target: r#"{"sprite":"fixture","env":{"NAME":"default","ROLE":"model"}}"#.into(),
        next: Arc::default(),
        reports,
    };
    let mut linker = Wasm::linker(&wasm.engine).unwrap();
    route.link(&mut linker).unwrap();
    let models = WasmModels::new(
        linker.instantiate_pre(&model).unwrap(),
        WasmEnvironment::default(),
        None,
    )
    .unwrap();
    (models, results)
}

const MODES: &[&str] = &[
    "fixed",
    "interactive",
    "nonzero",
    "early",
    "timeout",
    "cancel",
    "abandon",
    "blocked",
    "nocommit",
    "truncated",
    "badexit",
    "gap",
    "badbase64",
    "oversize",
    "denied",
    "lostack",
    "closed",
];

#[test]
#[ignore = "start using probes/process/fixture.py"]
fn remote_process() {
    let port = std::env::var("FIXTURE_PORT").unwrap().parse().unwrap();
    let dir = std::env::var("FIXTURE_DIR").unwrap();
    let wasm = Wasm::new().unwrap();
    let (models, mut results) = providers(&wasm, port);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        for &mode in MODES {
            timeout(Duration::from_secs(10), async {
                let started = Instant::now();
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
                let terminal = loop {
                    match stream.next().await.unwrap() {
                        Ok(Chunk::TextDelta(_, delta)) => {
                            eprintln!(
                                "{mode} +{}ms: {}",
                                started.elapsed().as_millis(),
                                delta.trim_end()
                            );
                            text.push_str(&delta);
                            if mode == "blocked" {
                                let marker = Path::new(&dir).join("stalled");
                                while !marker.exists() {
                                    tokio::time::sleep(Duration::from_millis(10)).await;
                                }
                            }
                            if matches!(mode, "cancel" | "abandon" | "blocked") {
                                break "dropped".to_owned();
                            }
                            if mode == "fixed" && text == "preview\n" {
                                fs::write(Path::new(&dir).join("allow"), []).unwrap();
                            }
                        }
                        Ok(Chunk::ResponseEnd(_)) => break "success".to_owned(),
                        Ok(_) => (),
                        Err(e) => break e.to_string(),
                    }
                };
                drop(stream);
                eprintln!("{mode} +{}ms: {terminal}", started.elapsed().as_millis());
                let outcome = results.next().await.unwrap().unwrap();
                eprintln!("{mode} +{}ms: {outcome}", started.elapsed().as_millis());
                match mode {
                    "fixed" | "interactive" => {
                        assert_eq!(terminal, "success");
                        assert_eq!(outcome, "exit");
                        assert_eq!(text.lines().count(), 2);
                    }
                    "nonzero" | "early" | "closed" => {
                        let code = match mode {
                            "nonzero" => 7,
                            "closed" => 8,
                            _ => 9,
                        };
                        assert!(terminal.contains(&format!("peer exited {code}")));
                        assert_eq!(outcome, "exit");
                    }
                    "timeout" => {
                        assert!(terminal.contains("peer timeout"));
                        assert_eq!(text, "partial\n");
                        assert_eq!(outcome, "exit");
                    }
                    "denied" => assert!(terminal.contains("HTTP 429")),
                    "lostack" => assert!(terminal.contains("write: HTTP 502")),
                    "truncated" => assert!(terminal.contains("truncated record")),
                    "badexit" => assert!(terminal.contains("bad wrapper exit")),
                    "gap" => assert!(terminal.contains("output gap")),
                    "badbase64" => assert!(terminal.contains("bad base64")),
                    "oversize" => assert!(terminal.contains("oversized record")),
                    "nocommit" => assert!(terminal.contains("stdin abandoned")),
                    "cancel" | "abandon" | "blocked" => {
                        assert_eq!(terminal, "dropped");
                        assert!(matches!(outcome, "abandoned" | "failure"));
                    }
                    _ => unreachable!(),
                }
            })
            .await
            .unwrap();
        }
    });
}
