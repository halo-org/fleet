use crate::{
    WasmCapabilities, WasmEnvironment, WasmError, WasmModels, WasmOrigins, WasmPrompts, WasmState,
    WasmTools, WasmWorkers, WasmWorkspaceResolvers, WasmWorkspaces,
    bindings::authentication::{
        AuthenticationProviderPre, exports::fleet::providers::authentication as auth,
    },
    wasm_tool_list::{Reuse, ToolList},
};
use core::{fmt, future};
use fleet_core::{
    AgentId, Configured, ConfiguredTool, ContentBlock, JsonObject, Model, ModelCompactionResponse,
    ModelContext, ModelContinuation, ModelInput, ModelName, ModelResponseChunk, Models, Prompt,
    PromptContext, PromptName, PromptResponse, Prompts, Tool, ToolCall, ToolContext, ToolEvent,
    ToolKey, ToolName, ToolOutput, Toolkit, ToolkitName, Tools,
};
use fleet_kit::{
    Workspace, WorkspaceCommand, WorkspaceContext, WorkspaceName, WorkspaceProcess,
    WorkspaceResolution, WorkspaceResolvers, WorkspaceWrite, Workspaces,
};
use futures_util::{Stream, StreamExt as _, future::Either, stream};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, RwLock},
};
use wasmtime::component::{Component, InstancePre, Linker};

/// Named WebAssembly providers that can change while in use.
///
/// Names use `namespace:item`. Only the first colon separates the namespace. Clones share
/// providers. Each call uses the provider registered when it starts, so a call in flight
/// finishes on a provider that is replaced or removed.
///
/// # Tools
///
/// Tools and toolkits are looked up in the list each provider returns, and each [`Tool`] is named
/// with its namespace, such as `namespace:tool`, also when it is part of a toolkit. A provider's
/// list is reused for as long as the provider allows. A tool or toolkit missing from it is looked
/// for again at most once every 10 seconds. When listing fails, an earlier list is used for 10
/// seconds. Without one, loading fails as a whole. Concurrent needs share one call.
///
/// Executing a tool passes the provider the tool's definition from the latest list, listing only
/// when there is none. A tool called through a toolkit runs as the tool its alias names, with the
/// toolkit's config. A call to a toolkit or alias missing from the list gets the output for an
/// unknown tool.
#[derive(Clone, Default)]
pub struct WasmRegistry {
    providers: Arc<RwLock<BTreeMap<String, Arc<WasmProvider>>>>,
}

/// A configured WebAssembly provider.
///
/// A provider can export models, tools, prompts, workspaces or any combination of them. Clones
/// share the provider's tool list.
#[derive(Clone)]
pub struct WasmProvider {
    models: Option<WasmModels>,
    tools: Option<WasmTools>,
    prompts: Option<WasmPrompts>,
    workspaces: Option<WasmWorkspaces>,
    workspace_resolvers: Option<WasmWorkspaceResolvers>,
    authentication: Option<AuthenticationProviderPre<WasmState>>,
    environment: WasmEnvironment,
    workers: Option<WasmWorkers>,
}

/// The provider's tool that a tool call runs.
#[expect(
    clippy::large_enum_variant,
    reason = "a target only lives until its tool is called"
)]
enum Target {
    /// A tool of a provider and its definition from the provider's list.
    Tool {
        tools: WasmTools,
        name: String,
        definition: Option<Tool>,
    },
    /// No tool, with the output for an unknown tool.
    Unknown(ToolOutput),
}

