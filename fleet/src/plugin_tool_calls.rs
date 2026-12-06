use core::{error::Error, fmt};
use fleet_core::{
    AgentId, JsonValue, Role, RoleName, Roles as _, RuntimeStore as _, ToolCallId, ToolKey,
    ToolName, Tools,
};
use fleet_kit::{
    Extension as _, PendingToolCall, Revision, TaskHandleProperty, TaskStatus, ToolCalls,
    ToolCallsErrorKind, ToolCallsState,
};
use fleet_store::{ContextToolCall, Store, StoreError, ToolCallAccess};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, OnceLock, Weak},
};

/// Access to an agent's own tool calls for a plugin's tool call.
///
/// Task handles are read with the agent's current role.
pub struct PluginToolCalls<T> {
    store: Store,
    agent: AgentId,
    access: ToolCallAccess,
    task_handles: Arc<TaskHandles<T>>,
}

/// Reads task handles from tool calls with the definitions of their tools.
///
/// Definitions are looked up in the tools each time task handles are read.
pub struct TaskHandles<T> {
    tools: OnceLock<Weak<T>>,
}

/// An error returned by [`PluginToolCalls`].
#[derive(Debug)]
pub enum PluginToolCallsError<E> {
    /// A store operation failed.
    Store(StoreError),
    /// The agent's role does not exist.
    RoleNotFound(RoleName),
    /// The tools are not available.
    ToolsUnavailable,
    /// The tools of the agent's role could not be loaded.
    LoadTools {
        /// The agent's role.
        role: RoleName,
        /// The error from the tools provider.
        source: E,
    },
    /// A tool's task handle declaration is invalid.
    InvalidTaskHandleProperty {
        /// The tool with the invalid declaration.
        tool: ToolName,
        /// The error reading the declaration.
        source: serde_json::Error,
    },
}

impl<T> PluginToolCalls<T> {
    /// Grants access to an agent's own tool calls within a driving tool call.
    pub fn new(
        store: Store,
        agent: AgentId,
        call: ToolCallId,
        task_handles: Arc<TaskHandles<T>>,
    ) -> Self {
        Self {
            access: store.tool_call_access(agent, call),
            store,
            agent,
            task_handles,
        }
    }

    /// Namespaces operation keys by the generations and keys of the tool access calls leading to
    /// the caller.
    #[must_use]
    pub fn nested(mut self, keys: Vec<(u64, String)>) -> Self {
        self.access = self.access.nested(keys);
        self
    }
}

impl<T: Tools<Error: Send> + Send + Sync> PluginToolCalls<T> {
    async fn role(&self) -> Result<Role, PluginToolCallsError<T::Error>> {
        let agent = self
            .store
            .agent(self.agent)
            .await
            .map_err(PluginToolCallsError::Store)?
            .ok_or(PluginToolCallsError::Store(StoreError::AgentNotFound))?;
        self.store
            .get(&agent.role.name)
            .await
            .map_err(PluginToolCallsError::Store)?
            .ok_or(PluginToolCallsError::RoleNotFound(agent.role.name))
    }
}

impl<T: Tools<Error: Send> + Send + Sync> ToolCalls for PluginToolCalls<T> {
    type Error = PluginToolCallsError<T::Error>;

    async fn state(
        &self,
        after: Option<Revision>,
        task_handles: &[String],
    ) -> Result<ToolCallsState, Self::Error> {
        let snapshot = self
            .access
            .state(after)
            .await
            .map_err(PluginToolCallsError::Store)?;
        let mut calls = task_handles
            .iter()
            .map(|handle| (handle.clone(), Vec::new()))
            .collect::<BTreeMap<_, _>>();
        if !calls.is_empty() {
            let role = self.role().await?;
            let properties = self
                .task_handles
                .properties(&role, &snapshot.context)
                .await?;
            for call in &snapshot.context {
                let Some(JsonValue::String(handle)) = properties
                    .get(&call.call.tool)
                    .and_then(|property| call.call.input.get(property))
                else {
                    continue;
                };
                if let Some(calls) = calls.get_mut(handle) {
                    calls.push(call);
                }
            }
        }
        let statuses = calls
            .into_iter()
            .map(|(handle, calls)| (handle, task_status(&calls)))
            .collect();

        Ok(ToolCallsState {
            revision: snapshot.revision,
            pending_tool_calls: snapshot
                .pending_tool_calls
                .into_iter()
                .map(|call| PendingToolCall {
                    id: call.id,
                    tool: call.tool,
                    is_async: call.is_async,
                })
                .collect(),
            task_handles: statuses,
            messages: snapshot.messages,
        })
    }

