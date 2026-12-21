use crate::{
    WasmCapability, WasmState,
    bindings::{types, workspace_access},
};
use core::fmt;
use fleet_core::{AgentId, ToolCallId};
use fleet_kit::{
    BoundWorkspace, CallState, CapturedOutput, WorkspaceAccess, WorkspaceExit, WorkspaceOutput,
    WorkspacesErrorKind,
};
use futures_util::future::BoxFuture;
use std::sync::Arc;
use wasmtime::component::{Access, Accessor, HasSelf, Resource};

/// A workspace grant. The host activates it only at the matching entry point.
#[derive(Clone)]
pub struct WasmWorkspaceAccess(Grant);

#[derive(Clone)]
enum Grant {
    Tools(Arc<Factory>),
    Generation(Arc<dyn Opener>),
}

type Factory = dyn Fn(AgentId, ToolCallId, &str, bool) -> (Session, crate::wasm_call_state::Checkpoint)
    + Send
    + Sync;

#[derive(Clone)]
pub struct Session {
    access: Arc<dyn Opener>,
    cancel_only: bool,
}

pub struct Binding(Arc<dyn Operations>);

type Result<T> = core::result::Result<T, types::WorkspacesError>;

trait Opener: Send + Sync {
    fn open(&self) -> BoxFuture<'_, Result<Binding>>;
}

trait Operations: Send + Sync {
    fn read(&self, path: String, limit: u64) -> BoxFuture<'_, Result<Vec<u8>>>;
    fn write(&self, file: types::WorkspaceWrite) -> BoxFuture<'_, Result<()>>;
    fn exec(
        &self,
        is_retry: bool,
        command: types::WorkspaceCommand,
    ) -> BoxFuture<'_, Result<types::WorkspaceOutput>>;
    fn cancel(&self, id: String) -> BoxFuture<'_, Result<()>>;
}

impl WasmWorkspaceAccess {
    /// Shares one host session between workspace access and the tool's call state.
    /// Requires `WasmProvider::with_publication`. Supersedes `WasmCapabilities::call_state`.
    /// The last arguments identify the published tool and whether this is execution (not cleanup).
    pub fn tools<W>(
        factory: impl Fn(AgentId, ToolCallId, &str, bool) -> W + Send + Sync + 'static,
    ) -> Self
    where
        W: WorkspaceAccess<Binding: Send + Sync + 'static> + CallState + Send + Sync + 'static,
    {
        Self(Grant::Tools(Arc::new(
            move |agent, call, name, executing| {
                let access = Arc::new(factory(agent, call, name, executing));
                let cancel_only = !executing;
                let checkpoint = crate::wasm_call_state::Checkpoint::new(access.clone(), executing);
                (
                    Session {
                        access,
                        cancel_only,
                    },
                    checkpoint,
                )
            },
        )))
    }

    /// Grants one host-selected provider environment to model generation only.
    pub fn generation<W>(workspace: W) -> Self
    where
        W: WorkspaceAccess<Binding: Send + Sync + 'static> + Send + Sync + 'static,
    {
        Self(Grant::Generation(Arc::new(workspace)))
    }

    pub(crate) const fn needs_publication(&self) -> bool {
        matches!(self.0, Grant::Tools(_))
    }

    pub(crate) fn for_call(
        &self,
        agent: AgentId,
        call: ToolCallId,
        name: &str,
        executing: bool,
    ) -> Option<(Session, crate::wasm_call_state::Checkpoint)> {
        match &self.0 {
            Grant::Tools(factory) => Some(factory(agent, call, name, executing)),
            Grant::Generation(_) => None,
        }
    }

    pub(crate) fn for_generation(&self) -> Option<Session> {
        match &self.0 {
            Grant::Generation(access) => Some(Session {
                access: access.clone(),
                cancel_only: false,
            }),
            Grant::Tools(_) => None,
        }
    }
}

impl fmt::Debug for WasmWorkspaceAccess {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WasmWorkspaceAccess")
            .finish_non_exhaustive()
    }
}

impl<W: WorkspaceAccess<Binding: Send + Sync + 'static> + Send + Sync> Opener for W {
    fn open(&self) -> BoxFuture<'_, Result<Binding>> {
        Box::pin(async move {
            let binding = WorkspaceAccess::open(self)
                .await
                .map_err(|source| error(&source))?;
            Ok(Binding(Arc::new(binding)))
        })
    }
}

impl<W: BoundWorkspace + Send + Sync> Operations for W {
    fn read(&self, path: String, limit: u64) -> BoxFuture<'_, Result<Vec<u8>>> {
        Box::pin(async move {
            BoundWorkspace::read(self, &path, limit)
                .await
                .map_err(|source| error(&source))
        })
    }

    fn write(&self, file: types::WorkspaceWrite) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            let file = fleet_kit::WorkspaceWrite {
                path: file.path,
                content: file.content,
                expected: file.expected,
                create_parents: file.create_parents,
            };
            BoundWorkspace::write(self, file)
                .await
                .map_err(|source| error(&source))
        })
    }

    fn exec(
        &self,
        is_retry: bool,
        command: types::WorkspaceCommand,
    ) -> BoxFuture<'_, Result<types::WorkspaceOutput>> {
        Box::pin(async move {
            let command = fleet_kit::WorkspaceCommand {
                id: command.id,
                program: command.program,
                args: command.args,
                env: command.env.into_iter().collect(),
                cwd: command.cwd,
                stdin: command.stdin,
                timeout_ms: command.timeout_ms,
                output_limit: command.output_limit,
            };
            BoundWorkspace::exec(self, is_retry, command)
                .await
                .map(convert_output)
                .map_err(|source| error(&source))
        })
    }

    fn cancel(&self, id: String) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            BoundWorkspace::cancel(self, &id)
                .await
                .map_err(|source| error(&source))
        })
    }
}

