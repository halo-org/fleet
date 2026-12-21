//! Recording workspace provider. No agents, roles, credentials or processes.

use core::{fmt, future::ready};
use fleet_kit::{
    Workspace, WorkspaceCommand, WorkspaceContext, WorkspaceExit, WorkspaceName, WorkspaceOutput,
    WorkspaceWrite, Workspaces, WorkspacesErrorKind,
};
use std::sync::Mutex;

#[derive(Default)]
pub struct Fake {
    pub opened: Mutex<Vec<WorkspaceContext>>,
    pub ran: Mutex<Vec<(WorkspaceContext, WorkspaceCommand)>>,
    pub released: Mutex<Vec<WorkspaceContext>>,
    pub fail_release: Mutex<bool>,
    pub operations: Mutex<Vec<(WorkspaceContext, String)>>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Error(pub WorkspacesErrorKind);

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl core::error::Error for Error {}

impl fleet_core::Error<WorkspacesErrorKind> for Error {
    fn kind(&self) -> WorkspacesErrorKind {
        self.0
    }
}

impl Workspaces for Fake {
    type Error = Error;

    fn get(
        &self,
        _: &WorkspaceName,
    ) -> impl Future<Output = Result<Option<Workspace>, Error>> + Send {
        ready(Ok(None))
    }

    fn open(&self, context: &WorkspaceContext) -> impl Future<Output = Result<(), Error>> + Send {
        self.opened.lock().unwrap().push(context.clone());
        ready(Ok(()))
    }

    fn exec(
        &self,
        context: &WorkspaceContext,
        retry: bool,
        command: &WorkspaceCommand,
    ) -> impl Future<Output = Result<WorkspaceOutput, Error>> + Send {
        if retry {
            return ready(Err(Error(WorkspacesErrorKind::UnsafeToRetry)));
        }
        self.ran
            .lock()
            .unwrap()
            .push((context.clone(), command.clone()));
        ready(Ok(WorkspaceOutput {
            exit: WorkspaceExit::Code(0),
            stdout: fleet_kit::CapturedOutput::default(),
            stderr: fleet_kit::CapturedOutput::default(),
        }))
    }

    fn release(
        &self,
        context: &WorkspaceContext,
    ) -> impl Future<Output = Result<(), Error>> + Send {
        self.released.lock().unwrap().push(context.clone());
        ready(if *self.fail_release.lock().unwrap() {
            Err(Error(WorkspacesErrorKind::Other))
        } else {
            Ok(())
        })
    }

    fn read(
        &self,
        context: &WorkspaceContext,
        path: &str,
        _: u64,
    ) -> impl Future<Output = Result<Vec<u8>, Error>> + Send {
        self.operations
            .lock()
            .unwrap()
            .push((context.clone(), format!("read {path}")));
        ready(Ok(b"ok".to_vec()))
    }

    fn write(
        &self,
        context: &WorkspaceContext,
        file: &WorkspaceWrite,
    ) -> impl Future<Output = Result<(), Error>> + Send {
        self.operations
            .lock()
            .unwrap()
            .push((context.clone(), format!("write {}", file.path)));
        ready(Ok(()))
    }

    fn cancel(
        &self,
        context: &WorkspaceContext,
        id: &str,
    ) -> impl Future<Output = Result<(), Error>> + Send {
        self.operations
            .lock()
            .unwrap()
            .push((context.clone(), format!("cancel {id}")));
        ready(Ok(()))
    }
}
