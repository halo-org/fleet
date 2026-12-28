use crate::{WasmCapability, WasmState, bindings::tool_calls};
use core::fmt;
use fleet_core::{AgentId, ToolCallId};
use fleet_kit::{Revision, TaskStatus, TaskWait, ToolCalls, ToolCallsErrorKind, ToolCallsState};
use futures_util::future::BoxFuture;
use std::sync::Arc;
use wasmtime::component::{Accessor, HasSelf};

/// Access to an agent's own tool calls, available to tool calls of WebAssembly providers.
#[derive(Clone)]
pub struct WasmToolCalls {
    factory: Arc<ToolCallsFactory>,
    access: Option<Arc<dyn ToolCallsObject>>,
    bind_only: bool,
}

type ToolCallsFactory = dyn Fn(AgentId, ToolCallId) -> Arc<dyn ToolCallsObject> + Send + Sync;

trait ToolCallsObject: Send + Sync {
    fn bind(&self, task_handle: String) -> BoxFuture<'_, Result<(), tool_calls::ToolCallsError>>;
    fn detaching(&self);
    fn finish_turn(&self) -> BoxFuture<'_, Result<(), tool_calls::ToolCallsError>>;
    fn set_turn_end(
        &self,
        key: String,
        name: String,
        active: bool,
    ) -> BoxFuture<'_, Result<(), tool_calls::ToolCallsError>>;
    fn request_turn_end(
        &self,
        key: String,
    ) -> BoxFuture<'_, Result<String, tool_calls::ToolCallsError>>;
    fn withdraw_turn_end(
        &self,
        token: String,
    ) -> BoxFuture<'_, Result<(), tool_calls::ToolCallsError>>;
    fn state(
        &self,
        after: Option<Revision>,
        task_handles: Vec<String>,
    ) -> BoxFuture<'_, Result<tool_calls::ToolCallsState, tool_calls::ToolCallsError>>;
    fn wait(
        &self,
        after: Revision,
        tasks: TaskWait,
    ) -> BoxFuture<'_, Result<(), tool_calls::ToolCallsError>>;
    fn interrupt(
        &self,
        key: String,
        calls: Vec<ToolCallId>,
    ) -> BoxFuture<'_, Result<(), tool_calls::ToolCallsError>>;
}

impl WasmToolCalls {
    /// Supplies access to an agent's own tool calls within a driving call.
    pub fn new<T: ToolCalls + Send + Sync + 'static>(
        factory: impl Fn(AgentId, ToolCallId) -> T + Send + Sync + 'static,
    ) -> Self {
        Self {
            factory: Arc::new(move |agent, call| Arc::new(factory(agent, call))),
            access: None,
            bind_only: false,
        }
    }

    /// Signaling a timer and binding task handles do not require a grant.
    #[must_use]
    pub const fn bind_only(mut self) -> Self {
        self.bind_only = true;
        self
    }

    pub(crate) const fn grants(&self) -> bool {
        !self.bind_only
    }

    pub(crate) async fn finish_turn(&self) -> Result<(), crate::WasmError> {
        let access = self
            .access
            .as_ref()
            .filter(|_| self.grants())
            .ok_or_else(|| {
                crate::WasmError::provider("finish requires tool calls access".into())
            })?;
        access
            .finish_turn()
            .await
            .map_err(|error| crate::WasmError::provider(error.message))
    }

    pub(crate) fn for_call(&self, agent: AgentId, call: ToolCallId) -> Self {
        Self {
            factory: self.factory.clone(),
            access: Some((self.factory)(agent, call)),
            bind_only: self.bind_only,
        }
    }
}

impl fmt::Debug for WasmToolCalls {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WasmToolCalls").finish_non_exhaustive()
    }
}

