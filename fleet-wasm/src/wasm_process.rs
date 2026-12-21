#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::wasm_process_group::ProcessGroup;
use crate::{
    WasmCapability, WasmState,
    bindings::{children, process, types},
};
use core::{
    cfg_select,
    task::{Context, Poll},
};
use fleet_kit::{ProcessEvent, WorkspaceExit, WorkspaceProcess};
use futures_util::{
    FutureExt as _, StreamExt as _,
    future::{BoxFuture, Shared, poll_fn},
    stream::{self, BoxStream},
};
use std::{
    io,
    process::{ExitStatus, Stdio},
    sync::{Arc, Mutex},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt as _, AsyncWriteExt as _},
    process::{Child, ChildStdin, Command},
    sync::Mutex as AsyncMutex,
};
use wasmtime::component::{Access, Accessor, HasSelf, Resource};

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

pub struct WasmProcess {
    child: Arc<Mutex<Process>>,
    exit: Shared<BoxFuture<'static, Result<WorkspaceExit, String>>>,
}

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
}

impl WasmProcess {
    fn spawn(command: process::Command) -> io::Result<Self> {
        Ok(Self::new(Process::Child(Self::command(command).spawn()?)))
    }

    fn spawn_group(command: process::Command) -> io::Result<Self> {
        cfg_select! {
            any(target_os = "linux", target_os = "macos") => {
                let group = ProcessGroup::spawn(Self::command(command))?;
                Ok(Self::new(Process::Group(group)))
            }
            _ => {
                drop(command);
                Err(io::Error::new(io::ErrorKind::Unsupported, "process groups are not supported on this platform"))
            }
        }
    }

    fn command(command: process::Command) -> Command {
        let mut builder = Command::new(command.program);
        builder
            .args(command.args)
            .stdin(Stdio::piped())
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

        builder
    }

    fn new(child: Process) -> Self {
        let child = Arc::new(Mutex::new(child));
        let waiting_child = child.clone();
        let exit = poll_fn(move |cx| {
            waiting_child
                .lock()
                .expect("process lock is not poisoned")
                .poll_wait(cx)
        })
        .map(|result| {
            result
                .map(|status| {
                    status
                        .code()
                        .map_or(WorkspaceExit::Terminated, WorkspaceExit::Code)
                })
                .map_err(|error| error.to_string())
        })
        .boxed()
        .shared();

        Self { child, exit }
    }

    fn kill(&self) -> io::Result<()> {
        self.child
            .lock()
            .expect("process lock is not poisoned")
            .kill()
    }
}

impl Drop for WasmProcess {
    fn drop(&mut self) {
        drop(self.kill());
    }
}

// === Host ===

impl process::Host for WasmState {}

pub type WasmChild = Arc<dyn WorkspaceProcess>;

struct Local {
    process: WasmProcess,
    input: AsyncMutex<Option<ChildStdin>>,
    output: AsyncMutex<BoxStream<'static, Result<ProcessEvent, String>>>,
}

fn local(process: WasmProcess) -> WasmChild {
    let (input, stdout, stderr) = {
        let mut owner = process.child.lock().expect("process lock is not poisoned");
        let child = owner.child();
        (
            child.stdin.take(),
            child.stdout.take().expect("piped stdout"),
            child.stderr.take().expect("piped stderr"),
        )
    };
    let output = stream::select(
        pipe(stdout, ProcessEvent::Stdout),
        pipe(stderr, ProcessEvent::Stderr),
    );
    Arc::new(Local {
        process,
        input: AsyncMutex::new(input),
        output: AsyncMutex::new(output.boxed()),
    })
}

fn pipe(
    reader: impl AsyncRead + Unpin,
    event: fn(Vec<u8>) -> ProcessEvent,
) -> impl futures_util::Stream<Item = Result<ProcessEvent, String>> {
    stream::try_unfold(reader, move |mut reader| async move {
        let mut data = Vec::with_capacity(64 * 1024);
        let count = reader
            .read_buf(&mut data)
            .await
            .map_err(|e| e.to_string())?;
        Ok((count != 0).then(|| (event(data), reader)))
    })
}

