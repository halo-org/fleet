use crate::{
    WorkspaceBinding, WorkspacesError, WorkspacesErrorKind,
    types::{OutputChannel, ProcessEvent, WorkspaceCommand, WorkspaceExit},
    workspace_access,
};

pub(super) struct Output {
    pub exit: WorkspaceExit,
    pub stdout: Capture,
    pub stderr: Capture,
}

#[derive(Default)]
pub(super) struct Capture {
    pub head: Vec<u8>,
    pub omitted: u64,
    pub tail: Vec<u8>,
}

impl Capture {
    fn push(&mut self, bytes: Vec<u8>) {
        if self.omitted == 0 {
            self.head.extend(bytes);
        } else {
            self.tail.extend(bytes);
        }
    }
}

pub(super) async fn run(
    workspace: WorkspaceBinding,
    is_retry: bool,
    command: WorkspaceCommand,
) -> Result<Output, WorkspacesError> {
    let child = workspace_access::spawn(workspace, is_retry, command).await?;
    let mut stdout = Capture::default();
    let mut stderr = Capture::default();
    loop {
        let event = child.next().await.map_err(|message| WorkspacesError {
            kind: WorkspacesErrorKind::Other,
            message,
        })?;
        match event {
            ProcessEvent::Stdout(bytes) => stdout.push(bytes),
            ProcessEvent::Stderr(bytes) => stderr.push(bytes),
            ProcessEvent::Omitted((OutputChannel::Stdout, count)) => stdout.omitted = count,
            ProcessEvent::Omitted((OutputChannel::Stderr, count)) => stderr.omitted = count,
            ProcessEvent::Exit(exit) => {
                return Ok(Output {
                    exit,
                    stdout,
                    stderr,
                });
            }
        }
    }
}
