use alloc::{string::String, vec::Vec};
use fleet_core::{AgentId, Configured};

use crate::{
    Workspace, WorkspaceCommand, WorkspaceId, WorkspaceName, WorkspaceOutput, WorkspaceWrite,
    WorkspacesErrorKind,
};

/// The source selected by a workspace resolver.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum WorkspaceSource {
    /// Loads the agent's current role, parameters and workspace.
    Agent(AgentId),
    /// Opens an ordinary environment without loading another role. Never a private target.
    Environment(Configured<WorkspaceName>, WorkspaceId),
}

/// A workspace source and a view relative to that source.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WorkspaceResolution {
    /// The source to resolve.
    pub source: WorkspaceSource,
    /// A relative directory applied after resolving the source.
    pub directory: Option<String>,
}

/// Selects workspace sources without providing file or process access.
pub trait WorkspaceResolvers {
    /// Provider error.
    type Error: fleet_core::Error<WorkspacesErrorKind> + 'static;

    /// Returns a resolver's metadata.
    fn get(
        &self,
        name: &WorkspaceName,
    ) -> impl Future<Output = Result<Option<Workspace>, Self::Error>> + Send;

    /// Selects a source for the agent whose role is being resolved.
    ///
    /// The subject may differ from the acting agent. Resolution does not grant access to the
    /// source; the host checks references and retains the original acting agent.
    fn resolve(
        &self,
        subject: AgentId,
        workspace: &Configured<WorkspaceName>,
    ) -> impl Future<Output = Result<WorkspaceResolution, Self::Error>> + Send;
}

/// A host-only pin for one agent tool invocation, separate from guest checkpoints.
/// Resolution or forgetting the invocation discards the pin.
pub trait WorkspacePin {
    /// Storage error.
    type Error: core::error::Error + Send + 'static;

    /// Reads the pin, including during interruption.
    fn get(&self) -> impl Future<Output = Result<Option<Vec<u8>>, Self::Error>> + Send;

    /// Saves the first binding. Reject a different binding or a closed scope.
    fn pin(&self, binding: &[u8]) -> impl Future<Output = Result<(), Self::Error>> + Send;
}

/// Opens an environment selected by the host, not by the consumer.
pub trait WorkspaceAccess {
    /// Provider error.
    type Error: fleet_core::Error<WorkspacesErrorKind> + 'static;
    /// An open view of the selected environment.
    type Binding: BoundWorkspace<Error = Self::Error>;

    /// Retain the binding through an operation, including read-modify-write.
    fn open(&self) -> impl Future<Output = Result<Self::Binding, Self::Error>> + Send;
}

/// Operations through one bound view. Dropping the view does not release the environment.
pub trait BoundWorkspace {
    /// Provider error.
    type Error: fleet_core::Error<WorkspacesErrorKind> + 'static;

    /// Reads through the bound view. See [`crate::Workspaces::read`].
    fn read(
        &self,
        path: &str,
        limit: u64,
    ) -> impl Future<Output = Result<Vec<u8>, Self::Error>> + Send;

    /// Writes through the bound view. See [`crate::Workspaces::write`].
    fn write(&self, file: WorkspaceWrite) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// Executes through the bound view. See [`crate::Workspaces::exec`].
    fn exec(
        &self,
        is_retry: bool,
        command: WorkspaceCommand,
    ) -> impl Future<Output = Result<WorkspaceOutput, Self::Error>> + Send;

    /// Cancels a command in the bound environment. See [`crate::Workspaces::cancel`].
    fn cancel(&self, id: &str) -> impl Future<Output = Result<(), Self::Error>> + Send;
}
