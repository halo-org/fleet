use crate::{
    Duplex,
    bindings::{
        self,
        exports::fleet::providers::worker::Guest,
        fleet::providers::{configuration, process, workers::Listener},
    },
};
use futures_util::future;
use wit_bindgen::{StreamResult, StreamWriter};

#[derive(serde::Deserialize)]
struct Command {
    program: String,
    args: Vec<String>,
    cwd: String,
}

impl Guest for Duplex {
    async fn run(_initialization: Vec<u8>, incoming: Listener) -> Result<(), String> {
        let command: Command =
            serde_json::from_str(&configuration::get()).map_err(|error| error.to_string())?;
        let child = process::spawn_group(&process::Command {
            program: command.program,
            args: command.args,
            cwd: Some(command.cwd),
            inherit_env: false,
            env: Vec::new(),
        })?;
        let (stdin, reader) = bindings::wit_stream::new();
        let written = child.write_stdin(reader)?;
        let mut stderr = child.stderr()?;
        let ((), (), (), status) = future::try_join4(
            serve(incoming, stdin, child.stdout()?),
            async { written.await },
            async move {
                loop {
                    let (status, _) = stderr.data.read(Vec::with_capacity(16 * 1024)).await;
                    if matches!(status, StreamResult::Dropped) {
                        return stderr.result.await;
                    }
                }
            },
            child.wait(),
        )
        .await?;
        match status {
            process::ExitStatus::Code(0) => Ok(()),
            process::ExitStatus::Code(code) => Err(format!("child exited with {code}")),
            process::ExitStatus::Terminated => Err("child terminated".into()),
        }
    }
}

async fn serve(
    incoming: Listener,
    mut stdin: StreamWriter<u8>,
    mut stdout: process::Output,
) -> Result<(), String> {
    while let Some(connection) = incoming.accept().await {
        let request = connection.read()?;
        let frame = request.data.collect().await;
        request.result.await?;
        if !stdin.write_all(frame).await.is_empty() {
            return Err("child stdin closed".into());
        }

        let (mut response, reader) = bindings::wit_stream::new();
        let written = connection.write(reader)?;
        loop {
            let delta = crate::receive(&mut stdout.data).await?;
            crate::send(&mut response, &delta).await?;
            if delta.is_empty() {
                break;
            }
        }
        drop(response);
        written.await?;
    }
    drop(stdin);
    drop(stdout.data);
    stdout.result.await
}
