//! Role-driven and private workspaces with bound directory views.

use core::{error::Error, fmt};
use fleet_core::{Agent, AgentId, Configured, RoleInstance, RoleName, Roles};
use fleet_kit::{
    Agents, BoundWorkspace, CallState, Extension as _, InvocationState, RoleWorkspace,
    WorkspaceAccess, WorkspaceCommand, WorkspaceContext, WorkspaceId, WorkspaceName,
    WorkspaceOutput, WorkspaceResolvers, WorkspaceSource, WorkspaceTarget, WorkspaceWrite,
    Workspaces, WorkspacesErrorKind,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, OnceLock},
};

/// Workspace access for one acting agent.
pub struct AgentWorkspaces<A, R, W> {
    agent: AgentId,
    agents: A,
    roles: R,
    workspaces: Arc<W>,
}

impl<A: Clone, R: Clone, W> Clone for AgentWorkspaces<A, R, W> {
    fn clone(&self) -> Self {
        Self {
            agent: self.agent,
            agents: self.agents.clone(),
            roles: self.roles.clone(),
            workspaces: self.workspaces.clone(),
        }
    }
}

/// A view into an authorized backend snapshot.
pub struct Binding<W> {
    workspaces: Arc<W>,
    context: WorkspaceContext,
    directory: Option<String>,
}

/// Access to a single private target on an approved concrete backend.
pub struct ProviderWorkspace<W> {
    workspaces: Arc<W>,
    context: WorkspaceContext,
}

struct Invocation<A, R, W, S> {
    access: AgentWorkspaces<A, R, W>,
    state: S,
    executing: bool,
    consumer: String,
    publications: BTreeMap<String, String>,
    receipt: OnceLock<Vec<u8>>,
}

/// A workspace resolution or access error.
#[derive(Debug)]
pub struct WorkspaceError {
    kind: WorkspacesErrorKind,
    message: &'static str,
    source: Option<Box<dyn Error + Send>>,
}

impl<A, R, W> AgentWorkspaces<A, R, W> {
    /// Uses the supplied, already authorized agent and workspace providers.
    pub fn new(agent: AgentId, agents: A, roles: R, workspaces: W) -> Self {
        Self {
            agent,
            agents,
            roles,
            workspaces: Arc::new(workspaces),
        }
    }

    /// Associates the first open with subsequent checkpoints. The host supplies the calling
    /// tool's identity and the publication identities of the exact backend snapshot in use.
    pub fn invocation<S: InvocationState + Sync>(
        self,
        state: S,
        executing: bool,
        consumer: String,
        publications: BTreeMap<String, String>,
    ) -> impl WorkspaceAccess<Error = WorkspaceError, Binding = Binding<W>> + CallState<Error = S::Error>
    where
        A: Agents + Sync,
        R: Roles<Error: Send> + Sync,
        W: Workspaces<Error: Send> + WorkspaceResolvers<Error: Send> + Send + Sync,
    {
        Invocation {
            access: self,
            state,
            executing,
            consumer,
            publications,
            receipt: OnceLock::new(),
        }
    }
}

