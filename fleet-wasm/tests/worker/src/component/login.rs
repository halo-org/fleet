use super::{
    Component, Connection, Listener,
    bindings::{
        self,
        exports::fleet::probe::login::{Action, Attempt, Guest, Phase, Prompt, Rejection, Reply},
        wasi::random::random,
    },
    configuration, monotonic_clock as clock, process, read, respond,
};
use core::pin::pin;
use futures_channel::oneshot;
use futures_util::{
    FutureExt as _, Stream, TryStreamExt as _,
    future::{self, BoxFuture, Either},
    stream,
};
use wit_bindgen::StreamResult;

pub(super) const KEY: &str = "native-login";
const SECOND: u64 = 1_000_000_000;
type Response = Result<Option<Attempt>, Rejection>;

impl Guest for Component {
    async fn update(request: Action) -> Response {
        match &request {
            Action::Answer(Reply { id, .. }) | Action::Cancel(id) if id.len() != 32 => {
                return Err(Rejection::Stale);
            }
            _ => {}
        }
        if let Action::Answer(Reply { code, .. }) = &request
            && (code.is_empty() || code.len() > 256 || !code.bytes().all(|b| b.is_ascii_graphic()))
        {
            return Err(Rejection::Invalid);
        }
        exchange(request)
            .await
            .map_err(|_| Rejection::Unavailable)?
    }
}

async fn exchange(request: Action) -> Result<Response, String> {
    let connection = super::workers::connect(KEY.into(), KEY.as_bytes().into()).await?;
    let (mut writer, reader) = bindings::wit_stream::new();
    let written = connection.write(reader)?;
    let bytes = serde_json::to_vec(&request).map_err(|e| e.to_string())?;
    if !writer.write_all(bytes).await.is_empty() {
        return Err("request stream closed".into());
    }
    drop(writer);
    written.await?;
    let output = connection.read()?;
    let bytes = read(output.data).await;
    output.result.await?;
    serde_json::from_slice(&bytes).map_err(|e| e.to_string())
}

struct Running {
    prompt: oneshot::Receiver<String>,
    answer: Option<oneshot::Sender<String>>,
    cancel: Option<oneshot::Sender<()>>,
    task: BoxFuture<'static, Result<Phase, String>>,
}

#[derive(Default)]
struct Login {
    current: Option<Attempt>,
    running: Option<Running>,
}

impl Login {
    fn update(&mut self, action: Action) -> Response {
        if let (Some(running), Some(attempt)) = (&mut self.running, &mut self.current)
            && let Ok(Some(url)) = running.prompt.try_recv()
        {
            attempt.state = Phase::Challenge(Prompt {
                url,
                needs_code: true,
            });
        }
        match action {
            Action::Status => {}
            Action::Start if self.running.is_some() => return Err(Rejection::Busy),
            Action::Start => {
                let config = serde_json::from_str(&configuration::get())
                    .map_err(|_| Rejection::Unavailable)?;
                let id = format!(
                    "{:016x}{:016x}",
                    random::get_random_u64(),
                    random::get_random_u64()
                );
                let (link, prompt) = oneshot::channel();
                let (answer, input) = oneshot::channel();
                let (cancel, stop) = oneshot::channel();
                self.current = Some(Attempt {
                    id,
                    state: Phase::Pending,
                });
                self.running = Some(Running {
                    prompt,
                    answer: Some(answer),
                    cancel: Some(cancel),
                    task: supervise(config, link, input, stop).boxed(),
                });
            }
            Action::Answer(Reply { ref id, .. }) | Action::Cancel(ref id) => {
                let running = self.running.as_mut().ok_or(Rejection::Stale)?;
                let attempt = self
                    .current
                    .as_mut()
                    .filter(|a| &a.id == id)
                    .ok_or(Rejection::Stale)?;
                match action {
                    Action::Answer(Reply { code, .. })
                        if matches!(
                            attempt.state,
                            Phase::Challenge(Prompt {
                                needs_code: true,
                                ..
                            })
                        ) =>
                    {
                        running
                            .answer
                            .take()
                            .ok_or(Rejection::Stale)?
                            .send(code)
                            .map_err(|_| Rejection::Stale)?;
                    }
                    Action::Cancel(_) => {
                        running
                            .cancel
                            .take()
                            .ok_or(Rejection::Stale)?
                            .send(())
                            .map_err(|()| Rejection::Stale)?;
                    }
                    _ => return Err(Rejection::Stale),
                }
                attempt.state = Phase::Pending;
            }
        }
        Ok(self.current.clone())
    }
}

async fn next(incoming: &Listener) -> Option<(Connection, Action)> {
    while let Some(connection) = incoming.accept().await {
        let Ok(input) = connection.read() else {
            continue;
        };
        let bytes = read(input.data).await;
        if input.result.await.is_ok()
            && let Ok(action) = serde_json::from_slice(&bytes)
        {
            return Some((connection, action));
        }
    }
    None
}

