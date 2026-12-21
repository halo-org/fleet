//! Test-only routing, adapted from explore/provider-process.

mod commands;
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
use fleet_kit::{Credential, Credentials, WorkspaceExit};
use futures_channel::{mpsc, oneshot};
use futures_util::{
    FutureExt as _, Sink as _, StreamExt as _,
    future::{self, Either},
    stream::BoxStream,
};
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
type Outcome = Result<WorkspaceExit, String>;

tokio::task_local! {
    static OUTPUT_BLOCKED: std::sync::Arc<tokio::sync::Notify>;
}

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
            Ok(Event::Exit(code)) => Some(Ok(WorkspaceExit::Code(i32::from(*code)))),
            Ok(Event::TimedOut) => Some(Ok(WorkspaceExit::TimedOut)),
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
            Poll::Pending => {
                if self.terminal.is_some()
                    && let Ok(notify) = OUTPUT_BLOCKED.try_with(Clone::clone)
                {
                    notify.notify_one();
                }
                return Poll::Pending;
            }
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
    completion: Option<oneshot::Sender<Outcome>>,
}

impl<T: Transfer + wasmtime::component::Lower + Send + Sync + 'static> StreamProducer<WasmState>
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
                if let Some(outcome) = item.outcome()
                    && let Some(done) = self.completion.take()
                {
                    drop(done.send(outcome));
                }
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
                        let result = route.drive(cmd, rx.boxed(), output, dropped).await;
                        reports.unbounded_send(result).unwrap();
                    });
                    let reader = Receiver {
                        queue: events.boxed(),
                        completion: Some(guard),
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

    async fn drive(
        self,
        cmd: Command,
        queue: BoxStream<'static, Input>,
        output: mpsc::Sender<Item>,
        dropped: oneshot::Receiver<Outcome>,
    ) -> Outcome {
        let id = cmd.id.clone();
        let stdin = Receiver {
            queue,
            completion: None,
        };
        let reason = {
            let run = self.clone().execute(cmd, stdin, output).boxed();
            match timeout(Duration::from_secs(6), future::select(dropped, run)).await {
                Ok(Either::Left((Ok(result), _)) | Either::Right((Ok(result), _))) => {
                    return result;
                }
                Ok(Either::Right((Err(e), _))) => format!("backend trap: {e:#}"),
                Ok(Either::Left((Err(_), _))) => "caller dropped".into(),
                Err(_) => "backend deadline".into(),
            }
        };
        match self.cancel(id).await {
            Ok(()) => Err(format!("{reason}; cancellation acknowledged")),
            Err(error) => Err(format!("{reason}; cleanup unconfirmed: {error}")),
        }
    }

    async fn cancel(self, id: String) -> Result<(), String> {
        let cleanup = async {
            let mut state = WasmState::new(self.environment, None);
            *state.websocket() = self.grant;
            let mut store = state.into_store(self.backend.engine());
            let instance = self.backend.instantiate_async(&mut store).await?;
            store
                .run_concurrent(async |accessor| {
                    instance
                        .fleet_probe_backend()
                        .call_cancel(accessor, self.target, id)
                        .await
                })
                .await?
        };
        timeout(Duration::from_secs(5), cleanup)
            .await
            .map_err(|_| "cancel deadline".to_owned())?
            .map_err(|e| format!("cancel trap: {e:#}"))?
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
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        for version in [None, Some("2026-12-01")] {
            for mode in [
                "duplex",
                "bash",
                "early",
                "status",
                "timeout",
                "live",
                "blocked",
                "orphan",
                "launcher-lost",
                "deadline",
                "late",
                "truncated",
                "drop",
                "after-eof",
                "resume",
                "wrong",
                "expired",
                "cancel-denied",
                "bad",
                "lost",
                "unauthorized",
                "denied",
                "no-key",
                "redirect",
                "tty",
            ] {
                if matches!(mode, "wrong" | "expired") && version.is_none() {
                    continue;
                }
                let case = run(&wasm, &model, &backend, version, mode);
                timeout(Duration::from_secs(13), case).await.unwrap();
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
    let server = fixture::Server::new(&listener, version);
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
            "workspace": r#"{"sprite":"fixture","env":{"TOKEN":"old","WORKSPACE":"fixture"}}"#,
            "workspace_id": server.workspace(),
            "directory": "../probes",
            "version": version,
        })
        .to_string(),
    };
    let started = Instant::now();
    eprint!("{} {mode}: ", version.unwrap_or("legacy"));
    if matches!(
        mode,
        "live" | "blocked" | "orphan" | "launcher-lost" | "deadline" | "cancel-denied"
    ) {
        server.independent(route, mode).await;
    } else {
        let (models, mut reports) = route.clone().models(wasm, model);
        let client = async {
            let result = generate(models, mode).await;
            let outcome = reports.next().await.unwrap();
            (result, outcome)
        };
        let ((result, outcome), ()) = future::join(client, server.serve(&route, mode)).await;
        check(mode, version, result, outcome);
    }
    assert!(listener.accept().now_or_never().is_none());
    server.cleanup();
    eprintln!("+{}ms", started.elapsed().as_millis());
}

fn check(mode: &str, version: Option<&str>, result: Result<String, String>, outcome: Outcome) {
    match mode {
        "duplex" | "bash" => {
            assert!(result.unwrap().ends_with("done\n"));
            assert_eq!(outcome.unwrap(), WorkspaceExit::Code(0));
        }
        "resume" if version.is_some() => {
            assert_eq!(result.unwrap(), "résumé done\n");
            assert_eq!(outcome.unwrap(), WorkspaceExit::Code(0));
        }
        "early" | "status" => {
            let code = if mode == "early" { 9 } else { 124 };
            assert!(result.unwrap_err().contains(&format!("peer exited {code}")));
            assert_eq!(outcome.unwrap(), WorkspaceExit::Code(code));
        }
        "timeout" => {
            assert!(result.unwrap_err().contains("peer timed out"));
            assert_eq!(outcome.unwrap(), WorkspaceExit::TimedOut);
        }
        "drop" | "after-eof" => {
            assert!(result.unwrap().ends_with('\n'));
            assert_eq!(
                outcome.unwrap_err(),
                "caller dropped; cancellation acknowledged"
            );
        }
        _ => {
            let expected = match mode {
                "late" | "truncated" => "launcher failed",
                "wrong" => "wrong exec session",
                "expired" => "upgrade HTTP 404",
                "bad" => "invalid exec message",
                "lost" | "resume" => "WebSocket closed 1012",
                "unauthorized" => "upgrade HTTP 401",
                "denied" => "WebSocket origin denied",
                "no-key" => "not granted credentials",
                "redirect" => "upgrade HTTP 302",
                "tty" => "expected non-TTY",
                _ => unreachable!(),
            };
            let message = result.unwrap_err();
            let backend = outcome.unwrap_err();
            assert!(message.contains(expected), "caller: {message}");
            assert!(backend.contains(expected), "backend: {backend}");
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
