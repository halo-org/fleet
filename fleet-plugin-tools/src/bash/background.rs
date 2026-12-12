use crate::{
    Error, Events, Recovery, ToolEvent, ToolOutput, ToolsError, WorkspaceBinding,
    WorkspacesErrorKind,
    bindings::{
        fleet::providers::tool_calls::{self, ToolCallsErrorKind},
        wasi::clocks::monotonic_clock,
    },
    types::{CapturedOutput, WorkspaceCommand, WorkspaceExit, WorkspaceOutput},
    workspace_access,
};
use core::pin::pin;
use futures_util::future::{self, Either};
use sha2::{Digest as _, Sha256};

/// Write a marker to stdout once the log is open. Keep the command as the direct child
/// of the workspace provider so it still owns the process on timeout and cancellation.
const LOG: &str = r#"mkdir -m 700 "$1" || exit 1
exec 3>"$1/output.log" || exit 1
printf '%s\n' "$$" >"$1/pid" || exit 1
printf .
shift
exec "$0" "$@" >&3 2>&1 3>&-"#;

/// Return the size on stderr and only the retained bytes on stdout. Some workspaces
/// spool all command output to disk before applying the limit.
const COLLECT: &str = r#"set -e
f=$1/output.log
size=$(wc -c <"$f")
echo "$size" >&2
if [ "$size" -gt "$2" ]; then
    [ "$3" -eq 0 ] || head -c "$3" "$f"
    [ "$4" -eq 0 ] || tail -c "$4" "$f"
elif [ "$size" -gt 0 ]; then
    head -c "$size" "$f"
fi
if [ "$5" = remove ]; then
    rm "$f" "$1/pid"
    rmdir "$1"
fi"#;

pub(super) struct Task {
    name: String,
    directory: String,
    delay_ms: u64,
}

impl Task {
    pub async fn bind(id: &str, delay_ms: u64) -> Result<Self, Error> {
        let hash = format!("{:x}", Sha256::digest(id));
        let name = format!("bash-{hash:.12}");
        tool_calls::bind(name.clone()).await.map_err(|error| match error.kind {
            ToolCallsErrorKind::HandleInUse => Error::Input(format!(
                "The command did not start because another running call already uses the generated task name {name}."
            )),
            ToolCallsErrorKind::ScopeClosed => Error::Interrupted,
            ToolCallsErrorKind::Conflict | ToolCallsErrorKind::Other => Error::Tools(ToolsError {
                recovery: Recovery::Unknown,
                message: format!("failed to bind task {name}: {}", error.message),
            }),
        })?;
        Ok(Self {
            name,
            directory: format!("/tmp/fleet-bash-{hash:.32}"),
            delay_ms,
        })
    }

    pub fn args(&self, shell: &str, script: String) -> Vec<String> {
        vec![
            "-c".into(),
            LOG.into(),
            shell.into(),
            self.directory.clone(),
            "-c".into(),
            script,
        ]
    }

