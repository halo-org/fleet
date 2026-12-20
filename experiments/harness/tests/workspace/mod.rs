use core::{convert::Infallible, time::Duration};
use fleet_core::Configured;
use fleet_kit::{
    CapturedOutput, WorkspaceAccess, WorkspaceBinding, WorkspaceCommand, WorkspaceContext,
    WorkspaceExit, WorkspaceOutput, WorkspaceWrite,
};
use serde_json::Value;
use std::{
    fs,
    io::{BufRead as _, BufReader, Write as _},
    os::unix::net::UnixStream,
    process::{Child, Command, Stdio},
    sync::Mutex,
};
use tempfile::TempDir;
use tokio::{io::AsyncWriteExt as _, sync::Notify, time::timeout};

pub struct Host {
    directory: TempDir,
    supervisor: Child,
    pub replies: Mutex<Vec<Value>>,
    pub requests: Mutex<Vec<Value>>,
    pub pause_at: usize,
    pub paused: Notify,
    pub release: Notify,
    pub stub: Option<WorkspaceOutput>,
}

impl Host {
    pub fn callbacks(&self) -> Vec<Value> {
        let path = self.directory.path().join("callbacks.jsonl");
        if !path.try_exists().unwrap() {
            return vec![];
        }
        fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    pub fn history(&self) -> Vec<Value> {
        self.requests.lock().unwrap().last().unwrap()["action"]["history"]
            .as_array()
            .unwrap()
            .clone()
    }

    pub fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        for name in ["host.py", "fake.py"] {
            fs::copy(name, directory.path().join(name)).unwrap();
        }
        let mut supervisor = Command::new("python3")
            .args(["-I", "host.py", "serve"])
            .current_dir(directory.path())
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut ready = String::new();
        BufReader::new(supervisor.stdout.take().unwrap())
            .read_line(&mut ready)
            .unwrap();
        assert_eq!(ready, "ready\n");
        Self {
            directory,
            supervisor,
            replies: Mutex::default(),
            requests: Mutex::default(),
            pause_at: 0,
            paused: Notify::new(),
            release: Notify::new(),
            stub: None,
        }
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        if UnixStream::connect(self.directory.path().join("harness.sock"))
            .and_then(|mut socket| socket.write_all(b"shutdown"))
            .is_err()
        {
            let _ = self.supervisor.kill();
        }
        self.supervisor.wait().unwrap();
    }
}

impl WorkspaceAccess for &Host {
    type Error = Infallible;

    async fn open(&self) -> Result<WorkspaceBinding, Infallible> {
        Ok(WorkspaceBinding {
            context: WorkspaceContext {
                workspace: Configured {
                    name: "private".into(),
                    config: Default::default(),
                },
                agent_id: 1.into(),
                id: 1.into(),
            },
            directory: None,
        })
    }

    async fn exec(
        &self,
        _: &WorkspaceBinding,
        is_retry: bool,
        command: &WorkspaceCommand,
    ) -> Result<WorkspaceOutput, Infallible> {
        assert!(!is_retry);
        if let Some(output) = &self.stub {
            return Ok(output.clone());
        }
        self.requests
            .lock()
            .unwrap()
            .push(serde_json::from_slice(&command.stdin).unwrap());
        let mut child = tokio::process::Command::new(&command.program)
            .args(&command.args)
            .current_dir(self.directory.path())
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let output = timeout(Duration::from_millis(command.timeout_ms), async {
            child
                .stdin
                .take()
                .unwrap()
                .write_all(&command.stdin)
                .await
                .unwrap();
            child.wait_with_output().await.unwrap()
        })
        .await
        .unwrap();
        assert!(output.status.success());
        assert!(output.stdout.len() as u64 <= command.output_limit);
        let count = {
            let mut replies = self.replies.lock().unwrap();
            replies.push(serde_json::from_slice(&output.stdout).unwrap());
            replies.len()
        };
        if self.pause_at == count {
            self.paused.notify_one();
            self.release.notified().await;
        }
        Ok(WorkspaceOutput {
            exit: WorkspaceExit::Code(0),
            stdout: CapturedOutput {
                head: output.stdout,
                ..Default::default()
            },
            stderr: CapturedOutput::default(),
        })
    }

    async fn read(&self, _: &WorkspaceBinding, _: &str, _: u64) -> Result<Vec<u8>, Infallible> {
        unreachable!()
    }

    async fn write(&self, _: &WorkspaceBinding, _: &WorkspaceWrite) -> Result<(), Infallible> {
        unreachable!()
    }

    async fn cancel(&self, _: &WorkspaceBinding, _: &str) -> Result<(), Infallible> {
        unreachable!()
    }
}
