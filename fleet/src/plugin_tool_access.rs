use core::{error::Error, fmt, pin::pin};
use fleet_core::{
    Agent, AgentId, ConfiguredTool, JsonObject, ParametersError, Recovery, Role, RoleInstance,
    RoleName, Roles as _, RuntimeStore as _, ToolCallId, ToolContext, ToolEvent, ToolKey,
    ToolOutput, Tools, ToolsErrorKind,
};
use fleet_kit::{AgentTool, ToolAccess, ToolAccessErrorKind};
use fleet_store::{Store, StoreError, ToolAccessReceipt, ToolAccessScope};
use futures_util::StreamExt as _;
use sha2::{Digest as _, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, OnceLock, Weak},
};

/// An agent, a caller's call ID and the key of a call it makes.
type CallKey = (AgentId, ToolCallId, String);

/// Access to the tools of an agent's role for a plugin's tool call.
///
/// The role is read for each operation. A tool runs as the role would run it for a direct call,
/// with a call ID derived from the caller's call ID, the generation the call started in and the
/// key.
pub struct PluginToolAccess<T> {
    store: Store,
    agent: AgentId,
    call: ToolCallId,
    scope: CallScope,
    records: ToolAccessScope,
    calls: Arc<NestedCalls<T>>,
}

/// The tool calls running through tool access and the tools that run them.
///
/// Scoped access of a call running through tool access belongs to its outermost driving call. Calls
/// with the same key run one at a time.
pub struct NestedCalls<T> {
    tools: OnceLock<Weak<T>>,
    budget: u64,
    keys: Mutex<BTreeMap<CallKey, KeyLock>>,
    running: Mutex<BTreeMap<(AgentId, ToolCallId), CallScope>>,
}

/// The driving call of a tool call and the calls through tool access leading to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallScope {
    /// The outermost driving call.
    pub call: ToolCallId,
    /// The generation and key of each call through tool access, from the driving call down.
    pub keys: Vec<(u64, String)>,
}

/// A use of a caller's key, which keeps the key registered until it is dropped.
struct KeyUse<'a, T> {
    calls: &'a NestedCalls<T>,
    id: CallKey,
    execution: Arc<tokio::sync::Mutex<()>>,
}

/// A call running through tool access, which keeps its scope registered until it is dropped.
struct Running<'a, T> {
    calls: &'a NestedCalls<T>,
    id: (AgentId, ToolCallId),
}

/// The execution lock of a caller's key and the number of its uses.
#[derive(Default)]
struct KeyLock {
    uses: usize,
    execution: Arc<tokio::sync::Mutex<()>>,
}

/// An error returned by [`PluginToolAccess`].
#[derive(Debug)]
pub enum PluginToolAccessError<E> {
    /// A store operation failed.
    Store(StoreError),
    /// The agent's role does not exist.
    RoleNotFound(RoleName),
    /// The role's parameters could not be applied.
    InvalidParameters {
        /// The agent's role.
        role: RoleName,
        /// The error applying the parameters.
        source: ParametersError,
    },
    /// The tool is not in the agent's role.
    ToolNotFound(ToolKey),
    /// The role names a tool or toolkit that its provider does not list.
    Unlisted {
        /// The agent's role.
        role: RoleName,
        /// The name of the tool or toolkit.
        name: String,
    },
    /// The tools are not available.
    ToolsUnavailable,
    /// The tools of the agent's role could not be loaded.
    LoadTools {
        /// The agent's role.
        role: RoleName,
        /// The error from the tools provider.
        source: E,
    },
    /// The tool failed.
    ExecuteTool {
        /// The tool called.
        tool: ToolKey,
        /// The error from the tools provider.
        source: E,
    },
    /// The tool could not be interrupted.
    InterruptTool {
        /// The tool called.
        tool: ToolKey,
        /// The error from the tools provider.
        source: E,
    },
    /// The tool ended its execution without an output.
    IncompleteOutput(ToolKey),
    /// The tool suspended the call, which only a driving call can do.
    Suspended(ToolKey),
    /// A call to forget is running.
    CallRunning(String),
}

impl<T> PluginToolAccess<T> {
    /// Grants access to the tools of an agent's role within a tool call.
    pub fn new(store: Store, agent: AgentId, call: ToolCallId, calls: Arc<NestedCalls<T>>) -> Self {
        let scope = calls.scope(agent, call.clone());
        let records = store
            .tool_access_scope(agent, scope.call.clone())
            .nested(scope.keys.clone());
        Self {
            store,
            agent,
            call,
            scope,
            records,
            calls,
        }
    }
}

impl<T: Tools<Error: Send> + Send + Sync> PluginToolAccess<T> {
    async fn role(&self) -> Result<(Agent, Role), PluginToolAccessError<T::Error>> {
        let agent = self
            .store
            .agent(self.agent)
            .await
            .map_err(PluginToolAccessError::Store)?
            .ok_or(PluginToolAccessError::Store(StoreError::AgentNotFound))?;
        let role = self
            .store
            .get(&agent.role.name)
            .await
            .map_err(PluginToolAccessError::Store)?
            .ok_or_else(|| PluginToolAccessError::RoleNotFound(agent.role.name.clone()))?;
        Ok((agent, role))
    }