    pub async fn execute(
        &self,
        workspace: WorkspaceBinding,
        mut command: WorkspaceCommand,
        is_retry: bool,
        resumed: bool,
        writer: &mut Events,
    ) -> Result<ToolOutput, Error> {
        let limit = command.output_limit;
        let shell = command.program.clone();
        let id = format!("bash-output:{}", command.id);
        let path = format!("{}/output.log", self.directory);
        command.output_limit = limit.max(1);
        let run = pin!(workspace_access::exec(workspace.clone(), is_retry, command));
        let timer = pin!(async {
            if self.delay_ms != 0 {
                monotonic_clock::wait_for(self.delay_ms.saturating_mul(1_000_000)).await;
            }
        });
        let race = if resumed {
            Either::Right(((), run))
        } else {
            future::select(run, timer).await
        };
        let (mut result, detached) = match race {
            Either::Left((result, _)) => (result?, false),
            Either::Right(((), run)) => {
                if !resumed {
                    crate::call_state::checkpoint(path.as_bytes().to_vec())
                        .await
                        .map_err(|error| {
                            Error::Tools(ToolsError {
                                recovery: error.recovery,
                                message: format!(
                                    "could not checkpoint Bash log: {}",
                                    error.message
                                ),
                            })
                        })?;
                }
                let output = self.detach(&workspace, &path).await;
                drop(writer.write_one(Ok(ToolEvent::Detached(output))).await);
                (run.await?, true)
            }
        };
        if result.stdout.head != b"." {
            return Ok(super::render(&result, None));
        }
        let collect = self.collect(id, shell, limit, detached);
        let output = workspace_access::exec(workspace, is_retry, collect).await;
        result.stdout = match output {
            Ok(output) => capture(output, limit),
            Err(error) => Err(error.message),
        }
        .map_err(|reason| {
            let mut text = format!("Could not collect command output from {path}: {reason}");
            super::push_exit(&mut text, result.exit);
            Error::Workspace(crate::WorkspacesError {
                kind: WorkspacesErrorKind::Other,
                message: text,
            })
        })?;
        Ok(super::render(&result, detached.then_some(&path)))
    }

    async fn detach(&self, workspace: &WorkspaceBinding, path: &str) -> ToolOutput {
        let file = format!("{}/pid", self.directory);
        let pid = read_pid(workspace, &file).await.map_or_else(
            || format!("PID file: {file}"),
            |number| format!("PID: {number}"),
        );
        crate::success_output(format!(
            "Running in the background as task {}.\n{pid}\nOutput: {path}",
            self.name
        ))
    }

    fn collect(&self, id: String, shell: String, limit: u64, keep: bool) -> WorkspaceCommand {
        WorkspaceCommand {
            id,
            program: shell.clone(),
            args: vec![
                "-c".into(),
                COLLECT.into(),
                shell,
                self.directory.clone(),
                limit.to_string(),
                limit.div_ceil(2).to_string(),
                limit.div_euclid(2).to_string(),
                if keep { "keep" } else { "remove" }.into(),
            ],
            cwd: None,
            env: Vec::new(),
            stdin: Vec::new(),
            timeout_ms: 30_000,
            output_limit: limit.max(32),
        }
    }
}

/// The shell may still be starting, and the workspace may not mount /tmp for reads.
async fn read_pid(workspace: &WorkspaceBinding, path: &str) -> Option<u32> {
    let read = async {
        loop {
            match workspace_access::read(workspace.clone(), path.into(), 32).await {
                Ok(bytes) if !bytes.is_empty() => {
                    return str::from_utf8(&bytes).ok()?.trim().parse().ok();
                }
                Err(error) if !matches!(error.kind, WorkspacesErrorKind::FileNotFound) => {
                    return None;
                }
                _ => monotonic_clock::wait_for(20_000_000).await,
            }
        }
    };
    let timeout = monotonic_clock::wait_for(250_000_000);
    match future::select(pin!(read), pin!(timeout)).await {
        Either::Left((pid, _)) => pid,
        Either::Right(_) => None,
    }
}

fn capture(output: WorkspaceOutput, limit: u64) -> Result<CapturedOutput, String> {
    let mut status = String::new();
    if !matches!(output.exit, WorkspaceExit::Code(0)) {
        super::push_output(&mut status, &output.stderr);
        super::push_exit(&mut status, output.exit);
        return Err(status);
    }
    let size: u64 = str::from_utf8(&output.stderr.head)
        .ok()
        .and_then(|size| size.trim().parse().ok())
        .ok_or("invalid log size")?;
    let mut captured = output.stdout;
    if u64::try_from(captured.head.len()).ok() != Some(size.min(limit)) {
        return Err("incomplete log".into());
    }
    if size > limit {
        captured.omitted = size.saturating_sub(limit);
        captured.tail = captured.head.split_off(captured.head.len().div_ceil(2));
    }
    Ok(captured)
}