    async fn interrupt(&self, key: &str, calls: &[ToolCallId]) -> Result<(), Self::Error> {
        self.access
            .interrupt(key, calls)
            .await
            .map_err(PluginToolCallsError::Store)
    }
}

impl<T> TaskHandles<T> {
    /// Creates task handles whose tools are bound later.
    pub const fn new() -> Self {
        Self {
            tools: OnceLock::new(),
        }
    }

    /// Binds the tools whose definitions are read.
    ///
    /// # Panics
    ///
    /// Panics if tools are already bound.
    pub fn bind(&self, tools: &Arc<T>) {
        assert!(
            self.tools.set(Arc::downgrade(tools)).is_ok(),
            "tools are bound once"
        );
    }
}

impl<T: Tools<Error: Send> + Send + Sync> TaskHandles<T> {
    /// Returns the task handle properties of the role's tools that calls refer to, by their keys.
    async fn properties<'a>(
        &self,
        role: &Role,
        calls: &'a [ContextToolCall],
    ) -> Result<BTreeMap<&'a ToolKey, String>, PluginToolCallsError<T::Error>> {
        let keys = calls
            .iter()
            .map(|call| &call.call.tool)
            .collect::<BTreeSet<_>>();
        let mut tools = BTreeSet::new();
        let mut toolkits = BTreeSet::new();
        for key in &keys {
            match key {
                ToolKey::Tool(alias) => {
                    tools.extend(role.tools.get(alias).map(|tool| &tool.tool.name));
                }
                ToolKey::Toolkit(toolkit, _) => {
                    toolkits.extend(
                        role.toolkits
                            .get(toolkit)
                            .map(|toolkit| &toolkit.toolkit.name),
                    );
                }
            }
        }
        if tools.is_empty() && toolkits.is_empty() {
            return Ok(BTreeMap::new());
        }
        let tools = tools.into_iter().cloned().collect::<Vec<_>>();
        let toolkits = toolkits.into_iter().cloned().collect::<Vec<_>>();
        let provider = self
            .tools
            .get()
            .and_then(Weak::upgrade)
            .ok_or(PluginToolCallsError::ToolsUnavailable)?;
        let (tools, toolkits) = provider.load(&tools, &toolkits).await.map_err(|source| {
            PluginToolCallsError::LoadTools {
                role: role.name.clone(),
                source,
            }
        })?;
        let tool_definitions = tools
            .into_iter()
            .map(|tool| (tool.name.clone(), tool))
            .collect::<BTreeMap<_, _>>();
        let toolkit_definitions = toolkits
            .into_iter()
            .map(|toolkit| (toolkit.name, toolkit.tools))
            .collect::<BTreeMap<_, _>>();

        let mut properties = BTreeMap::new();
        for key in keys {
            let definition = match key {
                ToolKey::Tool(alias) => role
                    .tools
                    .get(alias)
                    .and_then(|tool| tool_definitions.get(&tool.tool.name)),
                ToolKey::Toolkit(toolkit, alias) => role
                    .toolkits
                    .get(toolkit)
                    .and_then(|toolkit| toolkit_definitions.get(&toolkit.toolkit.name))
                    .and_then(|tools| tools.get(alias)),
            };
            let Some(definition) = definition else {
                continue;
            };
            let property = TaskHandleProperty::get(&definition.extensions).map_err(|source| {
                PluginToolCallsError::InvalidTaskHandleProperty {
                    tool: definition.name.clone(),
                    source,
                }
            })?;
            properties.extend(property.map(|property| (key, property.0)));
        }
        Ok(properties)
    }
}