impl<A, R, W> AgentWorkspaces<A, R, W>
where
    A: Agents + Sync,
    R: Roles<Error: Send> + Sync,
    W: WorkspaceResolvers<Error: Send> + Sync,
{
    /// Resolves the environment the agent owns under its current role, without opening it.
    ///
    /// The agent owns the environment of a provider workspace configured without an ID. Returns
    /// `None` when the role configures no workspace, a shared ID or a resolver, such as one
    /// selecting a parent's workspace.
    ///
    /// # Errors
    ///
    /// Returns an error when the role or its workspace cannot be loaded.
    pub async fn owned_environment(&self) -> Result<Option<WorkspaceContext>, WorkspaceError> {
        let agent = self.agent(self.agent).await?;
        self.role_environment(&agent.role).await
    }

    /// Resolves the environment the agent owns under a role, such as one it had before deletion.
    ///
    /// # Errors
    ///
    /// Returns an error when the role or its workspace cannot be loaded.
    pub async fn role_environment(
        &self,
        role: &Configured<RoleName>,
    ) -> Result<Option<WorkspaceContext>, WorkspaceError> {
        let Some(workspace) = self.role_workspace(role).await? else {
            return Ok(None);
        };
        if workspace.id.is_some() {
            return Ok(None);
        }
        let selection = Configured {
            name: workspace.name,
            config: workspace.config,
        };
        let resolver = WorkspaceResolvers::get(&*self.workspaces, &selection.name)
            .await
            .map_err(|source| provider_error("could not look up workspace resolver", source))?;
        Ok(resolver
            .is_none()
            .then(|| WorkspaceContext::agent(selection, u128::from(self.agent).into(), self.agent)))
    }

    async fn agent(&self, subject: AgentId) -> Result<Agent, WorkspaceError> {
        self.agents
            .get(subject)
            .await
            .map_err(|source| failure("could not read workspace agent", source))
    }

    async fn workspace(&self, subject: AgentId) -> Result<Option<RoleWorkspace>, WorkspaceError> {
        let agent = self.agent(subject).await?;
        self.role_workspace(&agent.role).await
    }

    async fn role_workspace(
        &self,
        role: &Configured<RoleName>,
    ) -> Result<Option<RoleWorkspace>, WorkspaceError> {
        let definition = self
            .roles
            .get(&role.name)
            .await
            .map_err(|source| failure("could not load workspace role", source))?
            .ok_or_else(|| invalid("workspace role does not exist"))?;
        let extensions = RoleInstance::new(&definition, &role.config)
            .extensions()
            .map_err(|source| failure("could not configure workspace role", source))?;
        RoleWorkspace::get(&extensions)
            .map_err(|source| failure("could not read role workspace", source))
    }
}

impl<A, R, W> WorkspaceAccess for AgentWorkspaces<A, R, W>
where
    A: Agents + Sync,
    R: Roles<Error: Send> + Sync,
    W: Workspaces<Error: Send> + WorkspaceResolvers<Error: Send> + Send + Sync,
{
    type Error = WorkspaceError;
    type Binding = Binding<W>;

    async fn open(&self) -> Result<Self::Binding, WorkspaceError> {
        let mut subject = self.agent;
        let mut visited = BTreeSet::new();
        let mut directories = Vec::new();
        let context = loop {
            if !visited.insert(subject) {
                return Err(invalid("workspace references contain a cycle"));
            }
            let workspace = self
                .workspace(subject)
                .await?
                .ok_or_else(|| invalid("no workspace is configured in the role"))?;
            let selection = Configured {
                name: workspace.name,
                config: workspace.config,
            };
            let resolver = WorkspaceResolvers::get(&*self.workspaces, &selection.name)
                .await
                .map_err(|source| provider_error("could not look up workspace resolver", source))?;
            if resolver.is_none() {
                break WorkspaceContext::agent(
                    selection,
                    workspace.id.unwrap_or_else(|| u128::from(subject).into()),
                    self.agent,
                );
            }
            if workspace.id.is_some() {
                return Err(invalid(
                    "a workspace resolver selects its own environment ID",
                ));
            }
            let resolution = self
                .workspaces
                .resolve(subject, &selection)
                .await
                .map_err(|source| provider_error("could not resolve workspace", source))?;
            directory(resolution.directory.as_deref())?;
            if let Some(directory) = resolution
                .directory
                .filter(|directory| !directory.is_empty())
            {
                directories.push(directory);
            }
            match resolution.source {
                WorkspaceSource::Agent(agent) => subject = agent,
                WorkspaceSource::Environment(workspace, id) => {
                    break WorkspaceContext::agent(workspace, id, self.agent);
                }
            }
        };
        let directory = if directories.is_empty() {
            None
        } else {
            Some(directories.into_iter().rev().collect::<Vec<_>>().join("/"))
        };
        Binding::open(self.workspaces.clone(), context, directory).await
    }
}

