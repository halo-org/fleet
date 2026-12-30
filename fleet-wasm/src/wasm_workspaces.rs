use crate::{
    WasmEnvironment, WasmError, WasmState, WasmWorkers,
    bindings::{types, workspaces::WorkspaceProviderPre},
};
use fleet_kit::{
    ProcessEvent, Workspace, WorkspaceCommand, WorkspaceContext, WorkspaceProcess, WorkspaceWrite,
};
use futures_util::future::{self, BoxFuture};
use std::sync::{Arc, RwLock};
use tokio::{
    sync::{Mutex, mpsc, oneshot},
    task::JoinHandle,
};
use wasmtime::{Store, component::InstancePre};

/// A WebAssembly workspace provider.
#[derive(Clone)]
pub struct WasmWorkspaces {
    instance: WorkspaceProviderPre<WasmState>,
    environment: WasmEnvironment,
    spawn_config: Arc<RwLock<Arc<str>>>,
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
            spawn_config: Arc::new(RwLock::new(environment.config.clone())),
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

    pub(crate) fn prepare_spawn_config(&self, config: Arc<str>) -> impl FnOnce() + use<> {
        let target = self.spawn_config.clone();
        move || *target.write().expect("spawn config lock is not poisoned") = config
    }

    pub(crate) async fn spawn(
        &self,
        name: &str,
        context: &WorkspaceContext,
        is_retry: bool,
        command: &WorkspaceCommand,
    ) -> Result<Box<dyn WorkspaceProcess>, WasmError> {
        let runtime = tokio::runtime::Handle::try_current().map_err(|error| {
            WasmError::provider(format!("process runtime is unavailable: {error}"))
        })?;
        let mut environment = self.environment.clone();
        environment.config = self
            .spawn_config
            .read()
            .expect("spawn config lock is not poisoned")
            .clone();
        let mut store =
            WasmState::new(environment, self.workers.clone()).into_store(self.instance.engine());
        let instance = self
            .instance
            .instantiate_async(&mut store)
            .await
            .map_err(WasmError::runtime)?;
        let child = store
            .run_concurrent(async |accessor| {
                instance
                    .fleet_providers_workspaces()
                    .call_spawn(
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

        let (send, mut writes) = mpsc::channel::<Write>(1);
        let (next, mut reads) = mpsc::channel::<Reply<ProcessEvent>>(1);
        let task = runtime.spawn(async move {
            store
                .run_concurrent(async |accessor| {
                    let process = instance.fleet_providers_children().child();
                    let write = async {
                        while let Some((data, reply)) = writes.recv().await {
                            let result = process.call_send(accessor, child, data).await;
                            if !respond(reply, result) {
                                break;
                            }
                        }
                    };
                    let read = async {
                        while let Some(reply) = reads.recv().await {
                            let result = process
                                .call_next(accessor, child)
                                .await
                                .map(|r| r.map(Into::into));
                            let terminal =
                                matches!(result, Err(_) | Ok(Err(_) | Ok(ProcessEvent::Exit(_))));
                            if !respond(reply, result) || terminal {
                                break;
                            }
                        }
                    };
                    drop(future::select(Box::pin(write), Box::pin(read)).await);
                })
                .await
        });
        Ok(Box::new(Child {
            task,
            send: Mutex::new(send),
            next: Mutex::new(next),
        }))
    }
}

type Reply<T> = oneshot::Sender<Result<T, String>>;
type Write = (Option<Vec<u8>>, Reply<()>);

struct Child {
    task: JoinHandle<wasmtime::Result<()>>,
    send: Mutex<mpsc::Sender<Write>>,
    next: Mutex<mpsc::Sender<Reply<ProcessEvent>>>,
}

impl Drop for Child {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl WorkspaceProcess for Child {
    fn send(&self, data: Option<Vec<u8>>) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            let (reply, result) = oneshot::channel();
            let send = self.send.try_lock().map_err(|_| "concurrent send")?;
            send.try_send((data, reply)).map_err(|e| e.to_string())?;
            result.await.map_err(|_| "lost process during send")?
        })
    }

    fn next(&self) -> BoxFuture<'_, Result<ProcessEvent, String>> {
        Box::pin(async move {
            let (reply, result) = oneshot::channel();
            let next = self.next.try_lock().map_err(|_| "concurrent read")?;
            next.try_send(reply).map_err(|e| e.to_string())?;
            result.await.map_err(|_| "lost process during read")?
        })
    }
}

fn respond<T>(reply: Reply<T>, result: wasmtime::Result<Result<T, String>>) -> bool {
    match result {
        Ok(result) => reply.send(result).is_ok(),
        Err(error) => {
            drop(reply.send(Err(format!("child trapped: {error:#}"))));
            false
        }
    }
}