impl WasmRegistry {
    /// Creates an empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Checks that a provider can be registered under a namespace.
    ///
    /// Namespaces contain ASCII letters, digits, hyphens or underscores.
    ///
    /// # Errors
    ///
    /// Returns an error if the namespace is invalid.
    pub fn check_namespace(namespace: &str) -> Result<(), WasmError> {
        if namespace.is_empty()
            || !namespace
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return Err(WasmError::invalid_namespace(namespace));
        }
        Ok(())
    }

    /// Registers a provider under a namespace, returning the provider it replaces.
    ///
    /// The replaced provider keeps its workers until it is shut down or dropped. The registered
    /// provider's tools are listed again when they are next needed.
    ///
    /// # Errors
    ///
    /// Returns an error if the namespace is invalid.
    pub fn insert(
        &self,
        namespace: &str,
        provider: WasmProvider,
    ) -> Result<Option<WasmProvider>, WasmError> {
        Self::check_namespace(namespace)?;

        if let Some(tools) = &provider.tools {
            tools.forget_list();
        }
        let replaced = self
            .providers
            .write()
            .expect("provider lock is not poisoned")
            .insert(namespace.into(), Arc::new(provider));
        Ok(replaced.map(Arc::unwrap_or_clone))
    }

    /// Removes and returns the provider registered under a namespace.
    #[must_use]
    pub fn remove(&self, namespace: &str) -> Option<WasmProvider> {
        let removed = self
            .providers
            .write()
            .expect("provider lock is not poisoned")
            .remove(namespace);
        removed.map(Arc::unwrap_or_clone)
    }

    /// Returns the provider registered under a namespace.
    #[must_use]
    pub fn get(&self, namespace: &str) -> Option<WasmProvider> {
        self.lookup(namespace).map(Arc::unwrap_or_clone)
    }

    /// Returns the tools and toolkits of the provider registered under a namespace.
    ///
    /// The provider's list is reused until it expires, as when loading tools. It is empty if the
    /// provider does not export tools. Returns `None` if no provider is registered under the
    /// namespace.
    ///
    /// # Errors
    ///
    /// Returns an error if the provider fails to list its tools and has no earlier list.
    pub async fn tool_list(&self, namespace: &str) -> Result<Option<Arc<ToolList>>, WasmError> {
        let Some(provider) = self.lookup(namespace) else {
            return Ok(None);
        };
        let Some(tools) = &provider.tools else {
            return Ok(Some(Arc::default()));
        };
        tools
            .list(Reuse::Fresh)
            .await
            .map(Some)
            .map_err(|source| WasmError::list_tools(namespace, source))
    }

    /// Drops the tool list of the provider registered under a namespace.
    ///
    /// The provider's tools are listed again when they are next needed.
    pub fn forget_tool_list(&self, namespace: &str) {
        if let Some(tools) = self
            .lookup(namespace)
            .and_then(|provider| provider.tools.clone())
        {
            tools.forget_list();
        }
    }

    /// Stops private workers and waits for their bounded cleanup.
    ///
    /// New worker connections are rejected after shutdown begins. Call before dropping
    /// the registry for graceful shutdown. Dropping all provider owners, including
    /// in-flight calls, aborts workers instead.
    pub async fn shutdown(&self) {
        let providers: Vec<_> = self
            .providers
            .read()
            .expect("provider lock is not poisoned")
            .values()
            .cloned()
            .collect();
        futures_util::future::join_all(providers.iter().map(|provider| provider.shutdown())).await;
    }

    fn provider<'a>(&self, name: &'a str) -> Option<(&'a str, &'a str, Arc<WasmProvider>)> {
        let (namespace, name) = split_name(name)?;
        Some((namespace, name, self.lookup(namespace)?))
    }

    /// Returns the provider's tool that a call runs with its definition.
    async fn target(&self, context: &ToolContext) -> Result<Target, WasmError> {
        match &context.tool {
            ConfiguredTool::Tool(tool) => {
                let Some((_, name, provider)) = self.provider(tool.name.as_ref()) else {
                    return Err(WasmError::tool_not_found(&tool.name));
                };
                let Some(tools) = provider.tools.clone() else {
                    return Err(WasmError::tool_not_found(&tool.name));
                };
                let definition = tools
                    .list(Reuse::Any)
                    .await
                    .ok()
                    .and_then(|list| list.tool(name).cloned());
                Ok(Target::Tool {
                    tools,
                    name: name.into(),
                    definition,
                })
            }
            ConfiguredTool::Toolkit(toolkit, alias) => {
                let unknown = || {
                    Target::Unknown(unknown_tool(format_args!(
                        "{alias} in toolkit {}",
                        toolkit.name,
                    )))
                };
                let Some((_, name, provider)) = self.provider(toolkit.name.as_ref()) else {
                    return Ok(unknown());
                };
                let Some(tools) = provider.tools.clone() else {
                    return Ok(unknown());
                };
                let list = tools
                    .list(Reuse::Any)
                    .await
                    .map_err(|source| WasmError::resolve_toolkit(&toolkit.name, source))?;
                let Some(definition) = list.toolkit(name).and_then(|toolkit| toolkit.get(alias))
                else {
                    return Ok(unknown());
                };
                Ok(Target::Tool {
                    tools,
                    name: definition.name.to_string(),
                    definition: Some(Tool::clone(definition)),
                })
            }
        }
    }

    fn lookup(&self, namespace: &str) -> Option<Arc<WasmProvider>> {
        self.providers
            .read()
            .expect("provider lock is not poisoned")
            .get(namespace)
            .cloned()
    }
}

