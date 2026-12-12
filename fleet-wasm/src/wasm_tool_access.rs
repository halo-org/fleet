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
    fn list(&self) -> BoxFuture<'_, Result<Vec<tool_access::AgentTool>, types::ToolAccessError>>;
    fn call(
        &self,
        key: String,
        tool: ToolKey,
        input: JsonObject,
    ) -> BoxFuture<'_, Result<types::ToolOutput, types::ToolAccessError>>;
    fn interrupt(&self) -> BoxFuture<'_, Result<(), types::ToolAccessError>>;
    fn checkpoint(
        &self,
        state: Vec<u8>,
        forget: Vec<String>,
    ) -> BoxFuture<'_, Result<(), types::ToolAccessError>>;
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

    pub(crate) async fn interrupt(
        &self,
        agent: AgentId,
        call: ToolCallId,
    ) -> Result<(), crate::WasmError> {
        (self.factory)(agent, call)
            .interrupt()
            .await
            .map_err(|error| {
                use crate::bindings::tools::exports::fleet::providers::tools;
                crate::WasmError::from_tool(tools::ToolsError {
                    recovery: error.recovery,
                    message: error.message,
                })
            })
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
    fn list(&self) -> BoxFuture<'_, Result<Vec<tool_access::AgentTool>, types::ToolAccessError>> {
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
    ) -> BoxFuture<'_, Result<types::ToolOutput, types::ToolAccessError>> {
        Box::pin(async move {
            ToolAccess::call(self, &key, &tool, &input)
                .await
                .map(|output| (&output).into())
                .map_err(|source| error(&source))
        })
    }

    fn interrupt(&self) -> BoxFuture<'_, Result<(), types::ToolAccessError>> {
        Box::pin(async move {
            ToolAccess::interrupt(self)
                .await
                .map_err(|source| error(&source))
        })
    }

    fn checkpoint(
        &self,
        state: Vec<u8>,
        forget: Vec<String>,
    ) -> BoxFuture<'_, Result<(), types::ToolAccessError>> {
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
    ) -> Result<Vec<tool_access::AgentTool>, types::ToolAccessError> {
        host(store)?.list().await
    }

    async fn call(
        store: &Accessor<WasmState, Self>,
        key: String,
        tool: types::ToolKey,
        input: String,
    ) -> Result<types::ToolOutput, types::ToolAccessError> {
        let host = host(store)?;
        let input = serde_json::from_str(&input).map_err(|source| types::ToolAccessError {
            kind: types::ToolAccessErrorKind::Other,
            recovery: types::Recovery::Never,
            message: source.to_string(),
        })?;
        host.call(key, tool.into(), input).await
    }

    async fn checkpoint(
        store: &Accessor<WasmState, Self>,
        state: Vec<u8>,
        forget: Vec<String>,
    ) -> Result<(), types::ToolAccessError> {
        host(store)?.checkpoint(state, forget).await
    }
}

fn host(
    store: &Accessor<WasmState, HasSelf<WasmState>>,
) -> Result<Arc<dyn ToolAccessObject>, types::ToolAccessError> {
    store.with(|mut access| {
        let state = access.get();
        state
            .tool_access()
            .and_then(|host| host.access)
            .ok_or_else(|| types::ToolAccessError {
                kind: types::ToolAccessErrorKind::Other,
                recovery: types::Recovery::Never,
                message: state.unavailable(
                    WasmCapability::ToolAccess,
                    "tool access is not available in this operation",
                ),
            })
    })
}

pub fn error(error: &impl fleet_core::Error<ToolAccessErrorKind>) -> types::ToolAccessError {
    let mut message = error.to_string();
    let mut source = error.source();
    while let Some(error) = source {
        message.push_str(": ");
        message.push_str(&error.to_string());
        source = error.source();
    }
    types::ToolAccessError {
        kind: match error.kind() {
            ToolAccessErrorKind::ToolNotFound => types::ToolAccessErrorKind::ToolNotFound,
            ToolAccessErrorKind::ScopeClosed => types::ToolAccessErrorKind::ScopeClosed,
            ToolAccessErrorKind::BudgetExceeded => types::ToolAccessErrorKind::BudgetExceeded,
            ToolAccessErrorKind::Conflict => types::ToolAccessErrorKind::Conflict,
            ToolAccessErrorKind::Other => types::ToolAccessErrorKind::Other,
        },
        recovery: match error.recovery() {
            Recovery::Never => types::Recovery::Never,
            Recovery::Unknown => types::Recovery::Unknown,
            Recovery::At(until) => types::Recovery::At(until.into()),
        },
        message,
    }
}