impl<A: Sync, R: Sync, W: Send + Sync, S: InvocationState + Sync> CallState
    for Invocation<A, R, W, S>
{
    type Error = S::Error;

    async fn get(&self) -> Result<Option<Vec<u8>>, S::Error> {
        Ok(self.state.load().await?.map(|saved| saved.state))
    }

    async fn checkpoint(&self, state: &[u8]) -> Result<(), S::Error> {
        let metadata = self.receipt.get().map_or(&[][..], Vec::as_slice);
        self.state.save(state, metadata).await
    }
}

impl<A, R, W, S> Invocation<A, R, W, S> {
    fn publication(&self, name: &WorkspaceName) -> Result<&str, WorkspaceError> {
        let namespace = name
            .as_ref()
            .split_once(':')
            .map_or_else(|| name.as_ref(), |(namespace, _)| namespace);
        self.publications
            .get(namespace)
            .map(String::as_str)
            .ok_or_else(|| unavailable("workspace publication is unavailable"))
    }

    fn restore(&self, bytes: &[u8]) -> Result<Binding<W>, WorkspaceError> {
        let (consumer, publication, name, config, id, directory): (String, String, _, _, _, _) =
            serde_json::from_slice(bytes)
                .map_err(|source| failure("invalid host workspace receipt", source))?;
        if consumer != self.consumer || publication != self.publication(&name)? {
            return Err(unavailable("workspace or tool publication changed"));
        }
        Ok(Binding {
            workspaces: self.access.workspaces.clone(),
            context: WorkspaceContext::agent(Configured { name, config }, id, self.access.agent),
            directory,
        })
    }
}

impl<A, R, W, S> WorkspaceAccess for Invocation<A, R, W, S>
where
    A: Agents + Sync,
    R: Roles<Error: Send> + Sync,
    W: Workspaces<Error: Send> + WorkspaceResolvers<Error: Send> + Send + Sync,
    S: InvocationState + Sync,
{
    type Error = WorkspaceError;
    type Binding = Binding<W>;

    async fn open(&self) -> Result<Self::Binding, WorkspaceError> {
        if let Some(receipt) = self.receipt.get() {
            return self.restore(receipt);
        }
        if let Some(saved) = self
            .state
            .load()
            .await
            .map_err(|source| failure("could not read workspace checkpoint", source))?
        {
            if saved.metadata.is_empty() {
                return Err(unavailable("no workspace receipt in this checkpoint"));
            }
            return self.restore(self.receipt.get_or_init(|| saved.metadata));
        }
        if !self.executing {
            return Err(unavailable("no workspace checkpoint to interrupt"));
        }
        let binding = self.access.open().await?;
        let WorkspaceTarget::Workspace(id) = binding.context.target else {
            return Err(invalid("only agent workspaces can be checkpointed"));
        };
        let workspace = &binding.context.workspace;
        let publication = self.publication(&workspace.name)?;
        let bytes = serde_json::to_vec(&(
            &self.consumer,
            publication,
            &workspace.name,
            &workspace.config,
            id,
            &binding.directory,
        ))
        .map_err(|source| failure("could not encode workspace receipt", source))?;
        if self.receipt.set(bytes).is_err() {
            return self.restore(self.receipt.get().expect("another open won"));
        }
        Ok(binding)
    }
}

impl<W> ProviderWorkspace<W> {
    /// The host must verify ownership, backend isolation and scope before granting access.
    pub fn new(workspaces: W, name: WorkspaceName, id: WorkspaceId, provider: String) -> Self {
        Self {
            workspaces: Arc::new(workspaces),
            context: WorkspaceContext::private(name, id, provider),
        }
    }
}