impl WasmProvider {
    pub(crate) fn new(
        component: &Component,
        linker: &Linker<WasmState>,
        worker: Option<InstancePre<WasmState>>,
        config: &JsonObject,
        capabilities: WasmCapabilities,
    ) -> Result<Self, WasmError> {
        let instance = linker
            .instantiate_pre(component)
            .map_err(WasmError::runtime)?;
        let granted = capabilities.granted();
        let environment = WasmEnvironment {
            config: serde_json::to_string(config)?.into(),
            filesystem: capabilities.open_filesystem()?,
            origins: WasmOrigins::new(capabilities.http),
            websockets: capabilities.websockets.into(),
            process: capabilities.process.into(),
            credentials: capabilities.credentials,
            agents: capabilities.agents,
            workspace_access: capabilities.workspace_access,
            tool_calls: capabilities.tool_calls,
            tool_access: capabilities.tool_access,
            granted,
        };
        let blob_host = capabilities.blobs;
        let roles = capabilities.roles;
        let skills = capabilities.skills;
        let registry = capabilities.registry;
        let mut model_environment = environment.clone();
        model_environment.workspace_access = capabilities.workspace;
        let workers = worker
            .map(|instance| WasmWorkers::new(instance, model_environment.clone()))
            .transpose()?;

        let mut models = component
            .get_export_index(None, "fleet:providers/models@0.0.0")
            .map(|_| WasmModels::new(instance.clone(), model_environment, workers.clone()))
            .transpose()?;
        let mut tools = component
            .get_export_index(None, "fleet:providers/tools@0.0.0")
            .map(|_| WasmTools::new(instance.clone(), environment.clone(), workers.clone()))
            .transpose()?;
        if let Some(models) = &mut models {
            models.set_blobs(blob_host.clone());
        }
        if let Some(tools) = &mut tools {
            tools.set_call_state(capabilities.call_state);
            tools.set_blobs(blob_host);
            tools.set_databases(capabilities.databases);
            tools.set_roles(roles);
            tools.set_skills(skills);
            tools.set_registry(registry);
        }
        let prompts = component
            .get_export_index(None, "fleet:providers/prompts@0.0.0")
            .map(|_| WasmPrompts::new(instance.clone(), environment.clone(), workers.clone()))
            .transpose()?;
        let workspaces = component
            .get_export_index(None, "fleet:providers/workspaces@0.0.0")
            .map(|_| WasmWorkspaces::new(instance.clone(), environment.clone(), workers.clone()))
            .transpose()?;
        let workspace_resolvers = component
            .get_export_index(None, "fleet:providers/workspace-resolvers@0.0.0")
            .map(|_| {
                WasmWorkspaceResolvers::new(instance.clone(), environment.clone(), workers.clone())
            })
            .transpose()?;
        let authentication = component
            .get_export_index(None, "fleet:providers/authentication@0.0.0")
            .map(|_| AuthenticationProviderPre::new(instance).map_err(WasmError::runtime))
            .transpose()?;

        if models.is_none()
            && tools.is_none()
            && prompts.is_none()
            && workspaces.is_none()
            && workspace_resolvers.is_none()
        {
            return Err(WasmError::no_provider_interfaces());
        }

        Ok(Self {
            models,
            tools,
            prompts,
            workspaces,
            workspace_resolvers,
            authentication,
            environment,
            workers,
        })
    }

