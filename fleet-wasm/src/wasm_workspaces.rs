use crate::{
    WasmEnvironment, WasmError, WasmState, WasmWorkers,
    bindings::{types, workspaces::WorkspaceProviderPre},
};
use core::{
    pin::Pin,
    task::{Context, Poll},
};
use fleet_kit::{
    Workspace, WorkspaceCommand, WorkspaceContext, WorkspaceEvent, WorkspaceEvents, WorkspaceExit,
    WorkspaceWrite,
};
use futures_channel::{mpsc, oneshot};
use futures_util::{Sink as _, StreamExt as _, future::BoxFuture, stream};
use std::sync::{Arc, Mutex};
use tokio::task::JoinSet;
use wasmtime::{
    Store, StoreContextMut,
    component::{InstancePre, Source, StreamConsumer, StreamResult},
};

/// A WebAssembly workspace provider.
#[derive(Clone)]
pub struct WasmWorkspaces {
    instance: WorkspaceProviderPre<WasmState>,
    environment: WasmEnvironment,
    workers: Option<WasmWorkers>,
}

impl WasmWorkspaces {
    pub(crate) fn new(
        instance: InstancePre<WasmState>,
        environment: WasmEnvironment,
        workers: Option<WasmWorkers>,
    ) -> Result<Self, WasmError> {
        Ok(Self {
            instance: WorkspaceProviderPre::new(instance).map_err(WasmError::runtime)?,
            environment,
            workers,
        })
    }

    fn store(&self) -> Store<WasmState> {
        WasmState::new(self.environment.clone(), self.workers.clone())
            .into_store(self.instance.engine())
    }

    pub(crate) async fn get(&self, name: &str) -> Result<Option<Workspace>, WasmError> {
        let mut store = self.store();
        let instance = self
            .instance
            .instantiate_async(&mut store)
            .await
            .map_err(WasmError::runtime)?;
        let workspace = store
            .run_concurrent(async |accessor| {
                instance
                    .fleet_providers_workspaces()
                    .call_get(accessor, name.into())
                    .await
            })
            .await
            .flatten()
            .map_err(WasmError::runtime)?
            .map_err(WasmError::from_workspace)?;

        workspace.map(TryInto::try_into).transpose()
    }

    pub(crate) async fn open(
        &self,
        name: &str,
        context: &WorkspaceContext,
    ) -> Result<(), WasmError> {
        let mut store = self.store();
        let instance = self
            .instance
            .instantiate_async(&mut store)
            .await
            .map_err(WasmError::runtime)?;
        store
            .run_concurrent(async |accessor| {
                instance
                    .fleet_providers_workspaces()
                    .call_open(accessor, types::WorkspaceContext::new(name, context))
                    .await
            })
            .await
            .flatten()
            .map_err(WasmError::runtime)?
            .map_err(WasmError::from_workspace)
    }

    pub(crate) async fn release(
        &self,
        name: &str,
        context: &WorkspaceContext,
    ) -> Result<(), WasmError> {
        let mut store = self.store();
        let instance = self
            .instance
            .instantiate_async(&mut store)
            .await
            .map_err(WasmError::runtime)?;
        store
            .run_concurrent(async |accessor| {
                instance
                    .fleet_providers_workspaces()
                    .call_release(accessor, types::WorkspaceContext::new(name, context))
                    .await
            })
            .await
            .flatten()
            .map_err(WasmError::runtime)?
            .map_err(WasmError::from_workspace)
    }

    pub(crate) async fn cancel(
        &self,
        name: &str,
        context: &WorkspaceContext,
        id: &str,
    ) -> Result<(), WasmError> {
        let mut store = self.store();
        let instance = self
            .instance
            .instantiate_async(&mut store)
            .await
            .map_err(WasmError::runtime)?;
        store
            .run_concurrent(async |accessor| {
                instance
                    .fleet_providers_workspaces()
                    .call_cancel(
                        accessor,
                        types::WorkspaceContext::new(name, context),
                        id.into(),
                    )
                    .await
            })
            .await
            .flatten()
            .map_err(WasmError::runtime)?
            .map_err(WasmError::from_workspace)
    }

    pub(crate) async fn read(
        &self,
        name: &str,
        context: &WorkspaceContext,
        path: &str,
        limit: u64,
    ) -> Result<Vec<u8>, WasmError> {
        let mut store = self.store();
        let instance = self
            .instance
            .instantiate_async(&mut store)
            .await
            .map_err(WasmError::runtime)?;
        store
            .run_concurrent(async |accessor| {
                instance
                    .fleet_providers_workspaces()
                    .call_read(
                        accessor,
                        types::WorkspaceContext::new(name, context),
                        path.into(),
                        limit,
                    )
                    .await
            })
            .await
            .flatten()
            .map_err(WasmError::runtime)?
            .map_err(WasmError::from_workspace)
    }

