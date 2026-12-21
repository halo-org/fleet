use crate::Error;
use fleet_core::{AgentId, Error as _};
use fleet_kit::{WorkspaceCommand, WorkspaceContext, WorkspaceOutput, WorkspaceWrite, Workspaces};

/// The host pins a dedicated environment, not the agent's role workspace.
pub struct Binding<W> {
    provider: W,
    context: WorkspaceContext,
}

pub(super) struct Open<'a, W>(&'a Binding<W>);

impl<W> Binding<W>
where
    W: Workspaces + Sync,
    W::Error: Send + Sync,
{
    pub fn new(provider: W, context: WorkspaceContext) -> Self {
        Self { provider, context }
    }

    pub(super) async fn open(&self, agent: AgentId) -> Result<Open<'_, W>, Error> {
        if self.context.agent_id != agent {
            return Err(Error::reject("wrong workspace agent"));
        }
        self.provider
            .open(&self.context)
            .await
            .map_err(|e| Error::failure("opening harness workspace", e.recovery(), e))?;
        Ok(Open(self))
    }
}

impl<W> Open<'_, W>
where
    W: Workspaces + Sync,
    W::Error: Send + Sync,
{
    pub(super) async fn write(&self, file: &WorkspaceWrite) -> Result<(), Error> {
        self.0
            .provider
            .write(&self.0.context, file)
            .await
            .map_err(|e| Error::failure("installing harness runner", e.recovery(), e))
    }

    pub(super) async fn exec(&self, command: &WorkspaceCommand) -> Result<WorkspaceOutput, Error> {
        self.0
            .provider
            .exec(&self.0.context, false, command)
            .await
            .map_err(|e| Error::failure("running harness relay", e.recovery(), e))
    }
}