    /// Prepares a change to the provider config seen by future workspace launches.
    ///
    /// Calling the returned function publishes it to all clones. Existing children and
    /// other operations keep their config. The caller must verify that only launch
    /// behavior changes and that the existing capabilities and connections still apply.
    ///
    /// # Errors
    ///
    /// Returns an error if the provider has no workspaces or the config cannot be encoded.
    pub fn prepare_workspace_spawn_config(
        &self,
        config: &JsonObject,
    ) -> Result<impl FnOnce() + use<>, WasmError> {
        let workspaces = self
            .workspaces
            .as_ref()
            .ok_or_else(|| WasmError::provider("provider does not export workspaces".into()))?;
        Ok(workspaces.prepare_spawn_config(serde_json::to_string(config)?.into()))
    }

    /// Stops this provider's private workers and rejects new worker connections.
    ///
    /// Clones share the same workers. Ordinary provider calls remain single-use.
    pub async fn shutdown(&self) {
        if let Some(workers) = &self.workers {
            workers.shutdown().await;
        }
    }

    /// Returns the connections used by this provider.
    ///
    /// # Errors
    ///
    /// Returns an error if the provider fails to describe its connections.
    pub async fn connections(
        &self,
        host_id: &str,
    ) -> Result<Vec<fleet_kit::Connection>, WasmError> {
        let Some(instance) = &self.authentication else {
            return Ok(Vec::new());
        };
        let mut store = WasmState::new(self.environment.clone(), self.workers.clone())
            .into_store(instance.engine());
        let instance = instance
            .instantiate_async(&mut store)
            .await
            .map_err(WasmError::runtime)?;
        let connections = store
            .run_concurrent(async |accessor| {
                instance
                    .fleet_providers_authentication()
                    .call_connections(accessor, host_id.into())
                    .await
            })
            .await
            .flatten()
            .map_err(WasmError::runtime)?
            .map_err(|message| WasmError::runtime(wasmtime::Error::msg(message)))?;
        Ok(connections
            .into_iter()
            .map(|connection| fleet_kit::Connection {
                name: connection.name,
                title: connection.title,
                description: connection.description,
                manage_url: connection.manage_url,
                methods: connection
                    .methods
                    .into_iter()
                    .map(|method| fleet_kit::AuthenticationMethod {
                        name: method.name,
                        title: method.title,
                        kind: match method.kind {
                            auth::AuthenticationKind::ApiKey => {
                                fleet_kit::AuthenticationKind::ApiKey
                            }
                            auth::AuthenticationKind::Oauth(config) => {
                                fleet_kit::AuthenticationKind::OAuth(Box::new(
                                    fleet_kit::OAuthConfig {
                                        server: match config.server {
                                            auth::OauthServer::Endpoints(endpoints) => {
                                                fleet_kit::OAuthServer::Endpoints(
                                                    fleet_kit::OAuthEndpoints {
                                                        authorization_url: endpoints
                                                            .authorization_url,
                                                        token_url: endpoints.token_url,
                                                        resource: endpoints.resource,
                                                        issuer: endpoints.issuer,
                                                    },
                                                )
                                            }
                                            auth::OauthServer::Resource(resource) => {
                                                fleet_kit::OAuthServer::Resource(resource)
                                            }
                                        },
                                        client: match config.client {
                                            auth::OauthClient::Registered(client) => {
                                                fleet_kit::OAuthClient::Registered(
                                                    fleet_kit::OAuthRegisteredClient {
                                                        client_id: client.client_id,
                                                        redirect_uri: client.redirect_uri,
                                                        registration: client.registration.map(
                                                            |registration| {
                                                                fleet_kit::OAuthRegistration {
                                                                    client_id_parameter:
                                                                        registration
                                                                            .client_id_parameter,
                                                                    parameters: registration
                                                                        .parameters,
                                                                }
                                                            },
                                                        ),
                                                    },
                                                )
                                            }
                                            auth::OauthClient::Automatic => {
                                                fleet_kit::OAuthClient::Automatic
                                            }
                                        },
                                        scopes: config.scopes,
                                        parameters: config.parameters,
                                        required_scopes: config.required_scopes,
                                    },
                                ))
                            }
                        },
                    })
                    .collect(),
            })
            .collect())
    }
}

