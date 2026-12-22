#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::wasm_process_group::ProcessGroup;
use crate::{
    WasmCapability, WasmState,
    bindings::{children, process, types},
};
use core::{
    cfg_select,
    task::{Context, Poll},
    time::Duration,
};
use fleet_kit::{OutputChannel, ProcessEvent, WorkspaceExit, WorkspaceProcess};
use futures_util::future::{self, BoxFuture, poll_fn};
use std::{
    collections::VecDeque,
    io,
    process::{ExitStatus, Stdio},
    sync::Arc,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt as _, AsyncWriteExt as _},
    process::{Child, ChildStdin, Command},
    sync::{Mutex, Semaphore, mpsc, watch},
    task::JoinHandle,
};
use wasmtime::component::{Access, Accessor, HasSelf, Resource};

#[cfg(test)]
#[cfg(target_os = "linux")]
mod agy;
#[cfg(test)]
#[cfg(target_os = "linux")]
mod claude_code;

// === Access ===

/// Programs a WebAssembly provider may run on the host.
///
/// Defaults to none. Programs run with host permissions outside the WASI sandbox.
#[derive(Clone, Debug, Default)]
pub enum WasmProcessAccess {
    /// No programs.
    #[default]
    None,
    /// Any program.
    Any,
    /// Only commands matching one of these exactly. An empty list allows none.
    Commands(Vec<WasmCommand>),
}

/// A command a WebAssembly provider may run.
///
/// A request matches when its program, arguments and working directory are equal,
/// every variable it sets or removes is listed and it inherits the host environment
/// only if allowed. Paths are compared as strings without resolution.
#[derive(Clone, Debug)]
pub struct WasmCommand {
    /// The executable name or host path.
    pub program: String,
    /// The exact arguments.
    pub args: Vec<String>,
    /// The host working directory, or none to inherit it.
    pub cwd: Option<String>,
    /// Whether the command may inherit the host environment.
    pub inherit_env: bool,
    /// Names of environment variables the command may set or remove.
    pub env: Vec<String>,
}

impl WasmProcessAccess {
    pub(crate) const fn grants(&self) -> bool {
        match self {
            Self::None => false,
            Self::Any => true,
            Self::Commands(commands) => !commands.is_empty(),
        }
    }

    pub(crate) fn require(&self, command: &process::Command) -> Result<(), String> {
        match self {
            Self::Any => Ok(()),
            Self::Commands(commands) if commands.iter().any(|allowed| allowed.allows(command)) => {
                Ok(())
            }
            Self::Commands(commands) if !commands.is_empty() => Err(format!(
                "this provider was not granted the command {}",
                command.program
            )),
            Self::None | Self::Commands(_) => Err(WasmCapability::Process.denial()),
        }
    }
}

impl WasmCommand {
    fn allows(&self, command: &process::Command) -> bool {
        command.program == self.program
            && command.args == self.args
            && command.cwd == self.cwd
            && (self.inherit_env || !command.inherit_env)
            && command.env.iter().all(|(name, _)| self.env.contains(name))
    }
}

// === Processes ===

enum Process {
    Child(Child),
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Group(ProcessGroup),
}

impl Process {
    const fn child(&mut self) -> &mut Child {
        match self {
            Self::Child(child) => child,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Group(group) => group.child(),
        }
    }

    fn kill(&mut self) -> io::Result<()> {
        match self {
            Self::Child(child) => child.start_kill(),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Group(group) => group.kill(),
        }
    }