impl<T: ToolCalls + Send + Sync> ToolCallsObject for T {
    fn bind(&self, task_handle: String) -> BoxFuture<'_, Result<(), tool_calls::ToolCallsError>> {
        Box::pin(async move {
            ToolCalls::bind(self, &task_handle)
                .await
                .map_err(|source| error(&source))
        })
    }

    fn detaching(&self) {
        ToolCalls::detaching(self);
    }

    fn finish_turn(&self) -> BoxFuture<'_, Result<(), tool_calls::ToolCallsError>> {
        Box::pin(async move {
            ToolCalls::finish_turn(self)
                .await
                .map_err(|source| error(&source))
        })
    }

    fn set_turn_end(
        &self,
        key: String,
        name: String,
        active: bool,
    ) -> BoxFuture<'_, Result<(), tool_calls::ToolCallsError>> {
        Box::pin(async move {
            ToolCalls::set_turn_end(self, &key, &name, active)
                .await
                .map_err(|source| error(&source))
        })
    }

    fn request_turn_end(
        &self,
        key: String,
    ) -> BoxFuture<'_, Result<String, tool_calls::ToolCallsError>> {
        Box::pin(async move {
            ToolCalls::request_turn_end(self, &key)
                .await
                .map_err(|source| error(&source))
        })
    }

    fn withdraw_turn_end(
        &self,
        token: String,
    ) -> BoxFuture<'_, Result<(), tool_calls::ToolCallsError>> {
        Box::pin(async move {
            ToolCalls::withdraw_turn_end(self, &token)
                .await
                .map_err(|source| error(&source))
        })
    }

    fn state(
        &self,
        after: Option<Revision>,
        task_handles: Vec<String>,
    ) -> BoxFuture<'_, Result<tool_calls::ToolCallsState, tool_calls::ToolCallsError>> {
        Box::pin(async move {
            ToolCalls::state(self, after, &task_handles)
                .await
                .map(Into::into)
                .map_err(|source| error(&source))
        })
    }

    fn wait(
        &self,
        after: Revision,
        tasks: TaskWait,
    ) -> BoxFuture<'_, Result<(), tool_calls::ToolCallsError>> {
        Box::pin(async move {
            ToolCalls::wait(self, after, tasks)
                .await
                .map_err(|source| error(&source))
        })
    }

    fn interrupt(
        &self,
        key: String,
        calls: Vec<ToolCallId>,
    ) -> BoxFuture<'_, Result<(), tool_calls::ToolCallsError>> {
        Box::pin(async move {
            ToolCalls::interrupt(self, &key, &calls)
                .await
                .map_err(|source| error(&source))
        })
    }
}

impl tool_calls::Host for WasmState {}

impl tool_calls::HostWithStore<WasmState> for HasSelf<WasmState> {
    async fn bind(
        store: &Accessor<WasmState, Self>,
        task_handle: String,
    ) -> Result<(), tool_calls::ToolCallsError> {
        host(store)?.bind(task_handle).await
    }

    fn detaching(
        store: &Accessor<WasmState, Self>,
    ) -> impl Future<Output = Result<(), tool_calls::ToolCallsError>> + Send {
        core::future::ready(host(store).map(|access| access.detaching()))
    }

    async fn finish_turn(
        store: &Accessor<WasmState, Self>,
    ) -> Result<(), tool_calls::ToolCallsError> {
        granted(store)?.finish_turn().await
    }

    async fn set_turn_end(
        store: &Accessor<WasmState, Self>,
        key: String,
        name: String,
        active: bool,
    ) -> Result<(), tool_calls::ToolCallsError> {
        granted(store)?.set_turn_end(key, name, active).await
    }

    async fn request_turn_end(
        store: &Accessor<WasmState, Self>,
        key: String,
    ) -> Result<String, tool_calls::ToolCallsError> {
        granted(store)?.request_turn_end(key).await
    }

    async fn withdraw_turn_end(
        store: &Accessor<WasmState, Self>,
        token: String,
    ) -> Result<(), tool_calls::ToolCallsError> {
        granted(store)?.withdraw_turn_end(token).await
    }

