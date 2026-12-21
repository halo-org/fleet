//! A WebAssembly plugin providing workspaces on Sprites.

mod authentication;
mod bindings;
mod config;
mod exec;
mod sprites;
mod workspaces;

pub(crate) use self::{
    bindings::fleet::providers::types::{
        Workspace, WorkspaceContext, WorkspaceExit, WorkspaceId, WorkspaceWrite, WorkspacesError,
        WorkspacesErrorKind,
    },
    config::Config,
    sprites::Sprite,
};

// Private buffered protocol for provisioning and file transfers.
struct WorkspaceCommand {
    id: String,
    program: String,
    args: Vec<String>,
    env: Vec<(String, String)>,
    cwd: Option<String>,
    stdin: Vec<u8>,
    timeout_ms: u64,
    output_limit: u64,
}

#[derive(Debug)]
struct WorkspaceOutput {
    exit: WorkspaceExit,
    stdout: CapturedOutput,
    stderr: CapturedOutput,
}

#[derive(Debug)]
struct CapturedOutput {
    head: Vec<u8>,
    omitted: u64,
    tail: Vec<u8>,
}

/// Workspaces and authentication for Sprites.
struct Sprites;

#[cfg(target_arch = "wasm32")]
bindings::export!(Sprites with_types_in bindings);

fn error(kind: WorkspacesErrorKind, message: impl Into<String>) -> WorkspacesError {
    WorkspacesError {
        kind,
        message: message.into(),
    }
}

fn hex(id: &WorkspaceId) -> String {
    format!("{:016x}{:016x}", id.high, id.low)
}
