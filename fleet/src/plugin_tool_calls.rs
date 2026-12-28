use core::{error::Error, fmt};
use fleet_core::{
    AgentId, Configured, ContentBlock, JsonObject, JsonValue, Role, RoleName, Roles as _,
    RuntimeStore as _, ToolCall, ToolCallId, ToolKey, ToolName, Tools,
};
use fleet_kit::{
    AgentScope, AgentTasks, AgentsErrorKind, Extension as _, Revision, TaskHandleProperty,
    TaskWait, ToolCalls, ToolCallsErrorKind, ToolCallsState,
};
use fleet_store::{AgentDelivery, AgentTaskAccess, Store, StoreError, ToolCallAccess};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Weak,
};

/// Access to an agent's own tool calls for a plugin's tool call.
///
/// The task handles that unbound calls declare are read with the agent's current role and the
/// current tool listings, once the state is newer than the revision a caller waits for.
pub struct PluginToolCalls<T> {
    store: Store,
    agent: AgentId,
    access: ToolCallAccess,
    tools: Weak<T>,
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
    pub const fn new(store: Store, agent: AgentId, access: ToolCallAccess, tools: Weak<T>) -> Self {
        Self {
            store,
            agent,
            access,
            tools,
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

    /// Returns the task handles among `task_handles` that calls declare, by call.
    ///
    /// Only the tools of calls with one of the handles in their input are looked up. A call whose
    /// tool is not in the role or not listed declares nothing.
    async fn declarations(
        &self,
        calls: Vec<ToolCall>,
        task_handles: &[String],
    ) -> Result<BTreeMap<ToolCallId, String>, PluginToolCallsError<T::Error>> {
        let calls = calls
            .into_iter()
            .filter(|call| {
                call.input.values().any(|value| {
                    matches!(value, JsonValue::String(handle) if task_handles.contains(handle))
                })
            })
            .collect::<Vec<_>>();
        if calls.is_empty() {
            return Ok(BTreeMap::new());
        }
        let role = self.role().await?;
        let mut tools = BTreeSet::new();
        let mut toolkits = BTreeSet::new();
        for call in &calls {
            match &call.tool {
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
        let tools = tools.into_iter().cloned().collect::<Vec<_>>();
        let toolkits = toolkits.into_iter().cloned().collect::<Vec<_>>();
        let provider = self
            .tools
            .upgrade()
            .ok_or(PluginToolCallsError::ToolsUnavailable)?;
        let (tools, toolkits) = provider.load(&tools, &toolkits).await.map_err(|source| {
            PluginToolCallsError::LoadTools {
                role: role.name.clone(),
                source,
            }
        })?;

        let mut declared = BTreeMap::new();
        for call in calls {
            let definition = match &call.tool {
                ToolKey::Tool(alias) => role.tools.get(alias).and_then(|role_tool| {
                    tools.iter().find(|tool| tool.name == role_tool.tool.name)
                }),
                ToolKey::Toolkit(toolkit, alias) => role
                    .toolkits
                    .get(toolkit)
                    .and_then(|role_toolkit| {
                        toolkits
                            .iter()
                            .find(|toolkit| toolkit.name == role_toolkit.toolkit.name)
                    })
                    .and_then(|toolkit| toolkit.tools.get(alias)),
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
            if let Some(JsonValue::String(handle)) = property
                .as_ref()
                .and_then(|TaskHandleProperty(property)| call.input.get(property))
                && task_handles.contains(handle)
            {
                declared.insert(call.id, handle.clone());
            }
        }
        Ok(declared)
    }
}

impl<T: Tools<Error: Send> + Send + Sync> ToolCalls for PluginToolCalls<T> {
    type Error = PluginToolCallsError<T::Error>;

    async fn bind(&self, task_handle: &str) -> Result<(), Self::Error> {
        self.access
            .bind(task_handle)
            .await
            .map_err(PluginToolCallsError::Store)
    }

    fn detaching(&self) {
        self.access.detaching();
    }

    async fn finish_turn(&self) -> Result<(), Self::Error> {
        self.access
            .finish_turn()
            .await
            .map_err(PluginToolCallsError::Store)
    }

    async fn set_turn_end(&self, key: &str, name: &str, active: bool) -> Result<(), Self::Error> {
        self.access
            .set_turn_end(key, name, active)
            .await
            .map_err(PluginToolCallsError::Store)
    }

    async fn request_turn_end(&self, key: &str) -> Result<String, Self::Error> {
        self.access
            .request_turn_end(key)
            .await
            .map_err(PluginToolCallsError::Store)
    }

    async fn withdraw_turn_end(&self, token: &str) -> Result<(), Self::Error> {
        self.access
            .withdraw_turn_end(token)
            .await
            .map_err(PluginToolCallsError::Store)
    }

    async fn state(
        &self,
        after: Option<Revision>,
        task_handles: &[String],
    ) -> Result<ToolCallsState, Self::Error> {
        let state = self
            .access
            .state(after, &[], &BTreeMap::new())
            .await
            .map_err(PluginToolCallsError::Store)?;
        if task_handles.is_empty() {
            return Ok(state);
        }
        let calls = self
            .access
            .unbound_calls()
            .await
            .map_err(PluginToolCallsError::Store)?;
        let declared = self.declarations(calls, task_handles).await?;
        self.access
            .state(None, task_handles, &declared)
            .await
            .map_err(PluginToolCallsError::Store)
    }

    async fn wait(&self, after: Revision, tasks: TaskWait) -> Result<(), Self::Error> {
        self.access
            .wait(after, tasks)
            .await
            .map_err(PluginToolCallsError::Store)
    }

    async fn interrupt(&self, key: &str, calls: &[ToolCallId]) -> Result<(), Self::Error> {
        self.access
            .interrupt(key, calls)
            .await
            .map_err(PluginToolCallsError::Store)
    }
}

/// Publication and messaging within the same context as task handle lookup.
pub struct PluginAgentTasks<T> {
    /// Agent access of this invocation.
    pub agents: AgentTaskAccess,
    /// Resolves the declarations of other pending calls.
    pub calls: PluginToolCalls<T>,
}

impl<T: Tools<Error: Send> + Send + Sync> AgentTasks for PluginAgentTasks<T> {
    type Error = PluginToolCallsError<T::Error>;

    async fn spawn(
        &self,
        key: &str,
        task: &str,
        role: &Configured<RoleName>,
        extensions: &JsonObject,
        prompt: Option<&str>,
    ) -> Result<AgentScope, Self::Error> {
        self.agents
            .spawn_task(key, task, role, extensions, prompt)
            .await
            .map_err(PluginToolCallsError::Store)
    }

    async fn message(
        &self,
        key: &str,
        task: &str,
        roles: Option<&[String]>,
        content: &[ContentBlock],
    ) -> Result<(AgentId, fleet_core::MessageId), Self::Error> {
        loop {
            match self
                .agents
                .send_task(key, task, roles, content)
                .await
                .map_err(PluginToolCallsError::Store)?
            {
                AgentDelivery::Queued(id, message) => return Ok((id, message)),
                AgentDelivery::Unbound { revision, calls } => {
                    let declared = self.calls.declarations(calls, &[task.to_owned()]).await?;
                    if declared.is_empty() {
                        return Err(PluginToolCallsError::Store(StoreError::AgentNotFound));
                    }
                    self.calls.state(Some(revision), &[]).await?;
                }
            }
        }
    }
}

impl<E: Error + 'static> fleet_core::Error<AgentsErrorKind> for PluginToolCallsError<E> {
    fn kind(&self) -> AgentsErrorKind {
        match self {
            Self::Store(error) => fleet_core::Error::<AgentsErrorKind>::kind(error),
            _ => AgentsErrorKind::Other,
        }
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
    use core::{assert_matches, pin::pin};
    use fleet_core::{
        Agent, ClientStore as _, Configured, ContentBlock, JsonObject, Message, MessageMode,
        MessageOrigin, ModelOutput, ModelProvenance, ModelResponse, ModelUsage, RoleTool,
        RoleToolkit, Tool, ToolContext, ToolEvent, ToolOutput, Toolkit, ToolkitName,
        ToolsErrorKind,
    };
    use fleet_kit::{RoleStore as _, TaskStatus};
    use futures_util::{
        Stream,
        future::{self, Either},
        stream,
    };
    use serde_json::json;
    use std::sync::{Arc, Mutex};

    /// Tools where `tasks:run` declares the task handle property it holds, and the toolkit
    /// `tasks:kit` has `tasks:run` as `start`. Loading fails without a property.
    struct Listing(Mutex<Option<&'static str>>);

    #[derive(Debug)]
    struct Unavailable;

    impl Tools for Listing {
        type Error = Unavailable;

        fn load(
            &self,
            tools: &[ToolName],
            toolkits: &[ToolkitName],
        ) -> impl Future<Output = Result<(Vec<Tool>, Vec<Toolkit>), Unavailable>> + Send {
            let property = *self.0.lock().unwrap();
            let tool = |name: &str| {
                let mut extensions = JsonObject::new();
                if let Some(property) = property
                    && name == "tasks:run"
                {
                    TaskHandleProperty(property.into())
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
            let toolkits = toolkits
                .iter()
                .map(|name| Toolkit {
                    name: name.clone(),
                    tools: BTreeMap::from([("start".into(), tool("tasks:run"))]),
                })
                .collect();
            let tools = tools.iter().map(|name| tool(name.as_ref())).collect();
            future::ready(property.map(|_| (tools, toolkits)).ok_or(Unavailable))
        }

        fn execute(
            &self,
            _: &ToolContext,
            _: bool,
            _: &JsonObject,
        ) -> impl Stream<Item = Result<ToolEvent, Unavailable>> + Send {
            stream::iter([Err(Unavailable)])
        }

        fn interrupt(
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

    /// Creates agent 1, whose role runs `tasks:run` as `run`, `tasks:wait` as `wait` and has
    /// `tasks:kit` as `kit`, with a response that makes the given calls.
    async fn agent(store: &Store, calls: &[(&str, ToolKey, serde_json::Value)]) {
        let role_tool = |name: &str| RoleTool {
            tool: configured(name),
            is_hidden: false,
        };
        let role = Role {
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
                    toolkit: configured("tasks:kit"),
                    is_hidden: false,
                },
            )]),
            system_prompt: String::new(),
            compaction: None,
            extensions: JsonObject::new(),
        };
        let agent = Agent {
            id: 1.into(),
            role: configured("assistant"),
            extensions: JsonObject::new(),
        };
        let message = Message {
            id: 1.into(),
            origin: MessageOrigin::Client,
            mode: MessageMode::Queue,
            content: vec![ContentBlock::Text("Hello".into())],
        };
        let response = ModelResponse {
            output: calls
                .iter()
                .map(|(id, tool, input)| {
                    ModelOutput::ToolCall(ToolCall {
                        id: (*id).into(),
                        tool: tool.clone(),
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
                context: 2,
            },
            provenance: ModelProvenance {
                provider_id: "provider".into(),
                model_id: "model".into(),
            },
            continuation_token: None,
        };
        store.put_role("role", &role, None).await.unwrap();
        store
            .create_agent("create", &agent, Some(&message))
            .await
            .unwrap();
        store.consume_messages(agent.id, None, true).await.unwrap();
        store
            .append_model_response(agent.id, 0.into(), false, &response)
            .await
            .unwrap();
    }

    /// Returns the output of `future` if it is ready once the store has answered a few more
    /// requests.
    async fn ready<F: Future + Unpin>(store: &Store, future: F) -> Option<F::Output> {
        let requests = async {
            for _ in 0..8 {
                store.agent_state(1.into()).await.unwrap();
            }
        };
        match future::select(future, pin!(requests)).await {
            Either::Left((output, _)) => Some(output),
            Either::Right(((), _)) => None,
        }
    }

    fn access(store: &Store, tools: &Arc<Listing>) -> PluginToolCalls<Listing> {
        PluginToolCalls::new(
            store.clone(),
            1.into(),
            store.tool_call_access(1.into(), "wait".into()),
            Arc::downgrade(tools),
        )
    }

    fn run(test: impl AsyncFnOnce()) {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(test());
    }

    #[test]
    fn calls_declare_the_handles_in_the_properties_their_tools_list() {
        run(async || {
            let store = Store::memory().unwrap();
            let tools = Arc::new(Listing(Mutex::new(Some("task"))));
            let access = access(&store, &tools);
            let task_handles = ["first".into(), "second".into(), "third".into()];
            let message = Message {
                id: 2.into(),
                origin: MessageOrigin::Client,
                mode: MessageMode::Steer,
                content: vec![ContentBlock::Text("Hello".into())],
            };
            agent(
                &store,
                &[
                    (
                        "a",
                        ToolKey::Tool("run".into()),
                        json!({ "task": "first", "title": "third" }),
                    ),
                    (
                        "b",
                        ToolKey::Tool("run".into()),
                        json!({ "title": "second" }),
                    ),
                    (
                        "c",
                        ToolKey::Toolkit("kit".into(), "start".into()),
                        json!({ "task": "third" }),
                    ),
                    ("wait", ToolKey::Tool("wait".into()), json!({})),
                ],
            )
            .await;

            let declared = access.state(None, &task_handles).await.unwrap();
            let mut woken = pin!(access.state(Some(declared.revision), &task_handles));
            assert!(ready(&store, &mut woken).await.is_none());
            *tools.0.lock().unwrap() = Some("title");
            store
                .send_message("steer", 1.into(), &message)
                .await
                .unwrap();
            let changed = ready(&store, woken).await.unwrap().unwrap();

            assert_eq!(
                declared.task_handles,
                BTreeMap::from([("second".into(), TaskStatus::Unknown)])
            );
            assert_eq!(
                changed.task_handles,
                BTreeMap::from([("first".into(), TaskStatus::Unknown)])
            );
        });
    }

    #[test]
    fn listings_are_loaded_only_for_calls_with_a_requested_handle() {
        run(async || {
            let store = Store::memory().unwrap();
            let tools = Arc::new(Listing(Mutex::new(None)));
            let access = access(&store, &tools);
            agent(
                &store,
                &[
                    ("a", ToolKey::Tool("run".into()), json!({ "task": "first" })),
                    ("wait", ToolKey::Tool("wait".into()), json!({})),
                ],
            )
            .await;

            let unrelated = access.state(None, &["typo".into()]).await.unwrap();
            let error = access.state(None, &["first".into()]).await.unwrap_err();

            assert_eq!(
                unrelated.task_handles,
                BTreeMap::from([("typo".into(), TaskStatus::Unknown)])
            );
            assert_matches!(error, PluginToolCallsError::LoadTools { .. });
        });
    }
}
