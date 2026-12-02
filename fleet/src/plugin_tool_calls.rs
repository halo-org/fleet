use core::{error::Error, fmt, slice};
use fleet_core::{
    AgentId, JsonValue, Role, RoleName, Roles as _, RuntimeStore as _, ToolCall, ToolCallId,
    ToolKey, ToolName, ToolkitAlias, Tools,
};
use fleet_kit::{
    Extension as _, PendingToolCall, Revision, TaskHandleProperty, TaskStatus, ToolCalls,
    ToolCallsErrorKind, ToolCallsState,
};
use fleet_store::{ContextToolCall, Store, StoreError, ToolCallAccess};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, OnceLock, Weak},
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

/// Reads task handles from tool calls with the declarations of their tools.
///
/// The first declaration read for each tool is kept until its provider is forgotten.
pub struct TaskHandles<T> {
    tools: OnceLock<Weak<T>>,
    declarations: Mutex<Declarations>,
}

/// Task handle properties read from tools, and how often providers were forgotten.
struct Declarations {
    properties: BTreeMap<ToolName, Option<String>>,
    forgotten: u64,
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
    /// A tool could not be loaded.
    LoadTool {
        /// The tool that could not be loaded.
        tool: ToolName,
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
    /// A tool call uses a toolkit, whose task handles cannot be read.
    Toolkit(ToolkitAlias),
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
            for call in &snapshot.context {
                let Some(handle) = self.task_handles.get(&role, &call.call).await? else {
                    continue;
                };
                if let Some(calls) = calls.get_mut(&handle) {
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
            declarations: Mutex::new(Declarations {
                properties: BTreeMap::new(),
                forgotten: 0,
            }),
        }
    }

    /// Binds the tools whose declarations are read.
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

    /// Forgets the declarations read from a provider's tools.
    ///
    /// Declarations still being read are not kept.
    pub fn forget(&self, provider: &str) {
        let mut declarations = self.declarations.lock().expect("never poisoned");
        declarations.properties.retain(|name, _| {
            name.as_ref()
                .split_once(':')
                .map(|(namespace, _)| namespace)
                != Some(provider)
        });
        declarations.forgotten = declarations.forgotten.wrapping_add(1);
    }
}

impl<T: Tools<Error: Send> + Send + Sync> TaskHandles<T> {
    async fn get(
        &self,
        role: &Role,
        call: &ToolCall,
    ) -> Result<Option<String>, PluginToolCallsError<T::Error>> {
        let tool = match &call.tool {
            ToolKey::Tool(alias) => role.tools.get(alias),
            ToolKey::Toolkit(toolkit, _) if role.toolkits.contains_key(toolkit) => {
                return Err(PluginToolCallsError::Toolkit(toolkit.clone()));
            }
            ToolKey::Toolkit(..) => None,
        };
        let Some(tool) = tool else {
            return Ok(None);
        };
        let property = self.property(&tool.name).await?;
        Ok(
            property.and_then(|property| match call.input.get(&property) {
                Some(JsonValue::String(handle)) => Some(handle.clone()),
                _ => None,
            }),
        )
    }

    async fn property(
        &self,
        name: &ToolName,
    ) -> Result<Option<String>, PluginToolCallsError<T::Error>> {
        let forgotten = {
            let declarations = self.declarations.lock().expect("never poisoned");
            if let Some(property) = declarations.properties.get(name) {
                return Ok(property.clone());
            }
            declarations.forgotten
        };
        let tools = self
            .tools
            .get()
            .and_then(Weak::upgrade)
            .ok_or(PluginToolCallsError::ToolsUnavailable)?;
        let (mut loaded, _) = tools
            .load(slice::from_ref(name), &[])
            .await
            .map_err(|source| PluginToolCallsError::LoadTool {
                tool: name.clone(),
                source,
            })?;
        let property = loaded
            .pop()
            .map(|tool| TaskHandleProperty::get(&tool.extensions))
            .transpose()
            .map_err(|source| PluginToolCallsError::InvalidTaskHandleProperty {
                tool: name.clone(),
                source,
            })?
            .flatten()
            .map(|property| property.0);
        let mut declarations = self.declarations.lock().expect("never poisoned");
        if declarations.forgotten != forgotten {
            return Ok(property);
        }
        Ok(declarations
            .properties
            .entry(name.clone())
            .or_insert(property)
            .clone())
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
            Self::LoadTool { tool, source: _ } => write!(f, "could not load tool {tool}"),
            Self::InvalidTaskHandleProperty { tool, source: _ } => {
                write!(f, "invalid task handle property for tool {tool}")
            }
            Self::Toolkit(toolkit) => write!(f, "task handles of toolkit {toolkit} cannot be read"),
        }
    }
}

impl<E: Error + 'static> Error for PluginToolCallsError<E> {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Store(source) => Some(source),
            Self::LoadTool { source, .. } => Some(source),
            Self::InvalidTaskHandleProperty { source, .. } => Some(source),
            Self::RoleNotFound(_) | Self::ToolsUnavailable | Self::Toolkit(_) => None,
        }
    }
}

