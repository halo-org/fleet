//! One temporary workspace, one execution ID. The provider task outlives the reader.

use fleet_kit::{WorkspaceExit, WorkspacesErrorKind};
use std::{io, path::Path, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::{ChildStdin, Command},
    sync::{mpsc, watch},
};

pub enum Input {
    Fixed(Vec<u8>),
    Interactive,
}

#[derive(Debug)]
pub enum Frame {
    Stdout(Vec<u8>),
    Stderr(Vec<u8>),
    Exit(WorkspaceExit),
}

pub struct Run {
    pub stdin: Option<ChildStdin>,
    pub events: mpsc::Receiver<io::Result<Frame>>,
}

pub struct Workspace {
    directory: tempfile::TempDir,
    stop: watch::Sender<bool>,
}

impl Workspace {
    pub fn new() -> Self {
        Self {
            directory: tempfile::tempdir().unwrap(),
            stop: watch::channel(false).0,
        }
    }

    pub fn path(&self) -> &Path {
        self.directory.path()
    }

    pub async fn cancel(&self, id: &str) {
        assert_eq!(id, "build");
        self.stop.send_replace(true);
        self.stop.closed().await;
    }

    pub fn exec(
        &self,
        id: &str,
        retry: bool,
        script: &str,
        input: Input,
        limit: Duration,
    ) -> Result<Run, WorkspacesErrorKind> {
        assert_eq!(id, "build");
        if retry {
            return Err(WorkspacesErrorKind::UnsafeToRetry);
        }
        let mut stop = self.stop.subscribe();
        if *stop.borrow() {
            return Err(WorkspacesErrorKind::Other);
        }
        let mut child = Command::new("/bin/bash")
            .args(["-c", script])
            .current_dir(self.path())
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("SHELL", "/bin/sh")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let stdin = match input {
            Input::Interactive => child.stdin.take(),
            Input::Fixed(_) => None,
        };
        let writer = child.stdin.take();
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        let (tx, events) = mpsc::channel(2);
        tokio::spawn(async move {
            let io = async {
                let write = async move {
                    if let (Some(mut writer), Input::Fixed(bytes)) = (writer, input) {
                        writer.write_all(&bytes).await?;
                    }
                    Ok(())
                };
                let (status, ..) = tokio::try_join!(
                    child.wait(),
                    write,
                    drain(stdout, &tx, Frame::Stdout),
                    drain(stderr, &tx, Frame::Stderr),
                )?;
                Ok(status
                    .code()
                    .map_or(WorkspaceExit::Terminated, WorkspaceExit::Code))
            };
            let result = tokio::select! {
                result = io => result,
                _ = stop.changed() => Ok(WorkspaceExit::Terminated),
                _ = tokio::time::sleep(limit) => Ok(WorkspaceExit::TimedOut),
            };
            // Do not let a full event queue hold termination hostage.
            let result = if child.id().is_some() {
                child.kill().await.and(result)
            } else {
                result
            };
            drop(stop);
            let _ = tx.send(result.map(Frame::Exit)).await;
        });
        Ok(Run { stdin, events })
    }
}

async fn drain(
    mut pipe: impl AsyncRead + Unpin,
    tx: &mpsc::Sender<io::Result<Frame>>,
    frame: fn(Vec<u8>) -> Frame,
) -> io::Result<()> {
    let mut bytes = [0; 8192];
    loop {
        let n = pipe.read(&mut bytes).await?;
        if n == 0 {
            return Ok(());
        }
        // A disconnected client isn't a stop request. Continue draining to discard.
        let _ = tx.send(Ok(frame(bytes[..n].to_vec()))).await;
    }
}
