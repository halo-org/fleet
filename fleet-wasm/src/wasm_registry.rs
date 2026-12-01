use crate::{
    WasmCapabilities, WasmEnvironment, WasmError, WasmModels, WasmOrigins, WasmPrompts, WasmState,
    WasmTools, WasmWorkers, WasmWorkspaceResolvers, WasmWorkspaces,
    bindings::authentication::{
        AuthenticationProviderPre, exports::fleet::providers::authentication as auth,
    },
};
use core::future;
use fleet_core::{
    AgentId, Configured, ContentBlock, JsonObject, Model, ModelCompactionResponse, ModelContext,
    ModelContinuation, ModelInput, ModelName, ModelResponseChunk, Models, Prompt, PromptContext,
    PromptName, PromptResponse, Prompts, Tool, ToolCall, ToolContext, ToolKey, ToolName,
    ToolOutput, Toolkit, ToolkitName, Tools,
};
use fleet_kit::{
    Workspace, WorkspaceCommand, WorkspaceContext, WorkspaceName, WorkspaceOutput,
    WorkspaceResolution, WorkspaceResolvers, WorkspaceWrite, Workspaces,
};
use futures_util::{Stream, future::Either, stream};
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
#[derive(Clone, Default)]
pub struct WasmRegistry {
    providers: Arc<RwLock<BTreeMap<String, Arc<WasmProvider>>>>,
}

/// A configured WebAssembly provider.
///
/// A provider can export models, tools, prompts, workspaces or any combination of them.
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

impl WasmRegistry {
    /// Creates an empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a provider under a namespace, returning the provider it replaces.
    ///
    /// Namespaces contain ASCII letters, digits, hyphens or underscores. The replaced
    /// provider keeps its workers until it is shut down or dropped.
    ///
    /// # Errors
    ///
    /// Returns an error if the namespace is invalid.
    pub fn insert(
        &self,
        namespace: &str,
        provider: WasmProvider,
    ) -> Result<Option<WasmProvider>, WasmError> {
        if namespace.is_empty()
            || !namespace
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return Err(WasmError::invalid_namespace(namespace));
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
        let (namespace, name) = name.split_once(':')?;
        if name.is_empty() {
            return None;
        }

        Some((namespace, name, self.lookup(namespace)?))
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
            process: capabilities.process.into(),
            credentials: capabilities.credentials,
            agents: capabilities.agents,
            workspace_access: capabilities.workspace_access,
            tool_calls: capabilities.tool_calls,
            granted,
        };
        let blob_host = capabilities.blobs;
        let roles = capabilities.roles;
        let registry = capabilities.registry;
        let workers = worker
            .map(|instance| WasmWorkers::new(instance, environment.clone()))
            .transpose()?;

        let mut models = component
            .get_export_index(None, "fleet:providers/models@0.0.0")
            .map(|_| WasmModels::new(instance.clone(), environment.clone(), workers.clone()))
            .transpose()?;
        let mut tools = component
            .get_export_index(None, "fleet:providers/tools@0.0.0")
            .map(|_| WasmTools::new(instance.clone(), environment.clone(), workers.clone()))
            .transpose()?;
        if let Some(models) = &mut models {
            models.set_blobs(blob_host.clone());
        }
        if let Some(tools) = &mut tools {
            tools.set_blobs(blob_host);
            tools.set_roles(roles);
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
        names: &[ToolName],
        _toolkits: &[ToolkitName],
    ) -> Result<(Vec<Tool>, Vec<Toolkit>), Self::Error> {
        let providers = names
            .iter()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .filter_map(|name| self.provider(name.as_ref()))
            .collect::<Vec<_>>();
        let mut loaded = Vec::new();

        for (namespace, name, provider) in providers {
            if let Some(tools) = &provider.tools
                && let Some(mut tool) = tools.get(name).await?
            {
                tool.name = format!("{namespace}:{}", tool.name).into();
                loaded.push(tool);
            }
        }

        Ok((loaded, Vec::new()))
    }

    async fn execute(
        &self,
        context: &ToolContext,
        is_retry: bool,
        input: &JsonObject,
    ) -> Result<ToolOutput, Self::Error> {
        let tool = crate::convert::tool(context)?;

        if let Some((_, name, provider)) = self.provider(tool.name.as_ref())
            && let Some(tools) = &provider.tools
        {
            tools.execute(name, context, is_retry, input).await
        } else {
            Err(WasmError::tool_not_found(&tool.name))
        }
    }

    async fn interrupted_output(
        &self,
        context: &ToolContext,
        input: &JsonObject,
    ) -> Result<ToolOutput, Self::Error> {
        let tool = crate::convert::tool(context)?;

        if let Some((_, name, provider)) = self.provider(tool.name.as_ref())
            && let Some(tools) = &provider.tools
        {
            tools.interrupted_output(name, context, input).await
        } else {
            Err(WasmError::tool_not_found(&tool.name))
        }
    }

    fn unknown_tool_output(
        &self,
        _agent_id: AgentId,
        call: &ToolCall,
    ) -> impl Future<Output = Result<ToolOutput, Self::Error>> + Send {
        let text = match &call.tool {
            ToolKey::Tool(alias) => format!("Unknown tool: {alias}"),
            ToolKey::Toolkit(toolkit, alias) => {
                format!("Unknown tool: {alias} in toolkit {toolkit}")
            }
        };

        future::ready(Ok(ToolOutput {
            content: vec![ContentBlock::Text(text)],
            structured_content: None,
            is_error: true,
        }))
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

    async fn exec(
        &self,
        context: &WorkspaceContext,
        is_retry: bool,
        command: &WorkspaceCommand,
    ) -> Result<WorkspaceOutput, Self::Error> {
        if let Some((_, name, provider)) = self.provider(context.workspace.name.as_ref())
            && let Some(workspaces) = &provider.workspaces
        {
            workspaces.exec(name, context, is_retry, command).await
        } else {
            Err(WasmError::workspace_not_found(&context.workspace.name))
        }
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
