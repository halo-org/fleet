mod background;

use crate::{
    Config, Error, Events, Recovery, Tool, ToolContext, ToolOutput, ToolsError, WorkspaceBinding,
    WorkspacesErrorKind, call_state, types, workspace_access,
};
use serde::Deserialize;
use serde_json::json;

const MERGE_STDERR: &str = "exec 2>&1; exec \"$0\" \"$@\"";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    command: String,
    cwd: Option<String>,
    timeout_ms: Option<u64>,
    background_after_ms: Option<u64>,
}

#[derive(Deserialize, serde::Serialize)]
struct Execution {
    binding: Option<Binding>,
    log: Option<String>,
}

#[derive(Deserialize, serde::Serialize)]
struct Binding {
    workspace: String,
    config: String,
    id: [u64; 2],
    directory: Option<String>,
}

impl Binding {
    fn open(self, context: &ToolContext) -> WorkspaceBinding {
        let [high, low] = self.id;
        WorkspaceBinding {
            context: types::WorkspaceContext {
                workspace: types::Configured {
                    name: self.workspace,
                    config: self.config,
                },
                agent_id: context.agent_id,
                id: types::WorkspaceId { high, low },
            },
            directory: self.directory,
        }
    }
}

async fn checkpoint(workspace: &WorkspaceBinding, log: Option<String>) -> Result<(), Error> {
    let execution = Execution {
        binding: Some(Binding {
            workspace: workspace.context.workspace.name.clone(),
            config: workspace.context.workspace.config.clone(),
            id: [workspace.context.id.high, workspace.context.id.low],
            directory: workspace.directory.clone(),
        }),
        log,
    };
    call_state::checkpoint(serde_json::to_vec(&execution).expect("execution serializes"))
        .await
        .map_err(|error| Error::Tools(checkpoint_error(&error)))
}

fn id(context: &ToolContext) -> String {
    format!(
        "{:016x}{:016x}:{}",
        context.agent_id.high, context.agent_id.low, context.call_id,
    )
}

async fn saved() -> Result<Option<Execution>, ToolsError> {
    let Some(bytes) = call_state::get()
        .await
        .map_err(|error| checkpoint_error(&error))?
    else {
        return Ok(None);
    };
    if bytes.starts_with(b"/tmp/fleet-bash-") {
        return Ok(Some(Execution {
            binding: None,
            log: Some(String::from_utf8_lossy(&bytes).into_owned()),
        }));
    }
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|error| ToolsError {
            recovery: Recovery::Never,
            message: format!("invalid Bash checkpoint: {error}"),
        })
}

pub async fn interrupt(context: &ToolContext) -> Result<Option<String>, ToolsError> {
    let Some(execution) = saved().await? else {
        return Ok(None);
    };
    if let Some(binding) = execution.binding {
        workspace_access::cancel(binding.open(context), id(context))
            .await
            .map_err(crate::service_error)?;
    }
    Ok(execution.log)
}

fn checkpoint_error(error: &types::ToolAccessError) -> ToolsError {
    ToolsError {
        recovery: error.recovery,
        message: format!("failed to access Bash checkpoint: {}", error.message),
    }
}

pub fn metadata() -> Tool {
    crate::metadata(
        "bash",
        "Bash",
        "Runs a Bash command in the workspace and returns its output. Each call starts a new shell.",
        &json!({
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "description": "The Bash command to run.",
                },
                "cwd": {
                    "type": "string",
                    "description": "Working directory. Relative paths start in the workspace directory.",
                },
                "timeout_ms": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Maximum execution time in milliseconds, including time in the background, up to the configured limit.",
                },
                "background_after_ms": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "How long to wait in milliseconds before continuing the command as a background task. Set to 0 to background immediately. You'll receive the result when it finishes. By default, wait for completion.",
                },
            },
            "required": ["command"],
            "additionalProperties": false,
        }),
    )
}