/// Resolves a handle from the calls in the driving call's context that have it.
///
/// A completed handle names the call whose result came last.
fn task_status(calls: &[&ContextToolCall]) -> TaskStatus {
    let mut running = calls.iter().filter(|call| call.resolved_at.is_none());
    match (running.next(), running.next()) {
        (Some(_), Some(_)) => TaskStatus::Duplicate,
        (Some(call), None) => TaskStatus::Pending(call.call.id.clone()),
        (None, _) => calls
            .iter()
            .max_by_key(|call| call.resolved_at)
            .map_or(TaskStatus::Unknown, |call| {
                TaskStatus::Completed(call.call.id.clone())
            }),
    }
}

impl<E> fmt::Display for PluginToolCallsError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Store(_) => f.write_str("tool call store operation failed"),
            Self::RoleNotFound(role) => write!(f, "role not found: {role}"),
            Self::ToolsUnavailable => f.write_str("tools are not available"),
            Self::LoadTools { role, source: _ } => {
                write!(f, "could not load the tools of role {role}")
            }
            Self::InvalidTaskHandleProperty { tool, source: _ } => {
                write!(f, "invalid task handle property for tool {tool}")
            }
        }
    }
}

impl<E: Error + 'static> Error for PluginToolCallsError<E> {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Store(source) => Some(source),
            Self::LoadTools { source, .. } => Some(source),
            Self::InvalidTaskHandleProperty { source, .. } => Some(source),
            Self::RoleNotFound(_) | Self::ToolsUnavailable => None,
        }
    }
}