    /// Returns a tool of the role as configured with the role's extensions, looking up toolkit
    /// tools.
    async fn configured(
        &self,
        tools: &T,
        tool: &ToolKey,
    ) -> Result<(ConfiguredTool, JsonObject), PluginToolAccessError<T::Error>> {
        let (agent, role) = self.role().await?;
        let instance = RoleInstance::new(&role, &agent.role.config);
        let invalid = |source| PluginToolAccessError::InvalidParameters {
            role: agent.role.name.clone(),
            source,
        };
        let configured = match tool {
            ToolKey::Tool(alias) => instance
                .tool(alias)
                .map_err(invalid)?
                .map(ConfiguredTool::Tool),
            ToolKey::Toolkit(toolkit, alias) => instance
                .toolkit(toolkit)
                .map_err(invalid)?
                .map(|toolkit| ConfiguredTool::Toolkit(toolkit, alias.clone())),
        };
        let Some(configured) = configured else {
            return Err(PluginToolAccessError::ToolNotFound(tool.clone()));
        };
        if let ConfiguredTool::Toolkit(toolkit, alias) = &configured {
            let (_, toolkits) = tools
                .load(&[], core::slice::from_ref(&toolkit.name))
                .await
                .map_err(|source| PluginToolAccessError::LoadTools {
                    role: role.name.clone(),
                    source,
                })?;
            if !toolkits
                .iter()
                .any(|listed| listed.name == toolkit.name && listed.tools.contains_key(alias))
            {
                return Err(PluginToolAccessError::ToolNotFound(tool.clone()));
            }
        }
        Ok((configured, instance.extensions().map_err(invalid)?))
    }

    /// Registers the scope of the call made by this caller with a key in a generation.
    fn register(&self, generation: u64, key: &str) -> Running<'_, T> {
        let mut keys = self.scope.keys.clone();
        keys.push((generation, key.into()));
        let scope = CallScope {
            call: self.scope.call.clone(),
            keys,
        };
        let id = (self.agent, nested_call_id(&self.call, generation, key));
        self.calls.running().insert(id.clone(), scope);
        Running {
            calls: &self.calls,
            id,
        }
    }

    fn tools(&self) -> Result<Arc<T>, PluginToolAccessError<T::Error>> {
        self.calls
            .tools
            .get()
            .and_then(Weak::upgrade)
            .ok_or(PluginToolAccessError::ToolsUnavailable)
    }
}

impl<T: Tools<Error: Send> + Send + Sync> ToolAccess for PluginToolAccess<T> {
    type Error = PluginToolAccessError<T::Error>;

    async fn list(&self) -> Result<Vec<AgentTool>, Self::Error> {
        self.records
            .check_open()
            .await
            .map_err(PluginToolAccessError::Store)?;
        let (_, role) = self.role().await?;
        if role.tools.is_empty() && role.toolkits.is_empty() {
            return Ok(Vec::new());
        }
        let names = role
            .tools
            .values()
            .map(|tool| tool.tool.name.clone())
            .collect::<Vec<_>>();
        let toolkit_names = role
            .toolkits
            .values()
            .map(|toolkit| toolkit.toolkit.name.clone())
            .collect::<Vec<_>>();
        let (tools, toolkits) =
            self.tools()?
                .load(&names, &toolkit_names)
                .await
                .map_err(|source| PluginToolAccessError::LoadTools {
                    role: role.name.clone(),
                    source,
                })?;
        let unlisted = |name: &dyn fmt::Display| PluginToolAccessError::Unlisted {
            role: role.name.clone(),
            name: name.to_string(),
        };

        let mut listed = Vec::new();
        for (alias, role_tool) in &role.tools {
            let definition = tools
                .iter()
                .find(|tool| tool.name == role_tool.tool.name)
                .ok_or_else(|| unlisted(&role_tool.tool.name))?;
            listed.push(AgentTool {
                key: ToolKey::Tool(alias.clone()),
                definition: definition.clone(),
                is_hidden: role_tool.is_hidden,
            });
        }
        for (toolkit_alias, role_toolkit) in &role.toolkits {
            let toolkit = toolkits
                .iter()
                .find(|toolkit| toolkit.name == role_toolkit.toolkit.name)
                .ok_or_else(|| unlisted(&role_toolkit.toolkit.name))?;
            for (alias, definition) in &toolkit.tools {
                listed.push(AgentTool {
                    key: ToolKey::Toolkit(toolkit_alias.clone(), alias.clone()),
                    definition: definition.clone(),
                    is_hidden: role_toolkit.is_hidden,
                });
            }
        }
        Ok(listed)
    }

    async fn call(
        &self,
        key: &str,
        tool: &ToolKey,
        input: &JsonObject,
    ) -> Result<ToolOutput, Self::Error> {
        let used = self.calls.enter(self.agent, self.call.clone(), key);
        let _execution = used.execution.lock().await;
        let receipt = self
            .records
            .receipt(key, tool, input)
            .await
            .map_err(PluginToolAccessError::Store)?;
        if let ToolAccessReceipt::Completed(output) = receipt {
            return Ok(output);
        }
        let tools = self.tools()?;
        let (configured, role_extensions) = self.configured(&tools, tool).await?;
        let (receipt, generation) = self
            .records
            .start(key, tool, input, self.calls.budget)
            .await
            .map_err(PluginToolAccessError::Store)?;
        let is_retry = match receipt {
            ToolAccessReceipt::New => false,
            ToolAccessReceipt::Started => true,
            ToolAccessReceipt::Completed(output) => return Ok(output),
        };
        let running = self.register(generation, key);
        let context = ToolContext {
            tool: configured,
            agent_id: self.agent,
            call_id: running.id.1.clone(),
            role_extensions,
        };
        let mut events = pin!(tools.execute(&context, is_retry, input));
        let output = loop {
            match events.next().await {
                Some(Ok(ToolEvent::Detached(_))) => {}
                Some(Ok(ToolEvent::Suspended(_))) => {
                    return Err(PluginToolAccessError::Suspended(tool.clone()));
                }
                Some(Ok(ToolEvent::Output(output))) => break output,
                Some(Err(source)) => {
                    return Err(PluginToolAccessError::ExecuteTool {
                        tool: tool.clone(),
                        source,
                    });
                }
                None => return Err(PluginToolAccessError::IncompleteOutput(tool.clone())),
            }
        };
        self.records
            .complete(key, generation, tool, input, &output)
            .await
            .map_err(PluginToolAccessError::Store)
    }