    fn poll_wait(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<ExitStatus>> {
        match self {
            Self::Child(child) => core::pin::pin!(child.wait()).poll(cx),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Group(group) => group.poll_wait(cx),
        }
    }

    fn spawn(command: process::Command) -> io::Result<WasmChild> {
        let (timeout, limit) = (command.timeout_ms, command.output_limit);
        Ok(Local::start(
            Self::Child(Self::command(command)?.spawn()?),
            timeout,
            limit,
        ))
    }

    fn spawn_group(command: process::Command) -> io::Result<WasmChild> {
        cfg_select! {
            any(target_os = "linux", target_os = "macos") => {
                let (timeout, limit) = (command.timeout_ms, command.output_limit);
                let group = ProcessGroup::spawn(Self::command(command)?)?;
                Ok(Local::start(Self::Group(group), timeout, limit))
            }
            _ => {
                drop(command);
                Err(io::Error::new(io::ErrorKind::Unsupported, "process groups are not supported on this platform"))
            }
        }
    }

    fn command(command: process::Command) -> io::Result<Command> {
        let stdin = if command.pipe_stdin {
            Stdio::piped()
        } else {
            let (reader, writer) = io::pipe()?;
            drop(writer);
            reader.into()
        };
        let mut builder = Command::new(command.program);
        builder
            .args(command.args)
            .stdin(stdin)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(cwd) = command.cwd {
            builder.current_dir(cwd);
        }
        if !command.inherit_env {
            builder.env_clear();
        }
        for (name, value) in command.env {
            match value {
                Some(value) => builder.env(name, value),
                None => builder.env_remove(name),
            };
        }

        Ok(builder)
    }
}

// === Children ===

pub type WasmChild = Arc<dyn WorkspaceProcess>;

struct Local {
    task: JoinHandle<()>,
    input: Mutex<Option<ChildStdin>>,
    running: watch::Sender<()>,
    output: Mutex<mpsc::Receiver<Result<ProcessEvent, String>>>,
}

impl Local {
    fn start(mut process: Process, timeout: Option<u64>, limit: Option<u64>) -> WasmChild {
        let child = process.child();
        let input = child.stdin.take();
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");
        let (running, alive) = watch::channel(());
        // Even one-byte previews must fit while a bounded caller is idle.
        let capacity = limit.map_or(1, |limit| {
            usize::try_from(limit)
                .unwrap_or(usize::MAX)
                .saturating_add(1)
                .min(Semaphore::MAX_PERMITS)
        });
        let (events, output) = mpsc::channel(capacity);
        let deadline = timeout.map(|ms| tokio::time::sleep(Duration::from_millis(ms)));
        let task = tokio::spawn(async move {
            let mut out = Pipe::new(OutputChannel::Stdout, limit, &events);
            let mut err = Pipe::new(OutputChannel::Stderr, limit, &events);
            let run = async {
                let (status, (), ()) = future::try_join3(
                    poll_fn(|cx| process.poll_wait(cx)),
                    out.read(stdout),
                    err.read(stderr),
                )
                .await?;
                Ok(status
                    .code()
                    .map_or(WorkspaceExit::Terminated, WorkspaceExit::Code))
            };
            let exit = match deadline {
                Some(timer) => tokio::select! {
                    result = run => result,
                    () = timer => process.kill().map(|()| WorkspaceExit::TimedOut),
                },
                None => run.await,
            };
            drop(process);
            drop(alive);
            out.finish().await;
            err.finish().await;
            drop(
                events
                    .send(
                        exit.map(ProcessEvent::Exit)
                            .map_err(|error| error.to_string()),
                    )
                    .await,
            );
        });
        Arc::new(Self {
            task,
            input: Mutex::new(input),
            running,
            output: Mutex::new(output),
        })
    }
}

impl Drop for Local {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl WorkspaceProcess for Local {
    fn send(&self, data: Option<Vec<u8>>) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            let mut input = self.input.try_lock().map_err(|_| "concurrent send")?;
            if let Some(bytes) = data {
                let stdin = input.as_mut().ok_or("stdin closed")?;
                tokio::select! {
                    biased;
                    () = self.running.closed() => Err("process ended".into()),
                    result = stdin.write_all(&bytes) => result.map_err(|e| e.to_string()),
                }
            } else {
                drop(input.take().ok_or("stdin closed")?);
                Ok(())
            }
        })
    }

    fn next(&self) -> BoxFuture<'_, Result<ProcessEvent, String>> {
        Box::pin(async move {
            let mut output = self.output.try_lock().map_err(|_| "concurrent read")?;
            output.recv().await.ok_or("process ended")?
        })
    }
}

struct Pipe<'a> {
    channel: OutputChannel,
    events: &'a mpsc::Sender<Result<ProcessEvent, String>>,
    head: u64,
    keep: usize,
    omitted: u64,
    tail: VecDeque<u8>,
}

impl<'a> Pipe<'a> {
    fn new(
        channel: OutputChannel,
        limit: Option<u64>,
        events: &'a mpsc::Sender<Result<ProcessEvent, String>>,
    ) -> Self {
        Self {
            channel,
            events,
            head: limit.map_or(u64::MAX, |limit| limit.div_ceil(2)),
            keep: usize::try_from(limit.unwrap_or(0).div_euclid(2)).unwrap_or(usize::MAX),
            omitted: 0,
            tail: VecDeque::new(),
        }
    }

    const fn event(&self, bytes: Vec<u8>) -> ProcessEvent {
        match self.channel {
            OutputChannel::Stdout => ProcessEvent::Stdout(bytes),
            OutputChannel::Stderr => ProcessEvent::Stderr(bytes),
        }
    }