impl workspace_access::Host for WasmState {}
impl workspace_access::HostWorkspaceBinding for WasmState {}

impl workspace_access::HostWithStore<WasmState> for HasSelf<WasmState> {
    async fn open(
        store: &Accessor<WasmState, Self>,
    ) -> wasmtime::Result<Result<Resource<Binding>>> {
        let access = store.with(|mut access| {
            let state = access.get();
            state
                .workspace_access()
                .map(|session| session.access)
                .ok_or_else(|| types::WorkspacesError {
                    kind: types::WorkspacesErrorKind::Other,
                    message: state.unavailable(
                        WasmCapability::WorkspaceAccess,
                        "workspace access is not available in this operation",
                    ),
                })
        });
        let result = match access {
            Ok(access) => access.open().await,
            Err(error) => Err(error),
        };
        match result {
            Ok(binding) => Ok(Ok(
                store.with(|mut access| access.get().table().push(binding))?
            )),
            Err(error) => Ok(Err(error)),
        }
    }
}

fn operations(
    store: &Accessor<WasmState, HasSelf<WasmState>>,
    resource: &Resource<Binding>,
) -> wasmtime::Result<Result<Arc<dyn Operations>>> {
    store.with(|mut access| {
        let state = access.get();
        if state
            .workspace_access()
            .is_none_or(|session| session.cancel_only)
        {
            return Ok(Err(types::WorkspacesError {
                kind: types::WorkspacesErrorKind::Other,
                message: "only cancellation is permitted during interruption".into(),
            }));
        }
        Ok(Ok(state.table().get(resource)?.0.clone()))
    })
}

impl workspace_access::HostWorkspaceBindingWithStore<WasmState> for HasSelf<WasmState> {
    async fn read(
        store: &Accessor<WasmState, Self>,
        binding: Resource<Binding>,
        path: String,
        limit: u64,
    ) -> wasmtime::Result<Result<Vec<u8>>> {
        Ok(match operations(store, &binding)? {
            Ok(ops) => ops.read(path, limit).await,
            Err(error) => Err(error),
        })
    }

    async fn write(
        store: &Accessor<WasmState, Self>,
        binding: Resource<Binding>,
        file: types::WorkspaceWrite,
    ) -> wasmtime::Result<Result<()>> {
        Ok(match operations(store, &binding)? {
            Ok(ops) => ops.write(file).await,
            Err(error) => Err(error),
        })
    }

    async fn exec(
        store: &Accessor<WasmState, Self>,
        binding: Resource<Binding>,
        is_retry: bool,
        command: types::WorkspaceCommand,
    ) -> wasmtime::Result<Result<types::WorkspaceOutput>> {
        Ok(match operations(store, &binding)? {
            Ok(ops) => ops.exec(is_retry, command).await,
            Err(error) => Err(error),
        })
    }

    async fn cancel(
        store: &Accessor<WasmState, Self>,
        binding: Resource<Binding>,
        id: String,
    ) -> wasmtime::Result<Result<()>> {
        let operations = store.with(|mut access| {
            access
                .get()
                .table()
                .get(&binding)
                .map(|binding| binding.0.clone())
        })?;
        Ok(operations.cancel(id).await)
    }

    fn drop(
        mut store: Access<WasmState, Self>,
        binding: Resource<Binding>,
    ) -> wasmtime::Result<()> {
        store.get().table().delete(binding)?;
        Ok(())
    }
}

fn convert_output(output: WorkspaceOutput) -> types::WorkspaceOutput {
    let captured = |output: CapturedOutput| types::CapturedOutput {
        head: output.head,
        omitted: output.omitted,
        tail: output.tail,
    };
    types::WorkspaceOutput {
        exit: match output.exit {
            WorkspaceExit::Code(code) => types::WorkspaceExit::Code(code),
            WorkspaceExit::Terminated => types::WorkspaceExit::Terminated,
            WorkspaceExit::TimedOut => types::WorkspaceExit::TimedOut,
        },
        stdout: captured(output.stdout),
        stderr: captured(output.stderr),
    }
}

fn error(error: &impl fleet_core::Error<WorkspacesErrorKind>) -> types::WorkspacesError {
    let mut message = error.to_string();
    let mut source = error.source();
    while let Some(error) = source {
        message.push_str(": ");
        message.push_str(&error.to_string());
        source = error.source();
    }
    types::WorkspacesError {
        kind: match error.kind() {
            WorkspacesErrorKind::NotFound => types::WorkspacesErrorKind::NotFound,
            WorkspacesErrorKind::InvalidConfiguration => {
                types::WorkspacesErrorKind::InvalidConfiguration
            }
            WorkspacesErrorKind::FileNotFound => types::WorkspacesErrorKind::FileNotFound,
            WorkspacesErrorKind::FileTooLarge => types::WorkspacesErrorKind::FileTooLarge,
            WorkspacesErrorKind::FileChanged => types::WorkspacesErrorKind::FileChanged,
            WorkspacesErrorKind::UnsafeToRetry => types::WorkspacesErrorKind::UnsafeToRetry,
            WorkspacesErrorKind::Other => types::WorkspacesErrorKind::Other,
        },
        message,
    }
}