    async fn interrupt(&self) -> Result<(), Self::Error> {
        let pending = self
            .records
            .pending()
            .await
            .map_err(PluginToolAccessError::Store)?;
        let interrupt = async |(generation, call): (u64, fleet_core::ToolCall)| {
            let tools = self.tools()?;
            let (tool, role_extensions) = match self.configured(&tools, &call.tool).await {
                Err(PluginToolAccessError::ToolNotFound(_)) => return Ok(()),
                configured => configured?,
            };
            let running = self.register(generation, call.id.as_ref());
            let context = ToolContext {
                tool,
                agent_id: self.agent,
                call_id: running.id.1.clone(),
                role_extensions,
            };
            tools
                .interrupt(&context, &call.input)
                .await
                .map_err(|source| PluginToolAccessError::InterruptTool {
                    tool: call.tool,
                    source,
                })?;
            Ok(())
        };
        futures_util::future::join_all(pending.into_iter().map(interrupt))
            .await
            .into_iter()
            .collect()
    }

    async fn checkpoint(&self, state: &[u8], forget: &[String]) -> Result<(), Self::Error> {
        let keys = forget.iter().collect::<BTreeSet<_>>();
        let used = keys
            .iter()
            .map(|key| self.calls.enter(self.agent, self.call.clone(), key))
            .collect::<Vec<_>>();
        let _executions = used
            .iter()
            .zip(keys)
            .map(|(used, key)| {
                used.execution
                    .try_lock()
                    .map_err(|_| PluginToolAccessError::CallRunning(key.clone()))
            })
            .collect::<Result<Vec<_>, _>>()?;
        self.records
            .checkpoint(state, forget, self.calls.budget)
            .await
            .map_err(PluginToolAccessError::Store)
    }
}

impl<T: Tools<Error: Send> + Send + Sync> fleet_kit::CallState for PluginToolAccess<T> {
    type Error = PluginToolAccessError<T::Error>;

    async fn get(&self) -> Result<Option<Vec<u8>>, Self::Error> {
        self.records
            .state()
            .await
            .map_err(PluginToolAccessError::Store)
    }

    async fn checkpoint(&self, state: &[u8]) -> Result<(), Self::Error> {
        self.records
            .checkpoint(state, &[], self.calls.budget)
            .await
            .map_err(PluginToolAccessError::Store)
    }
}

impl<T> NestedCalls<T> {
    /// Creates nested calls whose tools are bound later, with a budget in bytes for each driving
    /// call.
    pub const fn new(budget: u64) -> Self {
        Self {
            tools: OnceLock::new(),
            budget,
            keys: Mutex::new(BTreeMap::new()),
            running: Mutex::new(BTreeMap::new()),
        }
    }

    /// Binds the tools that run nested calls.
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

    /// Returns the scope of an agent's tool call, which is its own unless it runs through tool
    /// access.
    pub fn scope(&self, agent: AgentId, call: ToolCallId) -> CallScope {
        self.running().get(&(agent, call.clone())).map_or_else(
            || CallScope {
                call,
                keys: Vec::new(),
            },
            Clone::clone,
        )
    }

    /// Uses the key of a call made by the caller with the given call ID.
    fn enter(&self, agent: AgentId, call: ToolCallId, key: &str) -> KeyUse<'_, T> {
        let id = (agent, call, key.to_owned());
        let mut keys = self.keys();
        let lock = keys.entry(id.clone()).or_default();
        lock.uses = lock.uses.checked_add(1).expect("uses do not overflow");
        KeyUse {
            calls: self,
            id,
            execution: Arc::clone(&lock.execution),
        }
    }

    fn keys(&self) -> std::sync::MutexGuard<'_, BTreeMap<CallKey, KeyLock>> {
        self.keys.lock().expect("nested key lock is not poisoned")
    }

    fn running(&self) -> std::sync::MutexGuard<'_, BTreeMap<(AgentId, ToolCallId), CallScope>> {
        self.running
            .lock()
            .expect("nested call lock is not poisoned")
    }
}

impl<T> Drop for KeyUse<'_, T> {
    fn drop(&mut self) {
        let mut keys = self.calls.keys();
        let lock = keys.get_mut(&self.id).expect("a used key is registered");
        lock.uses = lock.uses.checked_sub(1).expect("the key is in use");
        if lock.uses == 0 {
            keys.remove(&self.id);
        }
    }
}

impl<T> Drop for Running<'_, T> {
    fn drop(&mut self) {
        self.calls.running().remove(&self.id);
    }
}

/// Derives the ID of a call through tool access from the caller's call ID, the generation the call
/// started in and the key.
fn nested_call_id(call: &ToolCallId, generation: u64, key: &str) -> ToolCallId {
    let digest = Sha256::digest(
        serde_json::to_vec(&(call.as_ref(), generation, key))
            .expect("call identities can be serialized"),
    );
    let id = u128::from_be_bytes(*digest.first_chunk().expect("digest contains 16 bytes"));
    format!("{id:032x}").as_str().into()
}

fn describe(tool: &ToolKey) -> String {
    match tool {
        ToolKey::Tool(alias) => alias.to_string(),
        ToolKey::Toolkit(toolkit, alias) => format!("{alias} in toolkit {toolkit}"),
    }
}

impl<E> fmt::Display for PluginToolAccessError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Store(_) => f.write_str("tool access store operation failed"),
            Self::RoleNotFound(role) => write!(f, "role not found: {role}"),
            Self::InvalidParameters { role, source: _ } => {
                write!(f, "could not apply the parameters of role {role}")
            }
            Self::ToolNotFound(tool) => write!(f, "tool not found: {}", describe(tool)),
            Self::Unlisted { role, name } => {
                write!(
                    f,
                    "role {role} names {name}, which its provider does not list"
                )
            }
            Self::ToolsUnavailable => f.write_str("tools are not available"),
            Self::LoadTools { role, source: _ } => {
                write!(f, "could not load the tools of role {role}")
            }
            Self::ExecuteTool { tool, source: _ } => {
                write!(f, "tool {} failed", describe(tool))
            }
            Self::InterruptTool { tool, source: _ } => {
                write!(f, "could not interrupt tool {}", describe(tool))
            }
            Self::IncompleteOutput(tool) => {
                write!(f, "tool {} ended without an output", describe(tool))
            }
            Self::Suspended(tool) => {
                write!(
                    f,
                    "tool {} suspended, which calls through tool access cannot do",
                    describe(tool)
                )
            }
            Self::CallRunning(key) => write!(f, "call {key} cannot be forgotten while it runs"),
        }
    }
}