    async fn read(&mut self, mut pipe: impl AsyncRead + Unpin) -> io::Result<()> {
        let mut buffer = Vec::with_capacity(64 * 1024);
        while pipe.read_buf(&mut buffer).await? != 0 {
            let count = usize::try_from(self.head)
                .unwrap_or(usize::MAX)
                .min(buffer.len());
            let (head, tail) = buffer.split_at(count);
            if !head.is_empty() {
                self.head = self
                    .head
                    .saturating_sub(u64::try_from(count).expect("count fits"));
                if self
                    .events
                    .send(Ok(self.event(head.to_vec())))
                    .await
                    .is_err()
                {
                    return Ok(());
                }
            }
            self.tail.extend(tail);
            let excess = self.tail.len().saturating_sub(self.keep);
            self.tail.drain(..excess);
            self.omitted = self
                .omitted
                .saturating_add(u64::try_from(excess).unwrap_or(u64::MAX));
            buffer.clear();
        }
        Ok(())
    }

    async fn finish(mut self) {
        if self.omitted > 0 {
            drop(
                self.events
                    .send(Ok(ProcessEvent::Omitted(self.channel, self.omitted)))
                    .await,
            );
        }
        while !self.tail.is_empty() {
            let bytes = self.tail.drain(..self.tail.len().min(64 * 1024)).collect();
            if self.events.send(Ok(self.event(bytes))).await.is_err() {
                break;
            }
        }
    }
}

// === Host ===

impl process::Host for WasmState {}

impl children::Host for WasmState {}
impl children::HostChild for WasmState {}

impl children::HostChildWithStore<WasmState> for HasSelf<WasmState> {
    async fn send(
        store: &Accessor<WasmState, Self>,
        resource: Resource<WasmChild>,
        data: Option<Vec<u8>>,
    ) -> wasmtime::Result<Result<(), String>> {
        let child = store.with(|mut a| a.get().table().get(&resource).cloned())?;
        Ok(child.send(data).await)
    }

    async fn next(
        store: &Accessor<WasmState, Self>,
        resource: Resource<WasmChild>,
    ) -> wasmtime::Result<Result<types::ProcessEvent, String>> {
        let child = store.with(|mut a| a.get().table().get(&resource).cloned())?;
        Ok(child.next().await.map(Into::into))
    }

    fn drop(
        mut store: Access<WasmState, Self>,
        resource: Resource<WasmChild>,
    ) -> wasmtime::Result<()> {
        store.get().table().delete(resource)?;
        Ok(())
    }
}

impl process::HostWithStore<WasmState> for HasSelf<WasmState> {
    fn spawn(
        mut store: Access<WasmState, Self>,
        command: process::Command,
    ) -> wasmtime::Result<Result<Resource<WasmChild>, String>> {
        if let Err(error) = store.get().require_command(&command) {
            return Ok(Err(error));
        }
        match Process::spawn(command) {
            Ok(process) => Ok(Ok(store.get().table().push(process)?)),
            Err(error) => Ok(Err(error.to_string())),
        }
    }

    fn spawn_group(
        mut store: Access<WasmState, Self>,
        command: process::Command,
    ) -> wasmtime::Result<Result<Resource<WasmChild>, String>> {
        if let Err(error) = store.get().require_command(&command) {
            return Ok(Err(error));
        }
        match Process::spawn_group(command) {
            Ok(process) => Ok(Ok(store.get().table().push(process)?)),
            Err(error) => Ok(Err(error.to_string())),
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::{WasmCapabilities, WasmEnvironment};
    use core::assert_matches;
    use std::fs;

    fn command(script: &str) -> process::Command {
        process::Command {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), script.into()],
            cwd: None,
            pipe_stdin: false,
            timeout_ms: None,
            output_limit: None,
            inherit_env: true,
            env: Vec::new(),
        }
    }

    fn run(future: impl Future<Output = ()>) {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime is available")
            .block_on(async {
                tokio::time::timeout(Duration::from_secs(5), future)
                    .await
                    .expect("process completes");
            });
    }

    async fn spawn(process: WasmProcessAccess, command: &process::Command) -> Result<(), String> {
        let capabilities = WasmCapabilities {
            process,
            ..WasmCapabilities::default()
        };
        let environment = WasmEnvironment {
            granted: capabilities.granted(),
            process: capabilities.process.into(),
            ..WasmEnvironment::default()
        };
        let mut config = wasmtime::Config::new();
        config.wasm_component_model_async(true);
        let engine = wasmtime::Engine::new(&config).expect("engine is available");
        let results = WasmState::new(environment, None)
            .into_store(&engine)
            .run_concurrent(async |accessor| {
                let mut results = Vec::new();
                for spawn in [
                    <HasSelf<WasmState> as process::HostWithStore<WasmState>>::spawn,
                    <HasSelf<WasmState> as process::HostWithStore<WasmState>>::spawn_group,
                ] {
                    let spawned = accessor.with(|access| spawn(access, command.clone()));
                    results.push(match spawned.expect("spawning does not trap") {
                        Ok(child) => {
                            let exit = <HasSelf<WasmState> as children::HostChildWithStore<
                                WasmState,
                            >>::next(accessor, child)
                            .await
                            .expect("waiting does not trap")
                            .expect("process exits");
                            assert_matches!(
                                exit,
                                types::ProcessEvent::Exit(types::WorkspaceExit::Code(0))
                            );
                            Ok(())
                        }
                        Err(error) => Err(error),
                    });
                }
                results
            })
            .await
            .expect("store runs");
        let [spawned, grouped] = results.try_into().expect("both spawns ran");
        if spawned.is_err() || cfg!(any(target_os = "linux", target_os = "macos")) {
            assert_eq!(grouped, spawned);
        }
        spawned
    }