impl Models for WasmRegistry {
    type Error = WasmError;

    async fn get(&self, name: &ModelName) -> Result<Option<Model>, Self::Error> {
        if let Some((namespace, name, provider)) = self.provider(name.as_ref())
            && let Some(models) = &provider.models
        {
            let mut model = models.get(name).await?;
            if let Some(model) = &mut model {
                model.name = format!("{namespace}:{}", model.name).into();
            }
            Ok(model)
        } else {
            Ok(None)
        }
    }

    fn generate(
        &self,
        context: &ModelContext,
        continuation: Option<&ModelContinuation>,
        input: &[ModelInput],
    ) -> impl Stream<Item = Result<ModelResponseChunk, Self::Error>> + Send {
        if let Some((_, name, provider)) = self.provider(context.model.name.as_ref())
            && let Some(models) = &provider.models
        {
            Either::Left(models.generate(name, context, continuation, input))
        } else {
            Either::Right(stream::once(future::ready(Err(
                WasmError::model_not_found(&context.model.name),
            ))))
        }
    }

    async fn compact(
        &self,
        context: &ModelContext,
        continuation: Option<&ModelContinuation>,
        input: &[ModelInput],
        instructions: Option<&str>,
    ) -> Result<ModelCompactionResponse, Self::Error> {
        if let Some((_, name, provider)) = self.provider(context.model.name.as_ref())
            && let Some(models) = &provider.models
        {
            models
                .compact(name, context, continuation, input, instructions)
                .await
        } else {
            Err(WasmError::model_not_found(&context.model.name))
        }
    }
}

impl Tools for WasmRegistry {
    type Error = WasmError;

    async fn load(
        &self,
        tools: &[ToolName],
        toolkits: &[ToolkitName],
    ) -> Result<(Vec<Tool>, Vec<Toolkit>), Self::Error> {
        let mut names = BTreeMap::<_, (BTreeSet<_>, BTreeSet<_>)>::new();
        for (namespace, name) in tools.iter().filter_map(|name| split_name(name.as_ref())) {
            names.entry(namespace).or_default().0.insert(name);
        }
        for (namespace, name) in toolkits.iter().filter_map(|name| split_name(name.as_ref())) {
            names.entry(namespace).or_default().1.insert(name);
        }
        let providers = {
            let providers = self
                .providers
                .read()
                .expect("provider lock is not poisoned");
            names
                .into_iter()
                .filter_map(|(namespace, names)| {
                    Some((namespace, providers.get(namespace)?.tools.clone()?, names))
                })
                .collect::<Vec<_>>()
        };
        let lists = futures_util::future::join_all(providers.into_iter().map(
            async |(namespace, tools, (tool_names, toolkit_names))| {
                let list = tool_list(&tools, &tool_names, &toolkit_names)
                    .await
                    .map_err(|source| WasmError::list_tools(namespace, source))?;
                Ok((namespace, list, tool_names, toolkit_names))
            },
        ))
        .await
        .into_iter()
        .collect::<Result<Vec<_>, WasmError>>()?;

        let mut loaded = (Vec::new(), Vec::new());
        for (namespace, list, tool_names, toolkit_names) in lists {
            loaded.0.extend(
                tool_names
                    .into_iter()
                    .filter_map(|name| list.tool(name))
                    .map(|tool| named(namespace, tool)),
            );
            loaded
                .1
                .extend(toolkit_names.into_iter().filter_map(|name| {
                    Some(Toolkit {
                        name: format!("{namespace}:{name}").into(),
                        tools: list
                            .toolkit(name)?
                            .iter()
                            .map(|(alias, tool)| (alias.clone(), named(namespace, tool)))
                            .collect(),
                    })
                }));
        }
        Ok(loaded)
    }