impl<E: Error + 'static> Error for PluginToolAccessError<E> {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Store(source) => Some(source),
            Self::InvalidParameters { source, .. } => Some(source),
            Self::LoadTools { source, .. }
            | Self::ExecuteTool { source, .. }
            | Self::InterruptTool { source, .. } => Some(source),
            Self::RoleNotFound(_)
            | Self::ToolNotFound(_)
            | Self::Unlisted { .. }
            | Self::ToolsUnavailable
            | Self::IncompleteOutput(_)
            | Self::Suspended(_)
            | Self::CallRunning(_) => None,
        }
    }
}

impl<E: fleet_core::Error<ToolsErrorKind> + 'static> fleet_core::Error<ToolAccessErrorKind>
    for PluginToolAccessError<E>
{
    fn kind(&self) -> ToolAccessErrorKind {
        match self {
            Self::Store(error) => fleet_core::Error::<ToolAccessErrorKind>::kind(error),
            Self::ToolNotFound(_) => ToolAccessErrorKind::ToolNotFound,
            Self::CallRunning(_) => ToolAccessErrorKind::Conflict,
            Self::RoleNotFound(_)
            | Self::InvalidParameters { .. }
            | Self::Unlisted { .. }
            | Self::ToolsUnavailable
            | Self::LoadTools { .. }
            | Self::ExecuteTool { .. }
            | Self::InterruptTool { .. }
            | Self::IncompleteOutput(_)
            | Self::Suspended(_) => ToolAccessErrorKind::Other,
        }
    }

    fn recovery(&self) -> Recovery {
        match self {
            Self::RoleNotFound(_)
            | Self::InvalidParameters { .. }
            | Self::ToolNotFound(_)
            | Self::Unlisted { .. }
            | Self::Suspended(_) => Recovery::Never,
            Self::LoadTools { source, .. }
            | Self::ExecuteTool { source, .. }
            | Self::InterruptTool { source, .. } => source.recovery(),
            Self::Store(_)
            | Self::ToolsUnavailable
            | Self::IncompleteOutput(_)
            | Self::CallRunning(_) => Recovery::Unknown,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::future::pending;
    use core::pin::pin;
    use fleet_core::{
        ClientStore as _, Configured, ContentBlock, Error as _, Message, MessageMode,
        MessageOrigin, ModelOutput, ModelProvenance, ModelResponse, ModelUsage, RoleParameter,
        RoleParameterTarget, RoleTool, RoleToolkit, Tool, ToolCall, ToolName, ToolResult, Toolkit,
        ToolkitName,
    };
    use fleet_kit::RoleStore as _;
    use futures_util::{
        FutureExt as _, Stream,
        future::{self, Either},
        stream,
    };
    use serde_json::json;

    /// Tools that behave as their names say and record their executions.
    ///
    /// Every tool detaches before its output, or suspends instead when its input has `until`.
    /// `echo` returns its input's `text` and `flaky` fails its first execution until a time.
    /// `unsafe` never completes a first attempt and is unsafe to retry. `gate` waits to be notified.
    /// `nested` calls `echo` through tool access and adds its scope and state as structured content.
    #[derive(Default)]
    struct Script {
        store: OnceLock<Store>,
        calls: OnceLock<Arc<NestedCalls<Self>>>,
        executions: Mutex<Vec<(ToolContext, bool)>>,
        interruptions: Mutex<Vec<Option<Vec<u8>>>>,
        gate: tokio::sync::Notify,
    }

    #[derive(Debug)]
    struct Failed(ToolsErrorKind);

    impl Tools for Script {
        type Error = Failed;

        fn load(
            &self,
            tools: &[ToolName],
            toolkits: &[ToolkitName],
        ) -> impl Future<Output = Result<(Vec<Tool>, Vec<Toolkit>), Failed>> + Send {
            let toolkits = toolkits
                .iter()
                .filter(|name| name.as_ref() == "script:kit")
                .map(|name| Toolkit {
                    name: name.clone(),
                    tools: BTreeMap::from([("echo".into(), tool("script:echo"))]),
                })
                .collect();
            future::ready(Ok((
                tools.iter().map(|name| tool(name.as_ref())).collect(),
                toolkits,
            )))
        }

        fn execute(
            &self,
            context: &ToolContext,
            is_retry: bool,
            input: &JsonObject,
        ) -> impl Stream<Item = Result<ToolEvent, Failed>> + Send {
            stream::iter([Ok(ToolEvent::Detached(text("detached")))]).chain(stream::once(
                async move {
                    if let Some(until) = input.get("until").and_then(serde_json::Value::as_u64) {
                        return Ok(ToolEvent::Suspended(until.into()));
                    }
                    self.output(context, is_retry, input)
                        .await
                        .map(ToolEvent::Output)
                },
            ))
        }

        async fn interrupt(
            &self,
            context: &ToolContext,
            _: &JsonObject,
        ) -> Result<ToolOutput, Failed> {
            let access = PluginToolAccess::new(
                self.store.get().unwrap().clone(),
                context.agent_id,
                context.call_id.clone(),
                self.calls.get().unwrap().clone(),
            );
            let state = fleet_kit::CallState::get(&access).await.unwrap();
            self.interruptions.lock().unwrap().push(state);
            Ok(text("interrupted"))
        }

        fn unknown_tool_output(
            &self,
            _: AgentId,
            _: &ToolCall,
        ) -> impl Future<Output = Result<ToolOutput, Failed>> + Send {
            future::ready(Err(Failed(ToolsErrorKind::Other)))
        }
    }

    impl Script {
        async fn output(
            &self,
            context: &ToolContext,
            is_retry: bool,
            input: &JsonObject,
        ) -> Result<ToolOutput, Failed> {
            if let Some(checkpoint) = input.get("checkpoint").and_then(serde_json::Value::as_str) {
                let access = PluginToolAccess::new(
                    self.store.get().unwrap().clone(),
                    context.agent_id,
                    context.call_id.clone(),
                    self.calls.get().unwrap().clone(),
                );
                fleet_kit::CallState::checkpoint(&access, checkpoint.as_bytes())
                    .await
                    .unwrap();
            }
            let executions = {
                let mut executions = self.executions.lock().unwrap();
                executions.push((context.clone(), is_retry));
                executions.len()
            };
            let name = match &context.tool {
                ConfiguredTool::Tool(tool) => tool.name.as_ref(),
                ConfiguredTool::Toolkit(..) => "script:echo",
            };
            match name {
                "script:flaky" if executions == 1 => Err(Failed(ToolsErrorKind::Other)),
                "script:unsafe" if !is_retry => pending().await,
                "script:unsafe" => Ok(text("unsafe to retry")),
                "script:gate" => {
                    self.gate.notified().await;
                    Ok(text("opened"))
                }
                "script:nested" => Ok(self.nested(context, input).boxed().await),
                "script:message" => {
                    let store = self.store.get().unwrap();
                    let agent = context.agent_id;
                    let scope = self
                        .calls
                        .get()
                        .unwrap()
                        .scope(agent, context.call_id.clone());
                    assert_eq!(scope.call, "code".into());
                    assert!(!scope.keys.is_empty());
                    let task = input["task"].as_str().unwrap();
                    let status = store
                        .tool_call_access(agent, scope.call.clone())
                        .pending_task(task)
                        .await
                        .unwrap();
                    let access = store
                        .agent_access(agent)
                        .for_call(scope.call)
                        .nested(scope.keys);
                    let body = [ContentBlock::Text(input["text"].as_str().unwrap().into())];
                    let id = access
                        .send_task("message", task, status.as_ref(), &body)
                        .await
                        .unwrap();
                    if executions == 1 {
                        return Err(Failed(ToolsErrorKind::Other));
                    }
                    Ok(text(&u128::from(id).to_string()))
                }
                _ => Ok(text(input["text"].as_str().unwrap_or(name))),
            }
        }

        /// Calls `echo` and returns its output with the caller's scope and state.
        async fn nested(&self, context: &ToolContext, input: &JsonObject) -> ToolOutput {
            let calls = self.calls.get().unwrap();
            let access = PluginToolAccess::new(
                self.store.get().unwrap().clone(),
                context.agent_id,
                context.call_id.clone(),
                calls.clone(),
            );
            let mut output = access
                .call("echo", &ToolKey::Tool("echo".into()), input)
                .await
                .unwrap();
            let scope = calls.scope(context.agent_id, context.call_id.clone());
            let state = fleet_kit::CallState::get(&access).await.unwrap();
            output.structured_content = Some(json!({
                "call": scope.call.to_string(),
                "keys": scope.keys,
                "state": state.map(|state| String::from_utf8(state).unwrap()),
            }));
            output
        }

        /// Returns the tool, call ID and whether it was a retry of each execution.
        fn executions(&self) -> Vec<(String, ToolCallId, bool)> {
            self.executions
                .lock()
                .unwrap()
                .iter()
                .map(|(context, is_retry)| {
                    let name = match &context.tool {
                        ConfiguredTool::Tool(tool) => tool.name.to_string(),
                        ConfiguredTool::Toolkit(toolkit, alias) => {
                            format!("{}.{alias}", toolkit.name)
                        }
                    };
                    (name, context.call_id.clone(), *is_retry)
                })
                .collect()
        }
    }

    impl fmt::Display for Failed {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("failed")
        }
    }

    impl Error for Failed {}

    impl fleet_core::Error<ToolsErrorKind> for Failed {
        fn kind(&self) -> ToolsErrorKind {
            self.0
        }

        fn recovery(&self) -> Recovery {
            Recovery::At(5.into())
        }
    }

    fn tool(name: &str) -> Tool {
        Tool {
            name: name.into(),
            description: Some(name.into()),
            is_async: true,
            input_schema: JsonObject::new(),
            output_schema: None,
            extensions: JsonObject::new(),
        }
    }

    fn text(text: &str) -> ToolOutput {
        ToolOutput {
            content: vec![ContentBlock::Text(text.into())],
            structured_content: None,
            is_error: false,
        }
    }

    fn input(text: &str) -> JsonObject {
        JsonObject::from_iter([("text".into(), text.into())])
    }

    fn configured<N: for<'a> From<&'a str>>(name: &str) -> Configured<N> {
        Configured {
            name: name.into(),
            config: JsonObject::new(),
        }
    }

    /// Creates the role `assistant` and agent 1, whose response calls `drive`, and returns access
    /// within `drive`.
    ///
    /// The role's `mode` parameter sets the config of `echo`, and the agent sets it to `agent`.
    async fn access(script: &Arc<Script>, budget: u64) -> (Store, PluginToolAccess<Script>) {
        let store = Store::memory().unwrap();
        let calls = Arc::new(NestedCalls::new(budget));
        calls.bind(script);
        script.store.set(store.clone()).ok().unwrap();
        script.calls.set(calls.clone()).ok().unwrap();
        let role_tool = |name: &str, is_hidden| RoleTool {
            tool: configured(name),
            is_hidden,
        };
        let role = Role {
            name: "assistant".into(),
            parameters: BTreeMap::from([(
                "mode".into(),
                RoleParameter {
                    target: RoleParameterTarget::Tool("echo".into(), vec!["mode".into()]),
                    extensions: JsonObject::new(),
                },
            )]),
            model: configured("model"),
            tools: BTreeMap::from([
                ("echo".into(), role_tool("script:echo", false)),
                ("flaky".into(), role_tool("script:flaky", true)),
                ("gate".into(), role_tool("script:gate", true)),
                ("nested".into(), role_tool("script:nested", false)),
                ("unsafe".into(), role_tool("script:unsafe", true)),
            ]),
            toolkits: BTreeMap::from([(
                "kit".into(),
                RoleToolkit {
                    toolkit: configured("script:kit"),
                    is_hidden: true,
                },
            )]),
            system_prompt: String::new(),
            compaction: None,
            extensions: JsonObject::from_iter([("team".into(), "fleet".into())]),
        };
        store.put_role("role", &role, None).await.unwrap();
        let agent = Agent {
            id: 1.into(),
            role: Configured {
                name: "assistant".into(),
                config: JsonObject::from_iter([("mode".into(), "agent".into())]),
            },
            extensions: JsonObject::new(),
        };
        let message = Message {
            id: 1.into(),
            origin: MessageOrigin::Client,
            mode: MessageMode::Queue,
            content: vec![ContentBlock::Text("Hello".into())],
        };
        store
            .create_agent("create", &agent, Some(&message))
            .await
            .unwrap();
        store.consume_messages(agent.id, None, true).await.unwrap();
        let call = ToolCall {
            id: "drive".into(),
            tool: ToolKey::Tool("nested".into()),
            is_async: true,
            input: JsonObject::new(),
        };
        let response = ModelResponse {
            output: vec![ModelOutput::ToolCall(call)],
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
        let access = PluginToolAccess::new(store.clone(), agent.id, "drive".into(), calls);
        (store, access)
    }

    fn run(test: impl AsyncFnOnce()) {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(test());
    }

    fn code_mode(access: PluginToolAccess<Script>) -> fleet_wasm::WasmRegistry {
        use fleet_wasm::{Wasm, WasmCallState, WasmCapabilities, WasmRegistry, WasmToolAccess};

        let dir = std::path::PathBuf::from(std::env::var_os("FLEET_TEST_WASM").unwrap());
        let wasm = Wasm::new().unwrap();
        let module = std::fs::read(dir.join("fleet_plugin_codemode.wasm")).unwrap();
        let component = wasm.compile(&module).unwrap();
        let nested = move |agent, call| {
            PluginToolAccess::new(access.store.clone(), agent, call, access.calls.clone())
        };
        let provider = wasm
            .provider(
                &component,
                &JsonObject::new(),
                WasmCapabilities {
                    tool_access: Some(WasmToolAccess::new(nested.clone())),
                    call_state: Some(WasmCallState::new(nested)),
                    ..WasmCapabilities::default()
                },
            )
            .unwrap();
        let registry = WasmRegistry::new();
        registry.insert("code", provider).unwrap();
        registry
    }

    #[test]
    #[ignore = "requires FLEET_TEST_WASM containing fleet_plugin_codemode.wasm"]
    fn code_mode_retries_after_the_nested_send_commits() {
        use fleet_kit::{MessageRecord, Queries as _};
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let script = Arc::default();
                let (store, access) = access(&script, 1 << 20).await;
                let parent = 1.into();
                let mut role = store.role(&"assistant".into()).await.unwrap().unwrap();
                role.role.tools.insert(
                    "message".into(),
                    RoleTool {
                        tool: configured("script:message"),
                        is_hidden: true,
                    },
                );
                store
                    .put_role("message", &role.role, Some(role.version))
                    .await
                    .unwrap();
                let child = store
                    .agent_access(parent)
                    .for_call("drive".into())
                    .spawn_task(
                        "helper",
                        &configured("assistant"),
                        &JsonObject::new(),
                        &[ContentBlock::Text("start".into())],
                    )
                    .await
                    .unwrap();
                store
                    .suspend_tool_call(parent, &"drive".into(), u64::MAX.into())
                    .await
                    .unwrap();
                let code = "const a = await tools.message({task:'helper',text:'one'});\n\
                        const b = await tools.message({task:'helper',text:'two'}); return a !== b;";
                let input = JsonObject::from_iter([("code".into(), code.into())]);
                let response = ModelResponse {
                    output: vec![ModelOutput::ToolCall(ToolCall {
                        id: "code".into(),
                        tool: ToolKey::Tool("execute".into()),
                        is_async: false,
                        input: input.clone(),
                    })],
                    usage: ModelUsage {
                        input: 1,
                        output: 1,
                        cache_read: 0,
                        cache_write: 0,
                        context: 2,
                    },
                    provenance: ModelProvenance {
                        provider_id: "test".into(),
                        model_id: "test".into(),
                    },
                    continuation_token: None,
                };
                store
                    .append_model_response(parent, 1.into(), false, &response)
                    .await
                    .unwrap();
                let registry = code_mode(access);
                let context = ToolContext {
                    tool: ConfiguredTool::Tool(configured("code:execute")),
                    agent_id: parent,
                    call_id: "code".into(),
                    role_extensions: JsonObject::new(),
                };
                let attempt = async |retry| {
                    let mut events = pin!(registry.execute(&context, retry, &input));
                    events.next().await.unwrap()
                };
                attempt(false).await.unwrap_err();
                let event = attempt(true).await.unwrap();
                assert_eq!(event, ToolEvent::Output(text("true")));
                assert_eq!(script.executions().len(), 3);
                let result = ToolResult {
                    call_id: context.call_id,
                    output: text("true"),
                };
                store.append_tool_result(parent, &result).await.unwrap();
                assert_eq!(store.reconcile_agent_scopes().await.unwrap(), 1);
                let pending = store.messages(child, None).await.unwrap().value;
                let contents = pending
                    .into_iter()
                    .map(|record| {
                        let MessageRecord::Pending { message, .. } = record else {
                            panic!("expected pending")
                        };
                        message.content
                    })
                    .collect::<Vec<_>>();
                assert_eq!(contents, ["start", "one", "two"].map(|s| text(s).content));
            });
    }

    #[test]
    fn lists_hidden_tools_with_their_definitions() {
        run(async || {
            let script = Arc::default();
            let (_, access) = access(&script, 1024).await;

            let tools = access.list().await.unwrap();

            let listed = tools
                .iter()
                .map(|tool| {
                    let key = match &tool.key {
                        ToolKey::Tool(alias) => alias.to_string(),
                        ToolKey::Toolkit(toolkit, alias) => format!("{toolkit}.{alias}"),
                    };
                    (key, tool.definition.name.to_string(), tool.is_hidden)
                })
                .collect::<Vec<_>>();
            assert_eq!(
                listed,
                [
                    ("echo".into(), "script:echo".into(), false),
                    ("flaky".into(), "script:flaky".into(), true),
                    ("gate".into(), "script:gate".into(), true),
                    ("nested".into(), "script:nested".into(), false),
                    ("unsafe".into(), "script:unsafe".into(), true),
                    ("kit.echo".into(), "script:echo".into(), true),
                ]
            );
        });
    }

    #[test]
    fn calls_run_as_direct_calls_once_and_replay_their_outputs() {
        run(async || {
            let script = Arc::default();
            let (_, access) = access(&script, 1024).await;
            let echo = ToolKey::Tool("echo".into());
            let kit = ToolKey::Toolkit("kit".into(), "echo".into());

            let first = access.call("a", &echo, &input("one")).await.unwrap();
            let replayed = access.call("a", &echo, &input("one")).await.unwrap();
            let hidden = access.call("b", &kit, &input("two")).await.unwrap();
            let conflict = access.call("a", &echo, &input("two")).await.unwrap_err();
            let missing = access
                .call("c", &ToolKey::Tool("missing".into()), &input("three"))
                .await
                .unwrap_err();
            let missing_in_kit = access
                .call(
                    "c",
                    &ToolKey::Toolkit("kit".into(), "missing".into()),
                    &input(""),
                )
                .await
                .unwrap_err();

            assert_eq!((first, replayed), (text("one"), text("one")));
            assert_eq!(hidden, text("two"));
            assert_eq!(conflict.kind(), ToolAccessErrorKind::Conflict);
            assert_eq!(missing.kind(), ToolAccessErrorKind::ToolNotFound);
            assert_eq!(missing_in_kit.kind(), ToolAccessErrorKind::ToolNotFound);
            let executions = script.executions.lock().unwrap();
            let [(first, false), (hidden, false)] = executions.as_slice() else {
                panic!("unexpected executions: {executions:?}");
            };
            assert_eq!(first.call_id, "69d4dca8dc0418aa9b5d01baeb56e81c".into());
            assert_eq!(
                first.tool,
                ConfiguredTool::Tool(Configured {
                    name: "script:echo".into(),
                    config: JsonObject::from_iter([("mode".into(), "agent".into())]),
                })
            );
            assert_eq!(first.role_extensions["team"], "fleet");
            assert_eq!(
                hidden.tool,
                ConfiguredTool::Toolkit(configured("script:kit"), "echo".into())
            );
        });
    }

    #[test]
    fn failed_and_cancelled_calls_are_retried() {
        run(async || {
            let script = Arc::new(Script::default());
            let (_, access) = access(&script, 1024).await;
            let flaky = ToolKey::Tool("flaky".into());
            let unsafe_tool = ToolKey::Tool("unsafe".into());

            let failed = access.call("a", &flaky, &input("")).await.unwrap_err();
            access.checkpoint(b"", &[]).await.unwrap();
            let retried = access.call("a", &flaky, &input("")).await.unwrap();
            let started = async {
                while script.executions.lock().unwrap().len() < 3 {
                    tokio::task::yield_now().await;
                }
            };
            let empty = input("");
            let call = access.call("b", &unsafe_tool, &empty);
            let cancelled = matches!(
                future::select(pin!(call), pin!(started)).await,
                Either::Right(_)
            );
            let interrupted = access.call("b", &unsafe_tool, &input("")).await.unwrap();
            let replayed = access.call("b", &unsafe_tool, &input("")).await.unwrap();

            assert_eq!(failed.kind(), ToolAccessErrorKind::Other);
            assert_eq!(failed.recovery(), Recovery::At(5.into()));
            assert_eq!(retried, text(""));
            assert!(cancelled);
            assert!(script.interruptions.lock().unwrap().is_empty());
            assert_eq!(interrupted, text("unsafe to retry"));
            assert_eq!(replayed, interrupted);
            let a = nested_call_id(&"drive".into(), 0, "a");
            let b = nested_call_id(&"drive".into(), 1, "b");
            assert_eq!(
                script.executions(),
                [
                    ("script:flaky".into(), a.clone(), false),
                    ("script:flaky".into(), a, true),
                    ("script:unsafe".into(), b.clone(), false),
                    ("script:unsafe".into(), b, true),
                ]
            );
        });
    }

    #[test]
    fn interruption_reaches_unfinished_calls_with_their_own_checkpoints() {
        run(async || {
            let script = Arc::new(Script::default());
            let (store, access) = access(&script, 4096).await;
            access
                .call("a", &ToolKey::Tool("echo".into()), &input("done"))
                .await
                .unwrap();
            let started = async {
                while script.executions.lock().unwrap().len() < 2 {
                    tokio::task::yield_now().await;
                }
            };
            let gate = ToolKey::Tool("gate".into());
            let input = JsonObject::from_iter([("checkpoint".into(), "job".into())]);
            let call = access.call("b", &gate, &input);
            assert!(matches!(
                future::select(pin!(call), pin!(started)).await,
                Either::Right(_)
            ));
            store
                .interrupt_tool_calls("stop", 1.into(), &["drive".into()])
                .await
                .unwrap();
            access.interrupt().await.unwrap();
            assert_eq!(
                *script.interruptions.lock().unwrap(),
                [Some(b"job".to_vec())]
            );
        });
    }

    #[test]
    fn interruption_skips_nested_tools_removed_from_the_role() {
        run(async || {
            let script = Arc::default();
            let (store, access) = access(&script, 4096).await;
            access
                .records
                .start("a", &ToolKey::Tool("gate".into()), &input(""), 4096)
                .await
                .unwrap();
            let mut stored = store.role(&"assistant".into()).await.unwrap().unwrap();
            stored.role.tools.remove(&"gate".into());
            store
                .put_role("remove", &stored.role, Some(stored.version))
                .await
                .unwrap();
            store
                .interrupt_tool_calls("stop", 1.into(), &["drive".into()])
                .await
                .unwrap();

            access.interrupt().await.unwrap();

            assert!(script.interruptions.lock().unwrap().is_empty());
        });
    }

    #[test]
    fn calls_that_suspend_fail() {
        run(async || {
            let script = Arc::default();
            let (_, access) = access(&script, 1024).await;
            let until = JsonObject::from_iter([("until".into(), 1_000.into())]);

            let error = access
                .call("a", &ToolKey::Tool("echo".into()), &until)
                .await
                .unwrap_err();

            assert_eq!(error.kind(), ToolAccessErrorKind::Other);
            assert_eq!(error.recovery(), Recovery::Never);
            assert_eq!(
                error.to_string(),
                "tool echo suspended, which calls through tool access cannot do"
            );
        });
    }

    #[test]
    fn calls_with_a_key_run_one_at_a_time() {
        run(async || {
            let script = Arc::new(Script::default());
            let (_, access) = access(&script, 1024).await;
            let gate = ToolKey::Tool("gate".into());
            let empty = input("");
            let forget = async {
                while script.executions.lock().unwrap().is_empty() {
                    tokio::task::yield_now().await;
                }
                let error = access.checkpoint(b"", &["a".into()]).await.unwrap_err();
                script.gate.notify_one();
                error
            };

            let (first, second, forget) = future::join3(
                access.call("a", &gate, &empty),
                access.call("a", &gate, &empty),
                forget,
            )
            .await;
            assert!(access.calls.keys().is_empty());
            access
                .checkpoint(b"", &["a".into(), "a".into()])
                .await
                .unwrap();

            assert_eq!(
                (first.unwrap(), second.unwrap()),
                (text("opened"), text("opened"))
            );
            assert_eq!(forget.kind(), ToolAccessErrorKind::Conflict);
            assert_eq!(script.executions.lock().unwrap().len(), 1);
        });
    }

    #[test]
    fn calls_start_within_the_budget_and_close_with_the_driving_call() {
        run(async || {
            let script = Arc::default();
            let (store, access) = access(&script, 128).await;
            let echo = ToolKey::Tool("echo".into());

            access.call("a", &echo, &input("one")).await.unwrap();
            let exceeded = access.call("b", &echo, &input("two")).await.unwrap_err();
            let replayed = access.call("a", &echo, &input("one")).await.unwrap();
            access.checkpoint(b"state", &["a".into()]).await.unwrap();
            access.call("b", &echo, &input("two")).await.unwrap();
            let result = ToolResult {
                call_id: "drive".into(),
                output: text("done"),
            };
            store.append_tool_result(1.into(), &result).await.unwrap();
            let closed = [
                access.list().await.map(drop),
                access.call("a", &echo, &input("one")).await.map(drop),
                fleet_kit::CallState::get(&access).await.map(drop),
                access.checkpoint(b"", &[]).await,
            ];

            assert_eq!(exceeded.kind(), ToolAccessErrorKind::BudgetExceeded);
            assert_eq!(replayed, text("one"));
            for error in closed {
                assert_eq!(error.unwrap_err().kind(), ToolAccessErrorKind::ScopeClosed);
            }
        });
    }

    #[test]
    fn nested_calls_belong_to_the_outermost_driving_call() {
        run(async || {
            let script = Arc::new(Script::default());
            let (_, access) = access(&script, 1024 * 1024).await;
            let nested = ToolKey::Tool("nested".into());

            access.checkpoint(b"outer", &[]).await.unwrap();
            let first = access.call("a", &nested, &input("one")).await.unwrap();
            access.call("b", &nested, &input("two")).await.unwrap();
            let replayed = access.call("a", &nested, &input("one")).await.unwrap();
            access.checkpoint(b"outer", &["a".into()]).await.unwrap();
            let reused = access.call("a", &nested, &input("one")).await.unwrap();

            assert_eq!(replayed, first);
            assert_eq!(first.content, text("one").content);
            assert_eq!(
                first.structured_content.unwrap(),
                json!({
                    "call": "drive",
                    "keys": [[1, "a"]],
                    "state": null,
                })
            );
            assert_eq!(
                reused.structured_content.unwrap(),
                json!({
                    "call": "drive",
                    "keys": [[2, "a"]],
                    "state": null,
                })
            );
            let a = nested_call_id(&"drive".into(), 1, "a");
            let b = nested_call_id(&"drive".into(), 1, "b");
            let reused = nested_call_id(&"drive".into(), 2, "a");
            assert_eq!(
                script.executions(),
                [
                    ("script:nested".into(), a.clone(), false),
                    ("script:echo".into(), nested_call_id(&a, 0, "echo"), false),
                    ("script:nested".into(), b.clone(), false),
                    ("script:echo".into(), nested_call_id(&b, 0, "echo"), false),
                    ("script:nested".into(), reused.clone(), false),
                    (
                        "script:echo".into(),
                        nested_call_id(&reused, 0, "echo"),
                        false
                    ),
                ]
            );
        });
    }
}