    async fn state(
        store: &Accessor<WasmState, Self>,
        after: Option<tool_calls::Revision>,
        task_handles: Vec<String>,
    ) -> Result<tool_calls::ToolCallsState, tool_calls::ToolCallsError> {
        granted(store)?
            .state(after.map(Into::into), task_handles)
            .await
    }

    async fn wait(
        store: &Accessor<WasmState, Self>,
        after: tool_calls::Revision,
        tasks: tool_calls::TaskWait,
    ) -> Result<(), tool_calls::ToolCallsError> {
        let calls = |ids: Vec<String>| ids.into_iter().map(Into::into).collect();
        let tasks = match tasks {
            tool_calls::TaskWait::All(ids) => TaskWait::All(calls(ids)),
            tool_calls::TaskWait::Any(ids) => TaskWait::Any(calls(ids)),
        };
        granted(store)?.wait(after.into(), tasks).await
    }

    async fn interrupt(
        store: &Accessor<WasmState, Self>,
        key: String,
        calls: Vec<String>,
    ) -> Result<(), tool_calls::ToolCallsError> {
        granted(store)?
            .interrupt(key, calls.into_iter().map(Into::into).collect())
            .await
    }
}

fn granted(
    store: &Accessor<WasmState, HasSelf<WasmState>>,
) -> Result<Arc<dyn ToolCallsObject>, tool_calls::ToolCallsError> {
    store
        .with(|mut access| access.get().require(WasmCapability::ToolCalls))
        .map_err(other)?;
    host(store)
}

fn host(
    store: &Accessor<WasmState, HasSelf<WasmState>>,
) -> Result<Arc<dyn ToolCallsObject>, tool_calls::ToolCallsError> {
    store
        .with(|mut access| access.get().tool_calls().and_then(|host| host.access))
        .ok_or_else(|| other("tool calls are not available in this operation".into()))
}

const fn other(message: String) -> tool_calls::ToolCallsError {
    tool_calls::ToolCallsError {
        kind: tool_calls::ToolCallsErrorKind::Other,
        message,
    }
}

fn error(error: &impl fleet_core::Error<ToolCallsErrorKind>) -> tool_calls::ToolCallsError {
    let mut message = error.to_string();
    let mut source = error.source();
    while let Some(error) = source {
        message.push_str(": ");
        message.push_str(&error.to_string());
        source = error.source();
    }
    tool_calls::ToolCallsError {
        kind: match error.kind() {
            ToolCallsErrorKind::ScopeClosed => tool_calls::ToolCallsErrorKind::ScopeClosed,
            ToolCallsErrorKind::Conflict => tool_calls::ToolCallsErrorKind::Conflict,
            ToolCallsErrorKind::HandleInUse => tool_calls::ToolCallsErrorKind::HandleInUse,
            ToolCallsErrorKind::Other => tool_calls::ToolCallsErrorKind::Other,
        },
        message,
    }
}

impl From<ToolCallsState> for tool_calls::ToolCallsState {
    fn from(value: ToolCallsState) -> Self {
        Self {
            revision: value.revision.into(),
            pending_tool_calls: value
                .pending_tool_calls
                .into_iter()
                .map(|call| tool_calls::PendingToolCall {
                    id: call.id.into(),
                    tool: (&call.tool).into(),
                    is_async: call.is_async,
                })
                .collect(),
            task_handles: value
                .task_handles
                .into_iter()
                .map(|(handle, status)| {
                    let status = match status {
                        TaskStatus::Unknown => tool_calls::TaskStatus::Unknown,
                        TaskStatus::Pending(id) => tool_calls::TaskStatus::Pending(id.into()),
                        TaskStatus::Completed(id) => tool_calls::TaskStatus::Completed(id.into()),
                    };
                    (handle, status)
                })
                .collect(),
            messages: tool_calls::MessageCounts {
                steering: value.messages.steering,
                queued: value.messages.queued,
            },
        }
    }
}