    fn execute(
        &self,
        context: &ToolContext,
        is_retry: bool,
        input: &JsonObject,
    ) -> impl Stream<Item = Result<ToolEvent, Self::Error>> + Send {
        stream::once(self.target(context)).flat_map(move |target| match target {
            Ok(Target::Tool {
                tools,
                name,
                definition,
            }) => Either::Left(tools.execute(&name, definition.as_ref(), context, is_retry, input)),
            Ok(Target::Unknown(output)) => {
                Either::Right(stream::iter([Ok(ToolEvent::Output(output))]))
            }
            Err(error) => Either::Right(stream::iter([Err(error)])),
        })
    }

    async fn interrupt(
        &self,
        context: &ToolContext,
        input: &JsonObject,
    ) -> Result<ToolOutput, Self::Error> {
        let target = self.target(context).await?;
        match target {
            Target::Tool {
                tools,
                name,
                definition,
            } => {
                tools
                    .interrupt(&name, definition.as_ref(), context, input)
                    .await
            }
            Target::Unknown(output) => Ok(output),
        }
    }

    fn unknown_tool_output(
        &self,
        _agent_id: AgentId,
        call: &ToolCall,
    ) -> impl Future<Output = Result<ToolOutput, Self::Error>> + Send {
        let output = match &call.tool {
            ToolKey::Tool(alias) => unknown_tool(alias),
            ToolKey::Toolkit(toolkit, alias) => {
                unknown_tool(format_args!("{alias} in toolkit {toolkit}"))
            }
        };

        future::ready(Ok(output))
    }
}

impl Prompts for WasmRegistry {
    type Error = WasmError;

    async fn get(&self, name: &PromptName) -> Result<Option<Prompt>, Self::Error> {
        if let Some((namespace, name, provider)) = self.provider(name.as_ref())
            && let Some(prompts) = &provider.prompts
        {
            let mut prompt = prompts.get(name).await?;
            if let Some(prompt) = &mut prompt {
                prompt.name = format!("{namespace}:{}", prompt.name).into();
            }
            Ok(prompt)
        } else {
            Ok(None)
        }
    }

    async fn render(
        &self,
        context: &PromptContext,
        input: &JsonObject,
    ) -> Result<PromptResponse, Self::Error> {
        if let Some((_, name, provider)) = self.provider(context.prompt.name.as_ref())
            && let Some(prompts) = &provider.prompts
        {
            prompts.render(name, context, input).await
        } else {
            Err(WasmError::prompt_not_found(&context.prompt.name))
        }
    }
}

impl WorkspaceResolvers for WasmRegistry {
    type Error = WasmError;

    async fn get(&self, name: &WorkspaceName) -> Result<Option<Workspace>, WasmError> {
        if let Some((namespace, name, provider)) = self.provider(name.as_ref())
            && let Some(resolvers) = &provider.workspace_resolvers
        {
            let mut workspace = resolvers.get(name).await?;
            if let Some(workspace) = &mut workspace {
                workspace.name = format!("{namespace}:{}", workspace.name).into();
            }
            Ok(workspace)
        } else {
            Ok(None)
        }
    }

    async fn resolve(
        &self,
        subject: AgentId,
        workspace: &Configured<WorkspaceName>,
    ) -> Result<WorkspaceResolution, WasmError> {
        if let Some((_, name, provider)) = self.provider(workspace.name.as_ref())
            && let Some(resolvers) = &provider.workspace_resolvers
        {
            resolvers.resolve(name, subject, workspace).await
        } else {
            Err(WasmError::workspace_not_found(&workspace.name))
        }
    }
}

impl Workspaces for WasmRegistry {
    type Error = WasmError;

