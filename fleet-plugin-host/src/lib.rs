//! A WebAssembly plugin providing workspaces on the host machine.

mod bindings;
mod config;
mod filesystem;
mod process;
mod workspaces;

#[cfg(target_arch = "wasm32")]
use self::workspaces::Host;

pub(crate) use self::{
    bindings::fleet::providers::types::{
        Workspace, WorkspaceCommand, WorkspaceContext, WorkspaceEvent, WorkspaceExit,
        WorkspaceWrite, WorkspacesError, WorkspacesErrorKind,
    },
    config::Config,
    filesystem::Directory,
};

#[cfg(target_arch = "wasm32")]
bindings::export!(Host with_types_in bindings);

fn error(kind: WorkspacesErrorKind, message: impl Into<String>) -> WorkspacesError {
    WorkspacesError {
        kind,
        message: message.into(),
    }
}