    #[test]
    fn spawning_requires_a_matching_grant() {
        let path = std::env::temp_dir().join(format!("fleet-process-{}", std::process::id()));
        drop(fs::remove_file(&path));
        let mut requested = command("echo spawned >> \"$1\"");
        requested
            .args
            .extend(["sh".into(), path.to_str().unwrap().into()]);
        requested.inherit_env = false;
        requested.env = vec![("SECRET".into(), Some("hidden".into()))];
        let allowed = WasmCommand {
            program: "/bin/sh".into(),
            args: requested.args.clone(),
            cwd: None,
            inherit_env: false,
            env: vec!["SECRET".into()],
        };
        let at = |cwd: &str| WasmCommand {
            cwd: Some(cwd.into()),
            ..allowed.clone()
        };
        let with = |change: fn(&mut process::Command)| {
            let mut command = requested.clone();
            change(&mut command);
            command
        };

        run(async {
            for process in [WasmProcessAccess::None, WasmProcessAccess::Commands(vec![])] {
                assert_eq!(
                    spawn(process, &requested).await.unwrap_err(),
                    "this provider was not granted process"
                );
            }
            assert_eq!(
                spawn(WasmProcessAccess::Commands(vec![at("/")]), &requested)
                    .await
                    .unwrap_err(),
                "this provider was not granted the command /bin/sh"
            );
            let denied = async |allowed: WasmCommand, command: process::Command| {
                assert_eq!(
                    spawn(WasmProcessAccess::Commands(vec![allowed]), &command)
                        .await
                        .unwrap_err(),
                    format!(
                        "this provider was not granted the command {}",
                        command.program
                    )
                );
            };
            for command in [
                with(|command| command.program = "sh".into()),
                with(|command| command.args.push("-x".into())),
                with(|command| drop(command.args.pop())),
                with(|command| command.args.swap(2, 3)),
                with(|command| command.env.push(("OTHER".into(), Some("hidden".into())))),
                with(|command| command.env.push(("OTHER".into(), None))),
                with(|command| command.inherit_env = true),
                with(|command| command.cwd = Some("/".into())),
            ] {
                denied(allowed.clone(), command).await;
            }
            denied(at("/tmp"), with(|command| command.cwd = Some("/".into()))).await;
            assert!(!path.exists());

            let inheriting = WasmCommand {
                inherit_env: true,
                ..allowed.clone()
            };
            for process in [
                WasmProcessAccess::Any,
                WasmProcessAccess::Commands(vec![allowed.clone()]),
                WasmProcessAccess::Commands(vec![inheriting]),
                WasmProcessAccess::Commands(vec![at("/"), allowed.clone()]),
            ] {
                spawn(process, &requested).await.unwrap();
            }
        });

        fs::remove_file(&path).unwrap();
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn waiting_for_a_process_group_cleans_up_after_its_leader_exits() {
        run(async {
            let child = Process::spawn_group(command("sleep 60 & printf ready; exit 7")).unwrap();
            assert_eq!(
                child.next().await.unwrap(),
                ProcessEvent::Stdout(b"ready".to_vec())
            );
            assert_eq!(
                child.next().await.unwrap(),
                ProcessEvent::Exit(WorkspaceExit::Code(7))
            );
        });
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn dropping_a_process_group_terminates_descendants() {
        run(async {
            let path = std::env::temp_dir().join(format!("fleet-group-{}", std::process::id()));
            let mut cmd = command(r#"(sleep 0.2; touch "$1") & printf ready; wait"#);
            cmd.args
                .extend(["sh".into(), path.to_str().unwrap().into()]);
            let child = Process::spawn_group(cmd).unwrap();
            assert_eq!(
                child.next().await.unwrap(),
                ProcessEvent::Stdout(b"ready".to_vec())
            );
            drop(child);
            tokio::time::sleep(Duration::from_millis(400)).await;
            assert!(!path.exists());
        });
    }
}