    async fn get(&self, name: &WorkspaceName) -> Result<Option<Workspace>, Self::Error> {
        if let Some((namespace, name, provider)) = self.provider(name.as_ref())
            && let Some(workspaces) = &provider.workspaces
        {
            let mut workspace = workspaces.get(name).await?;
            if let Some(workspace) = &mut workspace {
                workspace.name = format!("{namespace}:{}", workspace.name).into();
            }
            Ok(workspace)
        } else {
            Ok(None)
        }
    }

    async fn open(&self, context: &WorkspaceContext) -> Result<(), Self::Error> {
        if let Some((_, name, provider)) = self.provider(context.workspace.name.as_ref())
            && let Some(workspaces) = &provider.workspaces
        {
            workspaces.open(name, context).await
        } else {
            Err(WasmError::workspace_not_found(&context.workspace.name))
        }
    }

    async fn release(&self, context: &WorkspaceContext) -> Result<(), Self::Error> {
        if let Some((_, name, provider)) = self.provider(context.workspace.name.as_ref())
            && let Some(workspaces) = &provider.workspaces
        {
            workspaces.release(name, context).await
        } else {
            Err(WasmError::workspace_not_found(&context.workspace.name))
        }
    }

    async fn read(
        &self,
        context: &WorkspaceContext,
        path: &str,
        limit: u64,
    ) -> Result<Vec<u8>, Self::Error> {
        if let Some((_, name, provider)) = self.provider(context.workspace.name.as_ref())
            && let Some(workspaces) = &provider.workspaces
        {
            workspaces.read(name, context, path, limit).await
        } else {
            Err(WasmError::workspace_not_found(&context.workspace.name))
        }
    }

    async fn write(
        &self,
        context: &WorkspaceContext,
        file: &WorkspaceWrite,
    ) -> Result<(), Self::Error> {
        if let Some((_, name, provider)) = self.provider(context.workspace.name.as_ref())
            && let Some(workspaces) = &provider.workspaces
        {
            workspaces.write(name, context, file).await
        } else {
            Err(WasmError::workspace_not_found(&context.workspace.name))
        }
    }

    async fn spawn(
        &self,
        context: &WorkspaceContext,
        is_retry: bool,
        command: &WorkspaceCommand,
    ) -> Result<Box<dyn WorkspaceProcess>, Self::Error> {
        if let Some((_, name, provider)) = self.provider(context.workspace.name.as_ref())
            && let Some(workspaces) = &provider.workspaces
        {
            workspaces.spawn(name, context, is_retry, command).await
        } else {
            Err(WasmError::workspace_not_found(&context.workspace.name))
        }
    }

    async fn cancel(&self, context: &WorkspaceContext, id: &str) -> Result<(), Self::Error> {
        if let Some((_, name, provider)) = self.provider(context.workspace.name.as_ref())
            && let Some(workspaces) = &provider.workspaces
        {
            workspaces.cancel(name, context, id).await
        } else {
            Err(WasmError::workspace_not_found(&context.workspace.name))
        }
    }
}

/// Splits a name into its namespace and item.
fn split_name(name: &str) -> Option<(&str, &str)> {
    name.split_once(':').filter(|(_, item)| !item.is_empty())
}

/// Returns a provider's list to look tools and toolkits up in.
///
/// A name missing from the list makes the provider list its tools again, unless it did so
/// recently.
async fn tool_list(
    tools: &WasmTools,
    tool_names: &BTreeSet<&str>,
    toolkit_names: &BTreeSet<&str>,
) -> Result<Arc<ToolList>, Arc<WasmError>> {
    let list = tools.list(Reuse::Fresh).await?;
    if tool_names.iter().any(|name| list.tool(name).is_none())
        || toolkit_names
            .iter()
            .any(|name| list.toolkit(name).is_none())
    {
        return tools.list(Reuse::Recent).await;
    }
    Ok(list)
}

/// Returns a listed tool named with its provider's namespace.
fn named(namespace: &str, tool: &Tool) -> Tool {
    Tool {
        name: format!("{namespace}:{}", tool.name).into(),
        ..tool.clone()
    }
}

