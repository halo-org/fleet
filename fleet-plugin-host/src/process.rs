use crate::{
    WorkspaceCommand, WorkspacesError, WorkspacesErrorKind,
    bindings::{
        exports::fleet::providers::children::{Child, Guest, GuestChild},
        fleet::providers::{children, process, types::ProcessEvent},
    },
    workspaces::Host,
};

impl Guest for Host {
    type Child = children::Child;
}

impl GuestChild for children::Child {
    async fn send(&self, data: Option<Vec<u8>>) -> Result<(), String> {
        self.send(data).await
    }

    async fn next(&self) -> Result<ProcessEvent, String> {
        self.next().await
    }
}

pub fn spawn(cwd: String, command: WorkspaceCommand) -> Result<Child, WorkspacesError> {
    process::spawn(&process::Command {
        pipe_stdin: command.pipe_stdin,
        timeout_ms: Some(command.timeout_ms),
        output_limit: command.output_limit,
        program: command.program,
        args: command.args,
        cwd: Some(cwd),
        inherit_env: true,
        env: command
            .env
            .into_iter()
            .map(|(name, value)| (name, Some(value)))
            .collect(),
    })
    .map(Child::new)
    .map_err(|message| crate::error(WorkspacesErrorKind::Other, message))
}