impl WorkspaceProcess for Local {
    fn send(&self, data: Option<Vec<u8>>) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            let mut input = self.input.try_lock().map_err(|_| "concurrent send")?;
            if let Some(bytes) = data {
                let stdin = input.as_mut().ok_or("stdin closed")?;
                stdin.write_all(&bytes).await.map_err(|e| e.to_string())?;
            } else {
                drop(input.take().ok_or("stdin closed")?);
            }
            Ok(())
        })
    }

    fn next(&self) -> BoxFuture<'_, Result<ProcessEvent, String>> {
        Box::pin(async move {
            let mut output = self.output.try_lock().map_err(|_| "concurrent read")?;
            let mut exit = self.process.exit.clone();
            let mut status = Poll::Pending;
            poll_fn(|cx| {
                if status.is_pending() {
                    status = exit.poll_unpin(cx)?;
                }
                match output.poll_next_unpin(cx) {
                    Poll::Ready(Some(event)) => Poll::Ready(event),
                    Poll::Ready(None) => status.map(|exit| Ok(ProcessEvent::Exit(exit))),
                    Poll::Pending => Poll::Pending,
                }
            })
            .await
        })
    }
}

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
        match WasmProcess::spawn(command) {
            Ok(process) => Ok(Ok(store.get().table().push(local(process))?)),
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
        match WasmProcess::spawn_group(command) {
            Ok(process) => Ok(Ok(store.get().table().push(local(process))?)),
            Err(error) => Ok(Err(error.to_string())),
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::{WasmCapabilities, WasmEnvironment};
    use core::{assert_matches, time::Duration};
    use futures_util::future::{join, join4};
    use std::fs;

    fn command(script: &str) -> process::Command {
        process::Command {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), script.into()],
            cwd: None,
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
    fn spawn_streams_input_and_output() {
        run(async {
            let process = WasmProcess::spawn(command("cat; printf error >&2; exit 7")).unwrap();
            let (mut stdin, mut stdout, mut stderr) = {
                let mut process = process.child.lock().unwrap();
                let child = process.child();
                (
                    child.stdin.take().unwrap(),
                    child.stdout.take().unwrap(),
                    child.stderr.take().unwrap(),
                )
            };
            let input = vec![42; 128 * 1024];
            let mut output = Vec::new();
            let mut error = Vec::new();

            let (written, read_output, read_error, (exit_a, exit_b)) = join4(
                async {
                    let result = stdin.write_all(&input).await;
                    drop(stdin);
                    result
                },
                stdout.read_to_end(&mut output),
                stderr.read_to_end(&mut error),
                join(process.exit.clone(), process.exit.clone()),
            )
            .await;
            written.unwrap();
            read_output.unwrap();
            read_error.unwrap();
            let exit_a = exit_a.unwrap();
            let exit_b = exit_b.unwrap();

            assert_eq!(output, input);
            assert_eq!(error, b"error");
            assert!(matches!(exit_a, WorkspaceExit::Code(7)));
            assert!(matches!(exit_b, WorkspaceExit::Code(7)));
        });
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn dropping_a_process_group_terminates_descendants() {
        run(async {
            let process =
                WasmProcess::spawn_group(command("sleep 60 & printf ready; wait")).unwrap();
            let mut stdout = process.child.lock().unwrap().child().stdout.take().unwrap();
            let exit = process.exit.clone();
            let mut ready = [0; 5];
            stdout.read_exact(&mut ready).await.unwrap();

            drop(process);
            let exit = exit.await.unwrap();
            let mut remaining = Vec::new();
            stdout.read_to_end(&mut remaining).await.unwrap();

            assert!(matches!(exit, WorkspaceExit::Terminated));
            assert_eq!(remaining, b"");
        });
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn waiting_for_a_process_group_cleans_up_after_its_leader_exits() {
        run(async {
            let process =
                WasmProcess::spawn_group(command("sleep 60 & printf ready; exit 7")).unwrap();
            let mut stdout = process.child.lock().unwrap().child().stdout.take().unwrap();
            let mut output = Vec::new();

            let (exit, read) = join(process.exit.clone(), stdout.read_to_end(&mut output)).await;
            let exit = exit.unwrap();
            read.unwrap();
            process.kill().unwrap();
            drop(process);

            assert!(matches!(exit, WorkspaceExit::Code(7)));
            assert_eq!(output, b"ready");
        });
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn next_waits_for_descendant_pipes_after_leader_exit() {
        run(async {
            let process =
                WasmProcess::spawn_group(command("sleep 60 & sleep 0.2; exit 7")).unwrap();
            let child = local(process);
            let event = child.next().await.unwrap();
            assert_eq!(event, ProcessEvent::Exit(WorkspaceExit::Code(7)));
        });
    }

    #[test]
    fn drop_terminates_child() {
        run(async {
            let process = WasmProcess::spawn(command("read value")).unwrap();
            let stdin = process.child.lock().unwrap().child().stdin.take().unwrap();
            let mut exit = core::pin::pin!(process.exit.clone());

            assert!(exit.as_mut().now_or_never().is_none());

            drop(process);
            let exit = exit.await.unwrap();

            assert!(matches!(exit, WorkspaceExit::Terminated));
            drop(stdin);
        });
    }
}
