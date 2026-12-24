use crate::{WasmCapability, WasmError, WasmState, bindings::databases};
use core::fmt;
use fleet_core::{AgentId, ToolCallId, ToolOutput};
use futures_util::future::BoxFuture;
use std::sync::Arc;

/// An operation delegated by a tool to the database host.
pub use databases::Operation as DatabaseOperation;

/// Database access available only during tool execution.
#[derive(Clone)]
pub struct WasmDatabases(Arc<Execute>);

type Execute = dyn Fn(AgentId, ToolCallId, DatabaseOperation) -> BoxFuture<'static, Result<ToolOutput, WasmError>>
    + Send
    + Sync;

pub struct DatabaseCall {
    host: WasmDatabases,
    agent: AgentId,
    call: ToolCallId,
    request: Option<DatabaseOperation>,
}

impl WasmDatabases {
    /// Supplies the result of a delegated tool call after releasing the instance.
    pub fn new<F, E>(
        execute: impl Fn(AgentId, ToolCallId, DatabaseOperation) -> F + Send + Sync + 'static,
    ) -> Self
    where
        F: Future<Output = Result<ToolOutput, E>> + Send + 'static,
        E: core::error::Error + Send + Sync + 'static,
    {
        Self(Arc::new(move |agent, call, request| {
            let result = execute(agent, call, request);
            Box::pin(async move {
                result.await.map_err(|error| {
                    WasmError::runtime(
                        wasmtime::Error::new(error).context("database operation failed"),
                    )
                })
            })
        }))
    }

    pub(crate) fn for_call(&self, agent: AgentId, call: ToolCallId) -> DatabaseCall {
        DatabaseCall {
            host: self.clone(),
            agent,
            call,
            request: None,
        }
    }
}

impl fmt::Debug for WasmDatabases {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WasmDatabases").finish_non_exhaustive()
    }
}

impl DatabaseCall {
    pub async fn execute(self) -> Option<Result<ToolOutput, WasmError>> {
        Some((self.host.0)(self.agent, self.call, self.request?).await)
    }
}

impl databases::Host for WasmState {
    fn delegate(&mut self, request: DatabaseOperation) -> Result<(), String> {
        self.require(WasmCapability::Databases)?;
        let call = self
            .database()
            .as_mut()
            .ok_or("only an executing tool can delegate its result")?;
        if call.request.is_some() {
            return Err("the tool already delegated its result".into());
        }
        call.request = Some(request);
        Ok(())
    }
}