impl<E: Error + 'static> fleet_core::Error<ToolCallsErrorKind> for PluginToolCallsError<E> {
    fn kind(&self) -> ToolCallsErrorKind {
        match self {
            Self::Store(error) => fleet_core::Error::<ToolCallsErrorKind>::kind(error),
            Self::RoleNotFound(_)
            | Self::ToolsUnavailable
            | Self::LoadTools { .. }
            | Self::InvalidTaskHandleProperty { .. } => ToolCallsErrorKind::Other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fleet_core::{
        Agent, ClientStore as _, Configured, ContentBlock, JsonObject, Message, MessageMode,
        ModelOutput, ModelProvenance, ModelResponse, ModelUsage, RoleTool, RoleToolkit, Tool,
        ToolCall, ToolContext, ToolEvent, ToolOutput, ToolResult, Toolkit, ToolkitName,
        ToolsErrorKind,
    };
    use fleet_kit::RoleStore as _;
    use futures_util::{Stream, future, stream};
    use serde_json::json;
    use std::sync::Mutex;

    /// Tools where `tasks:run` declares a task handle property, and the toolkit `tasks:default`
    /// has `tasks:run` as `start` and `tasks:wait` as `wait`.
    struct TaskTools(Mutex<&'static str>);

    #[derive(Debug)]
    struct Unavailable;

    impl Tools for TaskTools {
        type Error = Unavailable;

        fn load(
            &self,
            tools: &[ToolName],
            toolkits: &[ToolkitName],
        ) -> impl Future<Output = Result<(Vec<Tool>, Vec<Toolkit>), Unavailable>> + Send {
            let tool = |name: &str| {
                let mut extensions = JsonObject::new();
                if name == "tasks:run" {
                    TaskHandleProperty((*self.0.lock().unwrap()).into())
                        .insert(&mut extensions)
                        .unwrap();
                }
                Tool {
                    name: name.into(),
                    description: None,
                    is_async: true,
                    input_schema: JsonObject::new(),
                    output_schema: None,
                    extensions,
                }
            };
            let tools = tools.iter().map(|name| tool(name.as_ref())).collect();
            let toolkits = toolkits
                .iter()
                .filter(|name| name.as_ref() == "tasks:default")
                .map(|name| Toolkit {
                    name: name.clone(),
                    tools: BTreeMap::from([
                        ("start".into(), tool("tasks:run")),
                        ("wait".into(), tool("tasks:wait")),
                    ]),
                })
                .collect();
            async move {
                tokio::task::yield_now().await;
                Ok((tools, toolkits))
            }
        }

        fn execute(
            &self,
            _: &ToolContext,
            _: bool,
            _: Option<&str>,
            _: &JsonObject,
        ) -> impl Stream<Item = Result<ToolEvent, Unavailable>> + Send {
            stream::iter([Err(Unavailable)])
        }

        fn interrupted_output(
            &self,
            _: &ToolContext,
            _: Option<&str>,
            _: &JsonObject,
        ) -> impl Future<Output = Result<ToolOutput, Unavailable>> + Send {
            future::ready(Err(Unavailable))
        }

        fn unknown_tool_output(
            &self,
            _: AgentId,
            _: &ToolCall,
        ) -> impl Future<Output = Result<ToolOutput, Unavailable>> + Send {
            future::ready(Err(Unavailable))
        }
    }

    impl fmt::Display for Unavailable {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("unavailable")
        }
    }

    impl Error for Unavailable {}

    impl fleet_core::Error<ToolsErrorKind> for Unavailable {
        fn kind(&self) -> ToolsErrorKind {
            ToolsErrorKind::Other
        }
    }

    fn configured<N: for<'a> From<&'a str>>(name: &str) -> Configured<N> {
        Configured {
            name: name.into(),
            config: JsonObject::new(),
        }
    }

    fn role_tool(name: &str) -> RoleTool {
        RoleTool {
            tool: configured(name),
            is_hidden: false,
        }
    }

    /// Creates a role that runs `tasks:run` as `run`, `tasks:wait` as `wait` and has the toolkit
    /// `tasks:default` as `kit`.
    fn role() -> Role {
        Role {
            name: "assistant".into(),
            parameters: BTreeMap::new(),
            model: configured("model"),
            tools: BTreeMap::from([
                ("run".into(), role_tool("tasks:run")),
                ("wait".into(), role_tool("tasks:wait")),
            ]),
            toolkits: BTreeMap::from([(
                "kit".into(),
                RoleToolkit {
                    toolkit: configured("tasks:default"),
                    is_hidden: false,
                },
            )]),
            system_prompt: String::new(),
            compaction: None,
            extensions: JsonObject::new(),
        }
    }

    /// Creates an agent with the role from [`role`].
    async fn agent(store: &Store) {
        let role = role();
        let agent = Agent {
            id: 1.into(),
            role: configured("assistant"),
            extensions: JsonObject::new(),
        };
        let message = Message {
            id: 1.into(),
            mode: MessageMode::Queue,
            content: vec![ContentBlock::Text("Hello".into())],
        };
        store.put_role("role", &role, None).await.unwrap();
        store
            .create_agent("create", &agent, Some(&message))
            .await
            .unwrap();
        store.consume_messages(agent.id, None, true).await.unwrap();
    }

    /// Returns a response with tool calls, where a tool `kit.start` is `start` in the toolkit
    /// `kit`.
    fn response(calls: &[(&str, &str, serde_json::Value)]) -> ModelResponse {
        ModelResponse {
            output: calls
                .iter()
                .map(|(id, tool, input)| {
                    let tool = tool.split_once('.').map_or_else(
                        || ToolKey::Tool((*tool).into()),
                        |(toolkit, alias)| ToolKey::Toolkit(toolkit.into(), alias.into()),
                    );
                    ModelOutput::ToolCall(ToolCall {
                        id: (*id).into(),
                        tool,
                        is_async: true,
                        input: input.as_object().unwrap().clone(),
                    })
                })
                .collect(),
            usage: ModelUsage {
                input: 1,
                output: 1,
                cache_read: 0,
                cache_write: 0,
            },
            provenance: ModelProvenance {
                provider_id: "provider".into(),
                model_id: "model".into(),
            },
            continuation_token: None,
        }
    }

    #[test]
    fn task_handles_are_unique_among_running_calls() {
        use TaskStatus::{Completed, Duplicate, Pending, Unknown};

        let path =
            std::env::temp_dir().join(format!("fleet-task-handles-{}.redb", std::process::id()));
        let tools = Arc::new(TaskTools(Mutex::new("task_handle")));
        let state = async |store: &Store, call: &str| {
            let task_handles = Arc::new(TaskHandles::new());
            task_handles.bind(&tools);
            PluginToolCalls::new(store.clone(), 1.into(), call.into(), task_handles)
                .state(None, &["first".into(), "second".into(), "third".into()])
                .await
                .unwrap()
                .task_handles
                .into_values()
                .collect::<Vec<_>>()
        };
        let complete = async |store: &Store, call: &str| {
            let output = ToolOutput {
                content: vec![],
                structured_content: None,
                is_error: false,
            };
            let result = ToolResult {
                call_id: call.into(),
                output,
            };
            store.append_tool_result(1.into(), &result).await.unwrap();
        };

        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            let store = Store::open(&path).unwrap();
            agent(&store).await;
            let respond = async |latest: u128, response: ModelResponse| {
                store
                    .append_model_response(1.into(), latest.into(), false, &response)
                    .await
                    .unwrap();
            };
            respond(
                0,
                response(&[
                    ("a", "run", json!({ "task_handle": "first" })),
                    ("early", "wait", json!({ "task_handle": "third" })),
                ]),
            )
            .await;
            complete(&store, "a").await;
            respond(
                2,
                response(&[
                    ("b", "run", json!({ "task_handle": "first" })),
                    ("c", "run", json!({ "task_handle": "second" })),
                    ("d", "run", json!({ "task_handle": "second" })),
                ]),
            )
            .await;
            respond(
                3,
                response(&[
                    ("e", "run", json!({ "task_handle": "first" })),
                    ("late", "wait", json!({})),
                ]),
            )
            .await;

            let early = state(&store, "early").await;
            let reused = state(&store, "b").await;
            let running = state(&store, "late").await;
            complete(&store, "b").await;
            complete(&store, "d").await;
            let partly_completed = state(&store, "late").await;
            complete(&store, "e").await;
            complete(&store, "c").await;
            let completed = state(&store, "late").await;
            drop(store);
            let store = Store::open(&path).unwrap();
            let restarted = state(&store, "late").await;
            drop(store);
            std::fs::remove_file(&path).unwrap();

            assert_eq!(early, [Completed("a".into()), Unknown, Unknown]);
            assert_eq!(reused, [Pending("b".into()), Duplicate, Unknown]);
            assert_eq!(running, [Duplicate, Duplicate, Unknown]);
            assert_eq!(
                partly_completed,
                [Pending("e".into()), Pending("c".into()), Unknown]
            );
            assert_eq!(
                completed,
                [Completed("e".into()), Completed("c".into()), Unknown]
            );
            assert_eq!(restarted, completed);
        });
    }

    #[test]
    fn toolkit_tools_declare_task_handles_when_read() {
        let store = Store::memory().unwrap();
        let tools = Arc::new(TaskTools(Mutex::new("task_handle")));
        let task_handles = Arc::new(TaskHandles::new());
        task_handles.bind(&tools);
        let state = async || {
            PluginToolCalls::new(store.clone(), 1.into(), "late".into(), task_handles.clone())
                .state(None, &["first".into(), "second".into(), "third".into()])
                .await
                .unwrap()
                .task_handles
        };

        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            agent(&store).await;
            store
                .append_model_response(
                    1.into(),
                    0.into(),
                    false,
                    &response(&[
                        (
                            "a",
                            "kit.start",
                            json!({ "task_handle": "first", "handle": "third" }),
                        ),
                        ("b", "kit.wait", json!({ "task_handle": "second" })),
                        ("c", "kit.other", json!({ "task_handle": "second" })),
                        ("d", "run", json!({ "task_handle": "second" })),
                        ("late", "wait", json!({})),
                    ]),
                )
                .await
                .unwrap();

            let declared = state().await;
            *tools.0.lock().unwrap() = "handle";
            let changed = state().await;

            assert_eq!(
                declared,
                BTreeMap::from([
                    ("first".into(), TaskStatus::Pending("a".into())),
                    ("second".into(), TaskStatus::Pending("d".into())),
                    ("third".into(), TaskStatus::Unknown),
                ])
            );
            assert_eq!(
                changed,
                BTreeMap::from([
                    ("first".into(), TaskStatus::Unknown),
                    ("second".into(), TaskStatus::Unknown),
                    ("third".into(), TaskStatus::Pending("a".into())),
                ])
            );
        });
    }
}