pub(super) async fn run(incoming: &Listener) -> Result<(), String> {
    let mut login = Login::default();
    loop {
        let mut request = pin!(next(incoming));
        let (connection, action) = loop {
            if let Some(active) = &mut login.running {
                match future::select(&mut active.task, request.as_mut()).await {
                    Either::Left((result, _)) => {
                        login.running = None;
                        if let Some(current) = login.current.as_mut() {
                            current.state = result?;
                        }
                    }
                    Either::Right((Some(request), _)) => break request,
                    Either::Right((None, task)) => {
                        drop(active.cancel.take());
                        task.await?;
                        return Ok(());
                    }
                }
            } else {
                let idle = pin!(clock::wait_for(2 * SECOND));
                match future::select(request.as_mut(), idle).await {
                    Either::Left((Some(request), _)) => break request,
                    Either::Left((None, _)) => return Ok(()),
                    Either::Right(_) if incoming.try_retire() => return Ok(()),
                    Either::Right(_) => {}
                }
            }
        };
        let reply = serde_json::to_vec(&login.update(action)).map_err(|e| e.to_string())?;
        drop(wit_bindgen::spawn_local(async move {
            drop(respond(connection, reply).await);
        }));
    }
}

#[derive(serde::Deserialize)]
struct Config {
    home: String,
    claude: Option<String>,
    seconds: u64,
}

async fn supervise(
    config: Config,
    link: oneshot::Sender<String>,
    input: oneshot::Receiver<String>,
    stop: oneshot::Receiver<()>,
) -> Result<Phase, String> {
    let Config {
        home,
        claude,
        seconds,
    } = config;
    let real = claude.is_some();
    let command = process::Command {
        program: claude.unwrap_or_else(|| "/bin/sh".into()),
        args: if real {
            vec!["auth".into(), "login".into()]
        } else {
            vec!["-c".into(), include_str!("../../login.sh").into()]
        },
        cwd: Some(home.clone()),
        inherit_env: false,
        env: vec![("HOME".into(), Some(home))],
    };
    let Ok(child) = process::spawn_group(&command) else {
        return Ok(Phase::Failed);
    };
    let timeout = seconds.saturating_mul(SECOND);
    let phase = {
        let deadline = pin!(clock::wait_for(timeout));
        let interrupt = pin!(future::select(stop, deadline));
        let run = pin!(drive(&child, link, input, real));
        match future::select(interrupt, run).await {
            Either::Left((Either::Left(_), _)) => Phase::Cancelled,
            Either::Left((Either::Right(_), _)) => Phase::Expired,
            Either::Right((phase, _)) => phase.unwrap_or(Phase::Failed),
        }
    };
    let killed = child.kill();
    child.wait().await?;
    killed?;
    Ok(phase)
}

async fn drive(
    child: &process::Child,
    link: oneshot::Sender<String>,
    input: oneshot::Receiver<String>,
    real: bool,
) -> Result<Phase, String> {
    let (mut writer, reader) = bindings::wit_stream::new();
    let written = child.write_stdin(reader)?;
    let stdin = async move {
        let code = input.await.map_err(|_| "no reply")?;
        if real
            || !writer
                .write_all(format!("{code}\n").into_bytes())
                .await
                .is_empty()
        {
            return Err("closed stdin".into());
        }
        drop(writer);
        written.await
    };
    let output = pin!(observe(child, link, real));
    let wait = pin!(child.wait());
    let io = pin!(async {
        match future::select(pin!(stdin), output).await {
            Either::Left((result, output)) => {
                result?;
                output.await
            }
            Either::Right((result, _)) => result,
        }
    });
    match future::select(io, wait).await {
        Either::Left((result, _)) => result,
        Either::Right((exit, _)) => Ok(match exit? {
            process::ExitStatus::Code(0) => Phase::Complete,
            _ => Phase::Failed,
        }),
    }
}

fn chunks(pipe: process::Output) -> impl Stream<Item = Result<Vec<u8>, String>> {
    stream::try_unfold(Some(pipe), |pipe| async move {
        let Some(mut pipe) = pipe else {
            return Ok(None);
        };
        let (status, chunk) = pipe.data.read(Vec::with_capacity(4096)).await;
        if matches!(status, StreamResult::Dropped) {
            pipe.result.await?;
            return Ok(Some((chunk, None)));
        }
        Ok(Some((chunk, Some(pipe))))
    })
}

async fn observe(
    child: &process::Child,
    link: oneshot::Sender<String>,
    real: bool,
) -> Result<Phase, String> {
    let mut output = pin!(stream::select(
        chunks(child.stdout()?),
        chunks(child.stderr()?)
    ));
    let mut bytes = Vec::new();
    let mut link = Some(link);
    while let Some(chunk) = output.try_next().await? {
        bytes.extend(chunk);
        if bytes.len() > 32 * 1024 {
            return Err("output limit".into());
        }
        let text = String::from_utf8_lossy(&bytes);
        if text.to_ascii_lowercase().contains("paste")
            && let Some(link) = link.take()
        {
            if real {
                return if text.contains("https://claude.ai/")
                    || text.contains("https://claude.com/")
                {
                    Ok(Phase::Cancelled)
                } else {
                    Err("unexpected origin".into())
                };
            }
            let url = "https://fixture.invalid/authorize";
            if !text.split_whitespace().any(|s| s == url) {
                return Err("unexpected origin".into());
            }
            link.send(url.into()).map_err(|_| "closed login")?;
            bytes.clear();
        }
    }
    future::pending().await
}