fn unknown_tool(tool: impl fmt::Display) -> ToolOutput {
    ToolOutput {
        content: vec![ContentBlock::Text(format!("Unknown tool: {tool}"))],
        structured_content: None,
        is_error: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fleet_core::{Configured, Error as _};
    use fleet_kit::WorkspacesErrorKind;
    use futures_util::FutureExt as _;

    fn provider(config: &str) -> WasmProvider {
        WasmProvider {
            models: None,
            tools: None,
            prompts: None,
            workspaces: None,
            workspace_resolvers: None,
            authentication: None,
            environment: WasmEnvironment {
                config: config.into(),
                ..WasmEnvironment::default()
            },
            workers: None,
        }
    }

    #[test]
    fn insert_rejects_invalid_namespaces() {
        let registry = WasmRegistry::new();
        for namespace in ["", "a:b", "a b", "a/b"] {
            let error = registry.insert(namespace, provider("")).err().unwrap();
            assert_eq!(
                error.to_string(),
                format!("invalid provider namespace \"{namespace}\"")
            );
        }
        assert!(registry.providers.read().unwrap().is_empty());
    }

    #[test]
    fn clones_share_replaced_and_removed_providers() {
        let registry = WasmRegistry::new();
        let clone = registry.clone();

        let replaced = registry.insert("example", provider("first")).unwrap();
        assert!(replaced.is_none());
        let replaced = clone
            .insert("example", provider("second"))
            .unwrap()
            .unwrap();
        assert_eq!(&*replaced.environment.config, "first");
        let current = registry.get("example").unwrap();
        assert_eq!(&*current.environment.config, "second");

        let removed = registry.remove("example").unwrap();
        assert_eq!(&*removed.environment.config, "second");
        assert!(clone.get("example").is_none());
        assert!(clone.remove("example").is_none());
    }

    #[test]
    fn provider_routes_by_first_colon() {
        let registry = WasmRegistry::new();
        registry.insert("example", provider("example")).unwrap();
        registry.insert("other", provider("other")).unwrap();

        let (namespace, name, provider) = registry.provider("example:server:tool").unwrap();
        assert_eq!(namespace, "example");
        assert_eq!(name, "server:tool");
        assert_eq!(&*provider.environment.config, "example");

        for name in ["example", "example:", "missing:tool", ":tool"] {
            assert!(registry.provider(name).is_none());
        }
    }

    #[test]
    fn get_returns_none_for_missing_providers_and_interfaces() {
        let registry = WasmRegistry::new();
        registry.insert("example", provider("")).unwrap();

        for name in ["example:item", "missing:item", "item"] {
            let model = Models::get(&registry, &name.into())
                .now_or_never()
                .unwrap()
                .unwrap();
            assert_eq!(model, None);

            let (tools, toolkits) = Tools::load(&registry, &[name.into()], &[name.into()])
                .now_or_never()
                .unwrap()
                .unwrap();
            assert_eq!(tools, []);
            assert_eq!(toolkits, []);

            let prompt = Prompts::get(&registry, &name.into())
                .now_or_never()
                .unwrap()
                .unwrap();
            assert_eq!(prompt, None);

            let workspace = Workspaces::get(&registry, &name.into())
                .now_or_never()
                .unwrap()
                .unwrap();
            assert_eq!(workspace, None);
        }
    }

    #[test]
    fn open_reports_missing_workspaces() {
        let registry = WasmRegistry::new();
        registry.insert("example", provider("")).unwrap();

        for name in ["example:item", "missing:item", "item"] {
            let context = WorkspaceContext {
                workspace: Configured {
                    name: name.into(),
                    config: JsonObject::new(),
                },
                agent_id: 1.into(),
                id: 1.into(),
            };

            let error = registry.open(&context).now_or_never().unwrap().unwrap_err();
            let kind: WorkspacesErrorKind = error.kind();

            assert_eq!(kind, WorkspacesErrorKind::NotFound);
            assert_eq!(error.to_string(), format!("workspace {name} was not found"));
        }
    }
}
