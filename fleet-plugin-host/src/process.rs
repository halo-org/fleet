use crate::{
    WorkspaceCommand, WorkspaceEvent, WorkspaceExit, WorkspacesError, WorkspacesErrorKind, bindings,
};
use bindings::{fleet::providers::process, wasi::clocks::monotonic_clock};
use core::pin::pin;
use futures_util::{
    Stream, TryStreamExt as _,
    future::{self, Either},
    stream,
};
use wit_bindgen::{StreamReader, StreamResult, StreamWriter};

type Item = Result<WorkspaceEvent, WorkspacesError>;

pub fn run(cwd: String, command: WorkspaceCommand) -> Result<StreamReader<Item>, WorkspacesError> {
    let child = process::spawn(&process::Command {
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
    .map_err(error)?;
    let (mut events, reader) = bindings::wit_stream::new();
    drop(wit_bindgen::spawn_local(async move {
        let result = execute(child, command.stdin, command.timeout_ms, &mut events).await;
        drop(
            events
                .write_one(result.map(WorkspaceEvent::Exit).map_err(error))
                .await,
        );
    }));
    Ok(reader)
}

async fn execute(
    child: process::Child,
    input: Vec<u8>,
    timeout_ms: u64,
    events: &mut StreamWriter<Item>,
) -> Result<WorkspaceExit, String> {
    let output = pipe(child.stdout()?, WorkspaceEvent::Stdout);
    let errors = pipe(child.stderr()?, WorkspaceEvent::Stderr);
    let (mut writer, reader) = bindings::wit_stream::new();
    let written = child.write_stdin(reader)?;
    let run = future::try_join3(
        async move {
            let (remaining, result) = future::join(
                async move {
                    let remaining = writer.write_all(input).await;
                    drop(writer);
                    remaining
                },
                async { written.await },
            )
            .await;
            result?;
            if !remaining.is_empty() {
                return Err("standard input closed early".into());
            }
            Ok(())
        },
        async {
            let mut pipes = pin!(stream::select(output, errors));
            while let Some(event) = pipes.try_next().await? {
                if events.write_one(Ok(event)).await.is_some() {
                    return Err("workspace reader closed".into());
                }
            }
            Ok(())
        },
        child.wait(),
    );
    let timeout = monotonic_clock::wait_for(timeout_ms.saturating_mul(1_000_000));
    match future::select(pin!(run), pin!(timeout)).await {
        Either::Left((result, _)) => {
            let ((), (), exit) = result?;
            Ok(match exit {
                process::ExitStatus::Code(code) => WorkspaceExit::Code(code),
                process::ExitStatus::Terminated => WorkspaceExit::Terminated,
            })
        }
        Either::Right(_) => {
            child.kill()?;
            Ok(WorkspaceExit::TimedOut)
        }
    }
}

fn pipe(
    output: process::Output,
    channel: fn(Vec<u8>) -> WorkspaceEvent,
) -> impl Stream<Item = Result<WorkspaceEvent, String>> {
    stream::try_unfold(
        (Some(output.data), output.result),
        move |(data, result)| async move {
            if let Some(mut data) = data {
                let (status, bytes) = data.read(Vec::with_capacity(16 * 1024)).await;
                let data = (!matches!(status, StreamResult::Dropped)).then_some(data);
                if !bytes.is_empty() || data.is_some() {
                    return Ok(Some((channel(bytes), (data, result))));
                }
            }
            result.await?;
            Ok(None)
        },
    )
}

fn error(message: String) -> WorkspacesError {
    crate::error(WorkspacesErrorKind::Other, message)
}