pub async fn execute(
    context: &ToolContext,
    is_retry: bool,
    config: &Config,
    input: &str,
    writer: &mut Events,
) -> Result<ToolOutput, Error> {
    let previous = if is_retry {
        saved().await.map_err(Error::Tools)?
    } else {
        None
    };
    let resumed = previous.as_ref().is_some_and(|state| state.log.is_some());
    let needs_checkpoint = previous.is_none();
    let workspace = match previous.and_then(|state| state.binding) {
        Some(binding) => binding.open(context),
        None => crate::open_workspace().await?,
    };
    let input: Input = serde_json::from_str(input)?;
    if let Some(cwd) = &input.cwd {
        crate::files::validate_path(cwd)?;
    }
    let maximum = config.timeout_ms.unwrap_or(3_600_000);
    let timeout = input.timeout_ms.unwrap_or(maximum);
    if timeout == 0 || timeout > maximum {
        return Err(Error::Input(format!(
            "timeout_ms must be between 1 and {maximum}."
        )));
    }
    let shell = config.shell.as_deref().unwrap_or("bash");
    let id = id(context);
    let task = match input.background_after_ms {
        Some(delay) => Some(background::Task::bind(&id, delay).await?),
        None => None,
    };
    let args = match &task {
        Some(task) => task.args(shell, input.command),
        None => vec![
            "-c".into(),
            MERGE_STDERR.into(),
            shell.into(),
            "-c".into(),
            input.command,
        ],
    };
    let command = types::WorkspaceCommand {
        id,
        program: shell.into(),
        args,
        env: Vec::new(),
        cwd: input.cwd,
        stdin: Vec::new(),
        timeout_ms: timeout,
        output_limit: config.output_limit.unwrap_or(65_536),
    };
    if needs_checkpoint {
        checkpoint(&workspace, None).await?;
    }
    let result = if let Some(task) = task {
        task.execute(workspace, command, is_retry, resumed, writer)
            .await
    } else {
        workspace_access::exec(workspace, is_retry, command)
            .await
            .map(|output| render(&output, None))
            .map_err(Error::Workspace)
    };
    match result {
        Err(Error::Workspace(error))
            if matches!(error.kind, WorkspacesErrorKind::UnsafeToRetry) =>
        {
            let log = saved()
                .await
                .map_err(Error::Tools)?
                .and_then(|execution| execution.log);
            Ok(crate::interrupted(log.as_deref()))
        }
        result => result,
    }
}

fn render(result: &types::WorkspaceOutput, log: Option<&str>) -> ToolOutput {
    let mut text = String::new();
    push_output(&mut text, &result.stdout);
    push_output(&mut text, &result.stderr);
    push_exit(&mut text, result.exit);
    if text.is_empty() {
        text.push_str("The command completed with no output.");
    }
    if let Some(path) = log {
        push_line(&mut text, &format!("Output: {path}"));
    }
    ToolOutput {
        is_error: !matches!(result.exit, types::WorkspaceExit::Code(0)),
        ..crate::success_output(text)
    }
}

fn push_exit(text: &mut String, exit: types::WorkspaceExit) {
    match exit {
        types::WorkspaceExit::Code(0) => {}
        types::WorkspaceExit::Code(code) => push_line(text, &format!("[exit status {code}]")),
        types::WorkspaceExit::Terminated => push_line(text, "[terminated]"),
        types::WorkspaceExit::TimedOut => push_line(text, "[timed out]"),
    }
}

fn push_output(text: &mut String, output: &types::CapturedOutput) {
    if output.omitted == 0 {
        text.push_str(&String::from_utf8_lossy(&output.head));
        return;
    }
    let partial_end = output.head.utf8_chunks().last().map_or(0, |chunk| {
        let invalid = chunk.invalid();
        if str::from_utf8(invalid).is_err_and(|error| error.error_len().is_none()) {
            invalid.len()
        } else {
            0
        }
    });
    let partial_start = output
        .tail
        .iter()
        .take(3)
        .take_while(|byte| matches!(byte, 0x80..=0xBF))
        .count();
    let (head, _) = output
        .head
        .split_at(output.head.len().saturating_sub(partial_end));
    let (_, tail) = output.tail.split_at(partial_start);
    let omitted = output.omitted.saturating_add(
        u64::try_from(partial_end.saturating_add(partial_start)).unwrap_or(u64::MAX),
    );
    text.push_str(&String::from_utf8_lossy(head));
    push_line(text, &format!("[Omitted {omitted} bytes of tool output]"));
    text.push_str(&String::from_utf8_lossy(tail));
}

fn push_line(text: &mut String, line: &str) {
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(line);
    text.push('\n');
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ContentBlock;

    #[test]
    fn render_marks_omitted_output_and_reports_failure() {
        let result = types::WorkspaceOutput {
            exit: types::WorkspaceExit::Code(1),
            stdout: types::CapturedOutput {
                head: "start é".as_bytes()[..7].to_vec(),
                omitted: 1024,
                tail: "é end\n".as_bytes()[1..].to_vec(),
            },
            stderr: types::CapturedOutput {
                head: b"err".to_vec(),
                omitted: 0,
                tail: Vec::new(),
            },
        };

        let output = render(&result, None);
        let ContentBlock::Text(text) = output.content.first().unwrap() else {
            panic!("expected text output");
        };

        assert!(output.is_error);
        assert_eq!(
            text,
            "start \n[Omitted 1026 bytes of tool output]\n end\nerr\n[exit status 1]\n"
        );
    }
}