impl<W: Workspaces<Error: Send> + Send + Sync> WorkspaceAccess for ProviderWorkspace<W> {
    type Error = WorkspaceError;
    type Binding = Binding<W>;

    async fn open(&self) -> Result<Self::Binding, WorkspaceError> {
        Binding::open(self.workspaces.clone(), self.context.clone(), None).await
    }
}

impl<W: Workspaces<Error: Send> + Send + Sync> Binding<W> {
    async fn open(
        workspaces: Arc<W>,
        context: WorkspaceContext,
        directory: Option<String>,
    ) -> Result<Self, WorkspaceError> {
        workspaces
            .open(&context)
            .await
            .map_err(|source| provider_error("could not open workspace", source))?;
        Ok(Self {
            workspaces,
            context,
            directory,
        })
    }
}

impl<W: Workspaces<Error: Send> + Send + Sync> BoundWorkspace for Binding<W> {
    type Error = WorkspaceError;

    async fn read(&self, path: &str, limit: u64) -> Result<Vec<u8>, WorkspaceError> {
        self.workspaces
            .read(&self.context, &view_path(self, path), limit)
            .await
            .map_err(|source| provider_error("could not read workspace file", source))
    }

    async fn write(&self, mut file: WorkspaceWrite) -> Result<(), WorkspaceError> {
        file.path = view_path(self, &file.path);
        self.workspaces
            .write(&self.context, &file)
            .await
            .map_err(|source| provider_error("could not write workspace file", source))
    }

    async fn exec(
        &self,
        is_retry: bool,
        mut command: WorkspaceCommand,
    ) -> Result<WorkspaceOutput, WorkspaceError> {
        command.cwd = command
            .cwd
            .as_ref()
            .map_or_else(|| self.directory.clone(), |cwd| Some(view_path(self, cwd)));
        self.workspaces
            .exec(&self.context, is_retry, &command)
            .await
            .map_err(|source| provider_error("could not execute workspace command", source))
    }

    async fn cancel(&self, id: &str) -> Result<(), WorkspaceError> {
        self.workspaces
            .cancel(&self.context, id)
            .await
            .map_err(|source| provider_error("could not cancel workspace command", source))
    }
}

fn directory(directory: Option<&str>) -> Result<(), WorkspaceError> {
    if directory.is_some_and(|directory| directory.starts_with('/') || directory.contains('\0')) {
        return Err(invalid(
            "workspace view directory must be relative and contain no NUL",
        ));
    }
    Ok(())
}

fn view_path<W>(binding: &Binding<W>, path: &str) -> String {
    match &binding.directory {
        Some(directory) if !directory.is_empty() && !path.starts_with('/') => {
            format!("{directory}/{path}")
        }
        _ => path.into(),
    }
}

fn unavailable(message: &'static str) -> WorkspaceError {
    WorkspaceError {
        kind: WorkspacesErrorKind::Other,
        message,
        source: None,
    }
}

fn invalid(message: &'static str) -> WorkspaceError {
    WorkspaceError {
        kind: WorkspacesErrorKind::InvalidConfiguration,
        message,
        source: None,
    }
}

fn failure(message: &'static str, source: impl Error + Send + 'static) -> WorkspaceError {
    WorkspaceError {
        kind: WorkspacesErrorKind::Other,
        message,
        source: Some(Box::new(source)),
    }
}

fn provider_error(
    message: &'static str,
    source: impl fleet_core::Error<WorkspacesErrorKind> + Send + 'static,
) -> WorkspaceError {
    WorkspaceError {
        kind: source.kind(),
        message,
        source: Some(Box::new(source)),
    }
}

impl fmt::Display for WorkspaceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message)
    }
}

impl Error for WorkspaceError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        self.source.as_deref().map(|source| source as _)
    }
}

impl fleet_core::Error<WorkspacesErrorKind> for WorkspaceError {
    fn kind(&self) -> WorkspacesErrorKind {
        self.kind
    }
}
