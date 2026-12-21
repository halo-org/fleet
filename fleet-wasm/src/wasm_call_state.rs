use crate::{
    WasmState,
    bindings::{
        call_state,
        types::{Recovery, ToolAccessError, ToolAccessErrorKind},
    },
};
use core::fmt;
use fleet_core::{AgentId, ToolCallId};
use fleet_kit::CallState;
use futures_util::future::BoxFuture;
use std::sync::Arc;
use wasmtime::component::{Accessor, HasSelf};

/// Supplies a tool invocation's own checkpoint without granting access to other tools.
#[derive(Clone)]
pub struct WasmCallState {
    factory: Arc<dyn Fn(AgentId, ToolCallId) -> Arc<dyn State> + Send + Sync>,
}

pub struct Checkpoint {
    state: Arc<dyn State>,
    writable: bool,
}

impl Checkpoint {
    pub(crate) fn new(state: Arc<impl CallState + Send + Sync + 'static>, writable: bool) -> Self {
        Self { state, writable }
    }
}

trait State: Send + Sync {
    fn get(&self) -> BoxFuture<'_, Result<Option<Vec<u8>>, ToolAccessError>>;
    fn checkpoint(&self, bytes: Vec<u8>) -> BoxFuture<'_, Result<(), ToolAccessError>>;
}

impl WasmCallState {
    /// Supplies state for each tool invocation.
    pub fn new<S: CallState + Send + Sync + 'static>(
        factory: impl Fn(AgentId, ToolCallId) -> S + Send + Sync + 'static,
    ) -> Self {
        Self {
            factory: Arc::new(move |agent, call| Arc::new(factory(agent, call))),
        }
    }

    pub(crate) fn for_call(&self, agent: AgentId, call: ToolCallId, writable: bool) -> Checkpoint {
        Checkpoint {
            state: (self.factory)(agent, call),
            writable,
        }
    }
}

impl fmt::Debug for WasmCallState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WasmCallState").finish_non_exhaustive()
    }
}

impl<T: CallState + Send + Sync> State for T {
    fn get(&self) -> BoxFuture<'_, Result<Option<Vec<u8>>, ToolAccessError>> {
        Box::pin(async move {
            CallState::get(self)
                .await
                .map_err(|error| crate::wasm_tool_access::error(&error))
        })
    }

    fn checkpoint(&self, bytes: Vec<u8>) -> BoxFuture<'_, Result<(), ToolAccessError>> {
        Box::pin(async move {
            CallState::checkpoint(self, &bytes)
                .await
                .map_err(|error| crate::wasm_tool_access::error(&error))
        })
    }
}

impl call_state::Host for WasmState {}

impl call_state::HostWithStore<WasmState> for HasSelf<WasmState> {
    async fn get(store: &Accessor<WasmState, Self>) -> Result<Option<Vec<u8>>, ToolAccessError> {
        host(store, false)?.get().await
    }

    async fn checkpoint(
        store: &Accessor<WasmState, Self>,
        bytes: Vec<u8>,
    ) -> Result<(), ToolAccessError> {
        host(store, true)?.checkpoint(bytes).await
    }
}

fn host(
    store: &Accessor<WasmState, HasSelf<WasmState>>,
    write: bool,
) -> Result<Arc<dyn State>, ToolAccessError> {
    store.with(|mut access| {
        access
            .get()
            .checkpoint()
            .filter(|checkpoint| !write || checkpoint.writable)
            .map(|checkpoint| checkpoint.state.clone())
            .ok_or_else(|| ToolAccessError {
                kind: ToolAccessErrorKind::ScopeClosed,
                recovery: Recovery::Never,
                message: "call state is not accessible in this operation".into(),
            })
    })
}
