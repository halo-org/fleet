use crate::{
    Sandbox, WorkspacesError, WorkspacesErrorKind,
    bindings::{
        exports::fleet::providers::{children, workspaces::Guest},
        fleet::providers::types::{
            OutputChannel, ProcessEvent, Workspace, WorkspaceCommand, WorkspaceContext,
            WorkspaceExit, WorkspaceWrite,
        },
    },
    files::{self, Reply, Request},
};

const NAME: &str = "default";
const ROOT: &str = "/workspace";

impl Guest for Sandbox {
    #[expect(clippy::unused_async_trait_impl, reason = "matches the WIT export")]
    async fn get(name: String) -> Result<Option<Workspace>, WorkspacesError> {
        Ok((name == NAME).then(|| Workspace {
            name,
            extensions: serde_json::json!({
                "fleet.title": "Sandbox",
                "fleet.description": "Keeps files in memory and does not run commands.",
            })
            .to_string(),
        }))
    }

    #[expect(clippy::unused_async_trait_impl, reason = "matches the WIT export")]
    async fn open(context: WorkspaceContext) -> Result<(), WorkspacesError> {
        workspace(&context).map(drop)
    }

    async fn release(context: WorkspaceContext) -> Result<(), WorkspacesError> {
        let request = Request::Release {
            workspace: workspace(&context)?,
        };
        match files::send(&request).await? {
            Reply::Released => Ok(()),
            reply => Err(unexpected(&reply)),
        }
    }

    async fn read(
        context: WorkspaceContext,
        path: String,
        limit: u64,
    ) -> Result<Vec<u8>, WorkspacesError> {
        let workspace = workspace(&context)?;
        let path = resolve(&path);
        let request = Request::Read {
            workspace,
            path: path.clone(),
            limit,
        };
        match files::send(&request).await? {
            Reply::Contents(contents) => Ok(contents),
            Reply::NotFound => Err(error(
                WorkspacesErrorKind::FileNotFound,
                format!("{path} does not exist"),
            )),
            Reply::TooLarge => Err(error(
                WorkspacesErrorKind::FileTooLarge,
                format!("{path} exceeds the read limit"),
            )),
            reply => Err(unexpected(&reply)),
        }
    }

    async fn write(context: WorkspaceContext, file: WorkspaceWrite) -> Result<(), WorkspacesError> {
        let request = Request::Write {
            workspace: workspace(&context)?,
            path: resolve(&file.path),
            content: file.content,
            expected: file.expected,
        };
        match files::send(&request).await? {
            Reply::Written => Ok(()),
            Reply::Changed => Err(error(
                WorkspacesErrorKind::FileChanged,
                "file does not match expected contents",
            )),
            reply => Err(unexpected(&reply)),
        }
    }

    #[expect(clippy::unused_async_trait_impl, reason = "matches the WIT export")]
    async fn spawn(
        context: WorkspaceContext,
        _is_retry: bool,
        command: WorkspaceCommand,
    ) -> Result<children::Child, WorkspacesError> {
        workspace(&context)?;
        let script = command.args.last().unwrap_or(&command.program);
        Ok(children::Child::new(Simulation::new(
            script,
            command.output_limit,
        )))
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "sandbox commands run no programs"
    )]
    async fn cancel(_: WorkspaceContext, _: String) -> Result<(), WorkspacesError> {
        Ok(())
    }
}

impl children::Guest for Sandbox {
    type Child = Simulation;
}

pub struct Simulation(core::cell::RefCell<std::vec::IntoIter<ProcessEvent>>);

impl Simulation {
    fn new(script: &str, limit: Option<u64>) -> Self {
        let mut events = Vec::new();
        let code = script
            .strip_prefix("exit ")
            .and_then(|code| code.trim().parse().ok());
        if code.is_none() {
            let output = format!("Simulated: {script}\n").into_bytes();
            let limit = limit
                .and_then(|n| usize::try_from(n).ok())
                .unwrap_or(usize::MAX);
            if output.len() > limit {
                let (head, rest) = output.split_at(limit.div_ceil(2));
                let (gap, tail) = rest.split_at(output.len().saturating_sub(limit));
                if !head.is_empty() {
                    events.push(ProcessEvent::Stdout(head.to_vec()));
                }
                events.push(ProcessEvent::Omitted((
                    OutputChannel::Stdout,
                    u64::try_from(gap.len()).expect("length fits"),
                )));
                if !tail.is_empty() {
                    events.push(ProcessEvent::Stdout(tail.to_vec()));
                }
            } else {
                events.push(ProcessEvent::Stdout(output));
            }
        }
        events.push(ProcessEvent::Exit(WorkspaceExit::Code(code.unwrap_or(0))));
        Self(events.into_iter().into())
    }
}

impl children::GuestChild for Simulation {
    fn send(&self, data: Option<Vec<u8>>) -> impl Future<Output = Result<(), String>> {
        core::future::ready(match data {
            Some(_) => Err("simulated command has no stdin".into()),
            None => Ok(()),
        })
    }

    fn next(&self) -> impl Future<Output = Result<ProcessEvent, String>> {
        core::future::ready(
            self.0
                .borrow_mut()
                .next()
                .ok_or_else(|| "process ended".into()),
        )
    }
}

fn workspace(context: &WorkspaceContext) -> Result<String, WorkspacesError> {
    if context.workspace.name != NAME {
        return Err(error(
            WorkspacesErrorKind::NotFound,
            "workspace was not found",
        ));
    }
    Ok(format!("{:016x}{:016x}", context.id.high, context.id.low))
}

/// Returns the absolute path, resolving relative paths in the workspace directory.
fn resolve(path: &str) -> String {
    let path = if path.starts_with('/') {
        path.to_owned()
    } else {
        format!("{ROOT}/{path}")
    };
    let mut segments = Vec::new();
    for segment in path.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                segments.pop();
            }
            segment => segments.push(segment),
        }
    }
    format!("/{}", segments.join("/"))
}

fn error(kind: WorkspacesErrorKind, message: impl Into<String>) -> WorkspacesError {
    WorkspacesError {
        kind,
        message: message.into(),
    }
}

fn unexpected(reply: &Reply) -> WorkspacesError {
    error(
        WorkspacesErrorKind::Other,
        format!("unexpected files worker reply: {reply:?}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_resolve_in_the_workspace_directory() {
        assert_eq!(resolve("notes.txt"), "/workspace/notes.txt");
        assert_eq!(resolve("./src/../notes.txt"), "/workspace/notes.txt");
        assert_eq!(resolve("/etc//hosts"), "/etc/hosts");
        assert_eq!(resolve("../../.."), "/");
    }

    #[test]
    fn long_output_keeps_its_head_and_tail() {
        let events = Simulation::new("abcdefghijklmnop", Some(8))
            .0
            .into_inner()
            .collect::<Vec<_>>();
        assert!(
            matches!(events.as_slice(), [ProcessEvent::Stdout(head), ProcessEvent::Omitted((OutputChannel::Stdout,20)), ProcessEvent::Stdout(tail), ProcessEvent::Exit(WorkspaceExit::Code(0))] if head == b"Simu" && tail == b"nop\n")
        );
    }

    #[test]
    fn commands_are_reported_without_running() {
        let output = Simulation::new("ls", None).0.into_inner().next().unwrap();
        assert!(matches!(output, ProcessEvent::Stdout(bytes) if bytes == b"Simulated: ls\n"));
        let exit = Simulation::new("exit 3", Some(0))
            .0
            .into_inner()
            .next()
            .unwrap();
        assert!(matches!(exit, ProcessEvent::Exit(WorkspaceExit::Code(3))));
    }
}