impl<E: Error + 'static> fleet_core::Error<ToolCallsErrorKind> for PluginToolCallsError<E> {
    fn kind(&self) -> ToolCallsErrorKind {
        match self {
            Self::Store(error) => fleet_core::Error::<ToolCallsErrorKind>::kind(error),
            Self::RoleNotFound(_)
            | Self::ToolsUnavailable
            | Self::LoadTool { .. }
            | Self::InvalidTaskHandleProperty { .. }
            | Self::Toolkit(_) => ToolCallsErrorKind::Other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::assert_matches;
    use fleet_core::{
        Agent, ClientStore as _, Configured, ContentBlock, JsonObject, Message, MessageMode,
        ModelOutput, ModelProvenance, ModelResponse, ModelUsage, Tool, ToolContext, ToolOutput,
        ToolResult, Toolkit, ToolkitName, ToolsErrorKind,
    };
    use fleet_kit::RoleStore as _;
    use futures_util::future;
    use serde_json::json;

    /// Tools where `tasks:run` declares a task handle property.
    struct TaskTools(Mutex<&'static str>);

    #[derive(Debug)]
    struct Unavailable;

    impl Tools for TaskTools {
        type Error = Unavailable;

        fn load(
            &self,
            tools: &[ToolName],
            _: &[ToolkitName],
        ) -> impl Future<Output = Result<(Vec<Tool>, Vec<Toolkit>), Unavailable>> + Send {
            let tools = tools
                .iter()
                .map(|name| {
                    let mut extensions = JsonObject::new();
                    if name.as_ref() == "tasks:run" {
                        TaskHandleProperty((*self.0.lock().unwrap()).into())
                            .insert(&mut extensions)
                            .unwrap();
                    }
                    Tool {
                        name: name.clone(),
                        description: None,
                        is_async: true,
                        input_schema: JsonObject::new(),
                        output_schema: None,
                        extensions,
                    }
                })
                .collect();
            async move {
                tokio::task::yield_now().await;
                Ok((tools, Vec::new()))
            }
        }

        fn execute(
            &self,
            _: &ToolContext,
            _: bool,
            _: &JsonObject,
        ) -> impl Future<Output = Result<ToolOutput, Unavailable>> + Send {
            future::ready(Err(Unavailable))
        }

        fn interrupted_output(
            &self,
            _: &ToolContext,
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

    /// Creates a role that runs `tasks:run` as `run`, `tasks:wait` as `wait` and has the toolkit
    /// `mcp:linear` as `linear`.
    fn role() -> Role {
        Role {
            name: "assistant".into(),
            parameters: BTreeMap::new(),
            model: configured("model"),
            tools: BTreeMap::from([
                ("run".into(), configured("tasks:run")),
                ("wait".into(), configured("tasks:wait")),
            ]),
            toolkits: BTreeMap::from([("linear".into(), configured("mcp:linear"))]),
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

    fn response(calls: &[(&str, &str, serde_json::Value)]) -> ModelResponse {
        ModelResponse {
            output: calls
                .iter()
                .map(|(id, tool, input)| {
                    ModelOutput::ToolCall(ToolCall {
                        id: (*id).into(),
                        tool: ToolKey::Tool((*tool).into()),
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
    fn task_handles_of_toolkit_tools_cannot_be_read() {
        let tools = Arc::new(TaskTools(Mutex::new("task_handle")));
        let task_handles = TaskHandles::new();
        task_handles.bind(&tools);
        let call = |toolkit: &str| ToolCall {
            id: "call".into(),
            tool: ToolKey::Toolkit(toolkit.into(), "create_issue".into()),
            is_async: true,
            input: json!({ "task_handle": "first" })
                .as_object()
                .unwrap()
                .clone(),
        };

        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            let error = task_handles.get(&role(), &call("linear")).await.unwrap_err();
            let unknown = task_handles.get(&role(), &call("missing")).await.unwrap();

            assert_matches!(error, PluginToolCallsError::Toolkit(toolkit) if toolkit == "linear".into());
            assert_eq!(unknown, None);
        });
    }

    #[test]
    fn forgotten_providers_declare_their_tools_again() {
        let tools = Arc::new(TaskTools(Mutex::new("task_handle")));
        let task_handles = TaskHandles::new();
        task_handles.bind(&tools);
        let name = "tasks:run".into();
        let property = || async { task_handles.property(&name).await.unwrap() };

        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            assert_eq!(property().await.as_deref(), Some("task_handle"));
            *tools.0.lock().unwrap() = "handle";
            task_handles.forget("task");
            assert_eq!(property().await.as_deref(), Some("task_handle"));
            task_handles.forget("tasks");
            assert_eq!(property().await.as_deref(), Some("handle"));

            task_handles.forget("tasks");
            let (stale, ()) = future::join(property(), async {
                *tools.0.lock().unwrap() = "task";
                task_handles.forget("tasks");
            })
            .await;
            assert_eq!(stale.as_deref(), Some("handle"));
            assert_eq!(property().await.as_deref(), Some("task"));
        });
    }
}