impl From<Revision> for tool_calls::Revision {
    fn from(revision: Revision) -> Self {
        let revision = u128::from(revision);
        Self {
            high: u64::try_from(revision >> 64).expect("high bits fit in u64"),
            low: u64::try_from(revision & u128::from(u64::MAX)).expect("low bits fit in u64"),
        }
    }
}

impl From<tool_calls::Revision> for Revision {
    fn from(revision: tool_calls::Revision) -> Self {
        ((u128::from(revision.high) << 64) | u128::from(revision.low)).into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{WasmCapabilities, WasmEnvironment};
    use core::assert_matches;
    use fleet_core::{
        Agent, ClientStore as _, Configured, JsonObject, Message, MessageMode, MessageOrigin,
        ModelOutput, ModelProvenance, ModelResponse, ModelUsage, RuntimeStore as _, ToolCall,
        ToolKey,
    };
    use fleet_kit::{MessageCounts, PendingToolCall};
    use std::collections::BTreeMap;
    use wasmtime::{Config, Engine, Store};

    type Host = HasSelf<WasmState>;

    /// Access to an agent's own tool calls in which no call declares a task handle.
    struct Access(fleet_store::ToolCallAccess);

    impl ToolCalls for Access {
        type Error = fleet_store::StoreError;

        async fn bind(&self, task_handle: &str) -> Result<(), Self::Error> {
            self.0.bind(task_handle).await
        }

        fn detaching(&self) {
            self.0.detaching();
        }

        async fn finish_turn(&self) -> Result<(), Self::Error> {
            self.0.finish_turn().await
        }

        async fn set_turn_end(
            &self,
            key: &str,
            name: &str,
            active: bool,
        ) -> Result<(), Self::Error> {
            self.0.set_turn_end(key, name, active).await
        }

        async fn request_turn_end(&self, key: &str) -> Result<String, Self::Error> {
            self.0.request_turn_end(key).await
        }

        async fn withdraw_turn_end(&self, token: &str) -> Result<(), Self::Error> {
            self.0.withdraw_turn_end(token).await
        }

        async fn state(
            &self,
            after: Option<Revision>,
            task_handles: &[String],
        ) -> Result<ToolCallsState, Self::Error> {
            self.0.state(after, task_handles, &BTreeMap::new()).await
        }

        async fn wait(&self, after: Revision, tasks: TaskWait) -> Result<(), Self::Error> {
            self.0.wait(after, tasks).await
        }

        async fn interrupt(&self, key: &str, calls: &[ToolCallId]) -> Result<(), Self::Error> {
            self.0.interrupt(key, calls).await
        }
    }

    /// Creates a store whose agent made calls `a` and `b`.
    async fn store() -> fleet_store::Store {
        let store = fleet_store::Store::memory().unwrap();
        let agent = Agent {
            id: 1.into(),
            role: Configured {
                name: "assistant".into(),
                config: JsonObject::new(),
            },
            extensions: JsonObject::new(),
        };
        let message = Message {
            id: 1.into(),
            origin: MessageOrigin::Client,
            mode: MessageMode::Queue,
            content: Vec::new(),
        };
        store
            .create_agent("create", &agent, Some(&message))
            .await
            .unwrap();
        store.consume_messages(agent.id, None, true).await.unwrap();
        let call = |id: &str| {
            ModelOutput::ToolCall(ToolCall {
                id: id.into(),
                tool: ToolKey::Tool("task".into()),
                is_async: true,
                input: JsonObject::new(),
            })
        };
        let response = ModelResponse {
            output: vec![call("a"), call("b")],
            usage: ModelUsage {
                input: 1,
                output: 1,
                cache_read: 0,
                cache_write: 0,
                context: 2,
            },
            provenance: ModelProvenance {
                provider_id: "provider".into(),
                model_id: "model".into(),
            },
            continuation_token: None,
        };
        store
            .append_model_response(agent.id, 0.into(), false, &response)
            .await
            .unwrap();
        store
    }

    /// Runs a test within a call of a provider given `tool_calls`.
    async fn run(
        tool_calls: WasmToolCalls,
        call: &str,
        test: impl AsyncFnOnce(&Accessor<WasmState>),
    ) {
        let capabilities = WasmCapabilities {
            tool_calls: Some(tool_calls),
            ..WasmCapabilities::default()
        };
        let environment = WasmEnvironment {
            granted: capabilities.granted(),
            ..WasmEnvironment::default()
        };
        let mut state = WasmState::new(environment, None);
        state.set_tool_calls(
            capabilities
                .tool_calls
                .map(|tool_calls| tool_calls.for_call(1.into(), call.into())),
        );
        let mut config = Config::new();
        config.wasm_component_model_async(true);
        let mut store = Store::new(&Engine::new(&config).unwrap(), state);
        store
            .run_concurrent(async |accessor| test(accessor).await)
            .await
            .unwrap();
    }

    async fn bind(
        accessor: &Accessor<WasmState>,
        task_handle: &str,
    ) -> Result<(), tool_calls::ToolCallsError> {
        <Host as tool_calls::HostWithStore<WasmState>>::bind(accessor, task_handle.into()).await
    }

    #[test]
    fn binding_needs_no_grant() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let store = store().await;
                let granted = WasmToolCalls::new(move |agent, call| {
                    Access(store.tool_call_access(agent, call))
                });
                let bind_only = granted.clone().bind_only();

                run(granted.clone(), "a", async |accessor| {
                    bind(accessor, "y").await.unwrap();
                })
                .await;
                run(bind_only, "b", async |accessor| {
                    bind(accessor, "x").await.unwrap();
                    <Host as tool_calls::HostWithStore<WasmState>>::detaching(accessor)
                        .await
                        .unwrap();
                    let taken = bind(accessor, "y").await.unwrap_err();
                    let denied = [
                        <Host as tool_calls::HostWithStore<WasmState>>::state(
                            accessor,
                            None,
                            Vec::new(),
                        )
                        .await
                        .map(drop),
                        <Host as tool_calls::HostWithStore<WasmState>>::wait(
                            accessor,
                            Revision::default().into(),
                            tool_calls::TaskWait::All(vec!["a".into()]),
                        )
                        .await,
                        <Host as tool_calls::HostWithStore<WasmState>>::interrupt(
                            accessor,
                            "key".into(),
                            vec!["a".into()],
                        )
                        .await,
                    ];

                    assert_matches!(taken.kind, tool_calls::ToolCallsErrorKind::HandleInUse);
                    for error in denied {
                        let error = error.unwrap_err();
                        assert_matches!(error.kind, tool_calls::ToolCallsErrorKind::Other);
                        assert_eq!(error.message, "this provider was not granted tool calls");
                    }
                })
                .await;
                run(granted, "a", async |accessor| {
                    let taken = bind(accessor, "x").await.unwrap_err();
                    assert_matches!(taken.kind, tool_calls::ToolCallsErrorKind::HandleInUse);
                })
                .await;
            });
    }

    #[test]
    fn pending_tool_calls_carry_toolkits() {
        let call = |id: &str, tool| PendingToolCall {
            id: id.into(),
            tool,
            is_async: true,
        };
        let state = ToolCallsState {
            revision: 1.into(),
            pending_tool_calls: vec![
                call("plain", ToolKey::Tool("read".into())),
                call(
                    "toolkit",
                    ToolKey::Toolkit("linear".into(), "create_issue".into()),
                ),
            ],
            task_handles: BTreeMap::new(),
            messages: MessageCounts::default(),
        };

        let state = tool_calls::ToolCallsState::from(state);

        assert_matches!(
            state.pending_tool_calls.as_slice(),
            [
                tool_calls::PendingToolCall {
                    tool: tool_calls::ToolKey::Tool(alias),
                    ..
                },
                tool_calls::PendingToolCall {
                    tool: tool_calls::ToolKey::Toolkit((toolkit, tool)),
                    ..
                },
            ] if alias == "read" && toolkit == "linear" && tool == "create_issue"
        );
    }
}
