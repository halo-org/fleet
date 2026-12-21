use crate::{
    WasmCapability, WasmState,
    bindings::{types, workspace_access},
};
use core::fmt;
use fleet_core::{AgentId, ToolCallId};
use fleet_kit::{
    BoundWorkspace, CapturedOutput, WorkspaceAccess, WorkspaceExit, WorkspaceOutput,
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
    Tools(Arc<dyn Fn(AgentId, ToolCallId, bool) -> Session + Send + Sync>),
    Generation(Arc<dyn Opener>),
}

#[derive(Clone)]
pub struct Session {
    live: Option<Arc<dyn Opener>>,
    pinned: Option<Arc<dyn Opener>>,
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
    /// Supplies live and invocation-pinned agent access. The last argument permits creating a pin
    /// during execution. Interruption receives only the existing pin.
    pub fn tools<W, P>(
        factory: impl Fn(AgentId, ToolCallId, bool) -> (W, P) + Send + Sync + 'static,
    ) -> Self
    where
        W: WorkspaceAccess<Binding: Send + Sync + 'static> + Send + Sync + 'static,
        P: WorkspaceAccess<Binding: Send + Sync + 'static> + Send + Sync + 'static,
    {
        Self(Grant::Tools(Arc::new(move |agent, call, executing| {
            let (live, pinned) = factory(agent, call, executing);
            Session {
                live: executing.then(|| Arc::new(live) as Arc<dyn Opener>),
                pinned: Some(Arc::new(pinned)),
            }
        })))
    }

    /// Grants one host-selected provider environment to model generation only.
    pub fn generation<W>(workspace: W) -> Self
    where
        W: WorkspaceAccess<Binding: Send + Sync + 'static> + Send + Sync + 'static,
    {
        Self(Grant::Generation(Arc::new(workspace)))
    }

    pub(crate) fn for_call(
        &self,
        agent: AgentId,
        call: ToolCallId,
        executing: bool,
    ) -> Option<Session> {
        match &self.0 {
            Grant::Tools(factory) => Some(factory(agent, call, executing)),
            Grant::Generation(_) => None,
        }
    }

    pub(crate) fn for_generation(&self) -> Option<Session> {
        match &self.0 {
            Grant::Generation(access) => Some(Session {
                live: Some(access.clone()),
                pinned: None,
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
        open(store, |session| session.live).await
    }

    async fn open_pinned(
        store: &Accessor<WasmState, Self>,
    ) -> wasmtime::Result<Result<Resource<Binding>>> {
        open(store, |session| session.pinned).await
    }
}

async fn open(
    store: &Accessor<WasmState, HasSelf<WasmState>>,
    select: impl FnOnce(Session) -> Option<Arc<dyn Opener>>,
) -> wasmtime::Result<Result<Resource<Binding>>> {
    let access = store.with(|mut access| {
        let state = access.get();
        state
            .workspace_access()
            .and_then(select)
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

fn operations(
    store: &Accessor<WasmState, HasSelf<WasmState>>,
    resource: &Resource<Binding>,
) -> wasmtime::Result<Arc<dyn Operations>> {
    store.with(|mut access| Ok(access.get().table().get(resource)?.0.clone()))
}

impl workspace_access::HostWorkspaceBindingWithStore<WasmState> for HasSelf<WasmState> {
    async fn read(
        store: &Accessor<WasmState, Self>,
        binding: Resource<Binding>,
        path: String,
        limit: u64,
    ) -> wasmtime::Result<Result<Vec<u8>>> {
        Ok(operations(store, &binding)?.read(path, limit).await)
    }

    async fn write(
        store: &Accessor<WasmState, Self>,
        binding: Resource<Binding>,
        file: types::WorkspaceWrite,
    ) -> wasmtime::Result<Result<()>> {
        Ok(operations(store, &binding)?.write(file).await)
    }

    async fn exec(
        store: &Accessor<WasmState, Self>,
        binding: Resource<Binding>,
        is_retry: bool,
        command: types::WorkspaceCommand,
    ) -> wasmtime::Result<Result<types::WorkspaceOutput>> {
        Ok(operations(store, &binding)?.exec(is_retry, command).await)
    }

    async fn cancel(
        store: &Accessor<WasmState, Self>,
        binding: Resource<Binding>,
        id: String,
    ) -> wasmtime::Result<Result<()>> {
        Ok(operations(store, &binding)?.cancel(id).await)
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
