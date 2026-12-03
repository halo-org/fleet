use crate::{
    WasmCapability, WasmState,
    bindings::{tool_access, types},
};
use core::fmt;
use fleet_core::{AgentId, JsonObject, Recovery, ToolCallId, ToolKey};
use fleet_kit::{ToolAccess, ToolAccessErrorKind};
use futures_util::future::BoxFuture;
use std::sync::Arc;
use wasmtime::component::{Accessor, HasSelf};

/// Tools of an agent's role, available to tool calls of WebAssembly providers.
#[derive(Clone)]
pub struct WasmToolAccess {
    factory: Arc<ToolAccessFactory>,
    access: Option<Arc<dyn ToolAccessObject>>,
}

type ToolAccessFactory = dyn Fn(AgentId, ToolCallId) -> Arc<dyn ToolAccessObject> + Send + Sync;

trait ToolAccessObject: Send + Sync {
    fn list(
        &self,
    ) -> BoxFuture<'_, Result<Vec<tool_access::AgentTool>, tool_access::ToolAccessError>>;
    fn call(
        &self,
        key: String,
        tool: ToolKey,
        input: JsonObject,
    ) -> BoxFuture<'_, Result<types::ToolOutput, tool_access::ToolAccessError>>;
    fn state(&self) -> BoxFuture<'_, Result<Option<Vec<u8>>, tool_access::ToolAccessError>>;
    fn checkpoint(
        &self,
        state: Vec<u8>,
        forget: Vec<String>,
    ) -> BoxFuture<'_, Result<(), tool_access::ToolAccessError>>;
}

impl WasmToolAccess {
    /// Supplies access to the tools of an agent's role within a driving call.
    pub fn new<T: ToolAccess + Send + Sync + 'static>(
        factory: impl Fn(AgentId, ToolCallId) -> T + Send + Sync + 'static,
    ) -> Self {
        Self {
            factory: Arc::new(move |agent, call| Arc::new(factory(agent, call))),
            access: None,
        }
    }

    pub(crate) fn for_call(&self, agent: AgentId, call: ToolCallId) -> Self {
        Self {
            factory: self.factory.clone(),
            access: Some((self.factory)(agent, call)),
        }
    }
}

impl fmt::Debug for WasmToolAccess {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WasmToolAccess").finish_non_exhaustive()
    }
}

impl<T: ToolAccess + Send + Sync> ToolAccessObject for T {
    fn list(
        &self,
    ) -> BoxFuture<'_, Result<Vec<tool_access::AgentTool>, tool_access::ToolAccessError>> {
        Box::pin(async move {
            Ok(ToolAccess::list(self)
                .await
                .map_err(|source| error(&source))?
                .iter()
                .map(|tool| tool_access::AgentTool {
                    key: (&tool.key).into(),
                    definition: (&tool.definition).into(),
                    is_hidden: tool.is_hidden,
                })
                .collect())
        })
    }

    fn call(
        &self,
        key: String,
        tool: ToolKey,
        input: JsonObject,
    ) -> BoxFuture<'_, Result<types::ToolOutput, tool_access::ToolAccessError>> {
        Box::pin(async move {
            ToolAccess::call(self, &key, &tool, &input)
                .await
                .map(|output| (&output).into())
                .map_err(|source| error(&source))
        })
    }

    fn state(&self) -> BoxFuture<'_, Result<Option<Vec<u8>>, tool_access::ToolAccessError>> {
        Box::pin(async move {
            ToolAccess::state(self)
                .await
                .map_err(|source| error(&source))
        })
    }

    fn checkpoint(
        &self,
        state: Vec<u8>,
        forget: Vec<String>,
    ) -> BoxFuture<'_, Result<(), tool_access::ToolAccessError>> {
        Box::pin(async move {
            ToolAccess::checkpoint(self, &state, &forget)
                .await
                .map_err(|source| error(&source))
        })
    }
}

impl tool_access::Host for WasmState {}

impl tool_access::HostWithStore<WasmState> for HasSelf<WasmState> {
    async fn list(
        store: &Accessor<WasmState, Self>,
    ) -> Result<Vec<tool_access::AgentTool>, tool_access::ToolAccessError> {
        host(store)?.list().await
    }

    async fn call(
        store: &Accessor<WasmState, Self>,
        key: String,
        tool: types::ToolKey,
        input: String,
    ) -> Result<types::ToolOutput, tool_access::ToolAccessError> {
        let host = host(store)?;
        let input =
            serde_json::from_str(&input).map_err(|source| tool_access::ToolAccessError {
                kind: tool_access::ToolAccessErrorKind::Other,
                recovery: types::Recovery::Never,
                message: source.to_string(),
            })?;
        host.call(key, tool.into(), input).await
    }

    async fn state(
        store: &Accessor<WasmState, Self>,
    ) -> Result<Option<Vec<u8>>, tool_access::ToolAccessError> {
        host(store)?.state().await
    }

    async fn checkpoint(
        store: &Accessor<WasmState, Self>,
        state: Vec<u8>,
        forget: Vec<String>,
    ) -> Result<(), tool_access::ToolAccessError> {
        host(store)?.checkpoint(state, forget).await
    }
}

fn host(
    store: &Accessor<WasmState, HasSelf<WasmState>>,
) -> Result<Arc<dyn ToolAccessObject>, tool_access::ToolAccessError> {
    store.with(|mut access| {
        let state = access.get();
        state
            .tool_access()
            .and_then(|host| host.access)
            .ok_or_else(|| tool_access::ToolAccessError {
                kind: tool_access::ToolAccessErrorKind::Other,
                recovery: types::Recovery::Never,
                message: state.unavailable(
                    WasmCapability::ToolAccess,
                    "tool access is not available in this operation",
                ),
            })
    })
}

fn error(error: &impl fleet_core::Error<ToolAccessErrorKind>) -> tool_access::ToolAccessError {
    let mut message = error.to_string();
    let mut source = error.source();
    while let Some(error) = source {
        message.push_str(": ");
        message.push_str(&error.to_string());
        source = error.source();
    }
    tool_access::ToolAccessError {
        kind: match error.kind() {
            ToolAccessErrorKind::ToolNotFound => tool_access::ToolAccessErrorKind::ToolNotFound,
            ToolAccessErrorKind::ScopeClosed => tool_access::ToolAccessErrorKind::ScopeClosed,
            ToolAccessErrorKind::BudgetExceeded => tool_access::ToolAccessErrorKind::BudgetExceeded,
            ToolAccessErrorKind::Conflict => tool_access::ToolAccessErrorKind::Conflict,
            ToolAccessErrorKind::Other => tool_access::ToolAccessErrorKind::Other,
        },
        recovery: match error.recovery() {
            Recovery::Never => types::Recovery::Never,
            Recovery::Unknown => types::Recovery::Unknown,
            Recovery::At(until) => types::Recovery::At(until.into()),
        },
        message,
    }
}
