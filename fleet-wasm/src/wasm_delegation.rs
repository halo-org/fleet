use crate::{
    WasmCapability, WasmError, WasmState,
    bindings::{databases, discovery},
};
use core::fmt;
use fleet_core::{AgentId, ContentBlock, ToolCallId, ToolOutput};
use futures_util::future::BoxFuture;
use std::sync::Arc;

/// An operation delegated by a tool to the database host.
pub use databases::Operation as DatabaseOperation;

/// Database access available only during tool execution.
#[derive(Clone)]
pub struct WasmDatabases(Arc<Execute>);

/// A list supplied directly to the caller, not the WebAssembly tool.
#[derive(Clone)]
pub struct WasmDiscovery(Arc<dyn Fn(AgentId, ToolCallId) -> Output + Send + Sync>);

type Output = BoxFuture<'static, Result<ToolOutput, WasmError>>;
type Execute = dyn Fn(AgentId, ToolCallId, DatabaseOperation) -> Output + Send + Sync;

#[derive(Default)]
pub struct Delegation {
    pub discovery: Option<WasmDiscovery>,
    pub request: Option<Request>,
}

pub enum Request {
    Database(DatabaseOperation),
    Discovery(WasmDiscovery),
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

    pub(crate) fn execute(
        &self,
        agent: AgentId,
        call: ToolCallId,
        request: DatabaseOperation,
    ) -> Output {
        (self.0)(agent, call, request)
    }
}

impl fmt::Debug for WasmDatabases {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WasmDatabases").finish_non_exhaustive()
    }
}

impl WasmDiscovery {
    /// Lists strings in the driving agent's scope after releasing the instance.
    pub fn new<F, E>(list: impl Fn(AgentId, ToolCallId) -> F + Send + Sync + 'static) -> Self
    where
        F: Future<Output = Result<Vec<String>, E>> + Send + 'static,
        E: core::error::Error + Send + Sync + 'static,
    {
        Self(Arc::new(move |agent, call| {
            let result = list(agent, call);
            Box::pin(async move {
                let values = result.await.map_err(|error| {
                    WasmError::runtime(wasmtime::Error::new(error).context("tool discovery failed"))
                })?;
                let text = serde_json::to_string(&values)?;
                if text.len() > crate::wasm_tools::OUTPUT_LIMIT {
                    return Ok(ToolOutput {
                        content: vec![ContentBlock::Text(
                            "The list exceeds the tool output limit.".into(),
                        )],
                        structured_content: None,
                        is_error: true,
                    });
                }
                Ok(ToolOutput {
                    content: vec![ContentBlock::Text(text)],
                    structured_content: Some(values.into()),
                    is_error: false,
                })
            })
        }))
    }

    pub(crate) fn execute(&self, agent: AgentId, call: ToolCallId) -> Output {
        (self.0)(agent, call)
    }
}

impl fmt::Debug for WasmDiscovery {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WasmDiscovery").finish_non_exhaustive()
    }
}

impl WasmState {
    fn delegate(&mut self, request: Request) -> Result<(), String> {
        let call = self
            .delegation()
            .as_mut()
            .ok_or("only an executing tool can delegate its result")?;
        if call.request.is_some() {
            return Err("the tool already delegated its result".into());
        }
        call.request = Some(request);
        Ok(())
    }
}

impl databases::Host for WasmState {
    fn delegate(&mut self, request: DatabaseOperation) -> Result<(), String> {
        self.require(WasmCapability::Databases)?;
        self.delegate(Request::Database(request))
    }
}

impl discovery::Host for WasmState {
    fn delegate(&mut self) -> Result<(), String> {
        let host = self
            .delegation()
            .as_ref()
            .and_then(|call| call.discovery.clone())
            .ok_or("discovery was not granted to this tool")?;
        self.delegate(Request::Discovery(host))
    }
}