    pub(crate) async fn write(
        &self,
        name: &str,
        context: &WorkspaceContext,
        file: &WorkspaceWrite,
    ) -> Result<(), WasmError> {
        let mut store = self.store();
        let instance = self
            .instance
            .instantiate_async(&mut store)
            .await
            .map_err(WasmError::runtime)?;
        store
            .run_concurrent(async |accessor| {
                instance
                    .fleet_providers_workspaces()
                    .call_write(
                        accessor,
                        types::WorkspaceContext::new(name, context),
                        file.into(),
                    )
                    .await
            })
            .await
            .flatten()
            .map_err(WasmError::runtime)?
            .map_err(WasmError::from_workspace)
    }

    pub(crate) async fn exec(
        &self,
        name: &str,
        context: &WorkspaceContext,
        is_retry: bool,
        command: &WorkspaceCommand,
    ) -> Result<WorkspaceEvents<WasmError>, WasmError> {
        let mut store = self.store();
        let instance = self
            .instance
            .instantiate_async(&mut store)
            .await
            .map_err(WasmError::runtime)?;
        let output = store
            .run_concurrent(async |accessor| {
                instance
                    .fleet_providers_workspaces()
                    .call_exec(
                        accessor,
                        types::WorkspaceContext::new(name, context),
                        is_retry,
                        command.into(),
                    )
                    .await
            })
            .await
            .flatten()
            .map_err(WasmError::runtime)?
            .map_err(WasmError::from_workspace)?;

        let (sender, receiver) = mpsc::channel(0);
        let (exit, finished) = oneshot::channel();
        output
            .pipe(
                &mut store,
                Output {
                    sender,
                    exit: Some(exit),
                },
            )
            .map_err(WasmError::runtime)?;

        let run = async move {
            store
                .run_concurrent(async |_| finished.await)
                .await
                .map_err(WasmError::runtime)?
                .map_err(|_| WasmError::provider("workspace stream ended without exit".into()))?
        };
        let owner = Execution(Arc::new(Mutex::new(Some(Box::pin(run)))));
        let mut driver = JoinSet::new();
        driver.spawn(Execution(owner.0.clone()));
        let terminal = stream::once(async move {
            let exit = driver
                .join_next()
                .await
                .expect("one execution")
                .map_err(|source| WasmError::runtime(wasmtime::Error::new(source)))?;
            drop(owner);
            exit.map(WorkspaceEvent::Exit)
        });
        Ok(Box::pin(receiver.map(Ok).chain(terminal)))
    }
}

type Run = BoxFuture<'static, Result<WorkspaceExit, WasmError>>;

/// Either the reader or the driver can drop the Store synchronously between polls.
struct Execution(Arc<Mutex<Option<Run>>>);

impl Future for Execution {
    type Output = Result<WorkspaceExit, WasmError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut run = self.0.lock().expect("execution lock is not poisoned");
        run.as_mut().map_or_else(
            || Poll::Ready(Err(WasmError::provider("workspace reader closed".into()))),
            |run| run.as_mut().poll(cx),
        )
    }
}

impl Drop for Execution {
    fn drop(&mut self) {
        let mut run = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *run = None;
    }
}

struct Output {
    sender: mpsc::Sender<WorkspaceEvent>,
    exit: Option<oneshot::Sender<Result<WorkspaceExit, WasmError>>>,
}

impl Output {
    fn finish(
        &mut self,
        result: Result<WorkspaceExit, WasmError>,
    ) -> Poll<wasmtime::Result<StreamResult>> {
        drop(self.exit.take().expect("first terminal event").send(result));
        Poll::Ready(Ok(StreamResult::Dropped))
    }
}

impl StreamConsumer<WasmState> for Output {
    type Item = Result<types::WorkspaceEvent, types::WorkspacesError>;

    fn poll_consume(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        store: StoreContextMut<WasmState>,
        mut source: Source<'_, Self::Item>,
        finish: bool,
    ) -> Poll<wasmtime::Result<StreamResult>> {
        match Pin::new(&mut self.sender).poll_ready(cx) {
            Poll::Ready(Ok(())) => {}
            Poll::Ready(Err(_)) => return Poll::Ready(Ok(StreamResult::Dropped)),
            Poll::Pending if finish => return Poll::Ready(Ok(StreamResult::Cancelled)),
            Poll::Pending => return Poll::Pending,
        }
        let mut item = None;
        source.read(store, &mut item)?;
        if let Some(item) = item {
            let event = match item {
                Ok(types::WorkspaceEvent::Stdout(bytes)) => WorkspaceEvent::Stdout(bytes),
                Ok(types::WorkspaceEvent::Stderr(bytes)) => WorkspaceEvent::Stderr(bytes),
                Ok(types::WorkspaceEvent::Exit(exit)) => return self.finish(Ok(exit.into())),
                Err(error) => return self.finish(Err(WasmError::from_workspace(error))),
            };
            if Pin::new(&mut self.sender).start_send(event).is_err() {
                return Poll::Ready(Ok(StreamResult::Dropped));
            }
        }
        Poll::Ready(Ok(StreamResult::Completed))
    }
}
