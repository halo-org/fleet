//! Local, buffered Sprite exec endpoint. No HTTP, WASI or credentials.

// Leave the plugin's own unit tests to the plugin crate with its WIT bindings.
#![cfg(not(test))]

use fleet_kit::{CapturedOutput, WorkspaceExit, WorkspaceOutput, WorkspacesErrorKind};
use sha2::{Digest as _, Sha256};
use std::{path::Path, process::Stdio};
use tokio::{io::AsyncWriteExt as _, process::Command};

#[allow(dead_code)]
#[path = "../../../../../fleet-plugin-sprites/src/exec.rs"]
mod exec;

// Substitute the WIT input record (env is a list) and intercept before URL encoding.
struct WorkspaceCommand {
    id: String,
    program: String,
    args: Vec<String>,
    env: Vec<(String, String)>,
    stdin: Vec<u8>,
    timeout_ms: u64,
    output_limit: u64,
}

type WorkspacesError = (WorkspacesErrorKind, String);

fn error(kind: WorkspacesErrorKind, message: impl Into<String>) -> WorkspacesError {
    (kind, message.into())
}

mod sprites {
    pub fn query(fields: &[(&str, &str)]) -> String {
        let [
            ("cmd", "bash"),
            ("cmd", "-c"),
            ("cmd", script),
            ("cmd", "bash"),
            ("stdin", "true"),
        ] = fields
        else {
            panic!("unexpected Sprites query")
        };
        (*script).to_owned()
    }
}

pub async fn run(home: &Path, id: u128, command: &fleet_kit::WorkspaceCommand) -> WorkspaceOutput {
    assert!(command.cwd.is_none());
    let command = WorkspaceCommand {
        id: format!("{id:032x}-{:x}", Sha256::digest(&command.id)),
        program: command.program.clone(),
        args: command.args.clone(),
        env: command.env.clone().into_iter().collect(),
        stdin: command.stdin.clone(),
        timeout_ms: command.timeout_ms,
        output_limit: command.output_limit,
    };
    let body = exec::body(command, home.to_str().unwrap()).unwrap();
    let mut bash = Command::new("bash")
        .args(["-c", &exec::query(), "bash"])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", home)
        .current_dir(home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = bash.stdin.take().unwrap();
    input.write_all(&body).await.unwrap();
    drop(input);
    let output = bash.wait_with_output().await.unwrap();
    let mut response = vec![1];
    response.extend(output.stdout);
    response.push(2);
    response.extend(output.stderr);
    response.extend([3, output.status.code().unwrap() as u8]);
    exec::parse(&response).unwrap()
}
