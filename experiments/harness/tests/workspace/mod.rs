use core::{convert::Infallible, future, time::Duration};
use fleet_core::Configured;
use fleet_kit::{
    Workspace, WorkspaceCommand, WorkspaceContext, WorkspaceExit, WorkspaceName, WorkspaceOutput,
    WorkspaceWrite, Workspaces,
};
use harness_experiment::{Binding, Harness, Mode};
use std::{
    collections::HashSet,
    fs,
    io::{Read as _, Write as _},
    net::Shutdown,
    os::unix::net::UnixStream,
    path::PathBuf,
    sync::Mutex,
};
use tempfile::TempDir;
use tokio::sync::Notify;

#[derive(Default, Debug)]
pub struct Counts {
    pub opens: usize,
    pub writes: usize,
    pub installed: usize,
    pub execs: usize,
    pub stdin: usize,
    pub stdout: usize,
}

pub enum Fault {
    None,
    LoseSecond,
    SleepAfterPreview,
}

pub struct Host {
    home: TempDir,
    context: WorkspaceContext,
    ids: Mutex<HashSet<String>>,
    pub counts: Mutex<Counts>,
    pub replies: Mutex<Vec<serde_json::Value>>,
    pub fault: Fault,
    pub lost: Notify,
    pub stub: Option<WorkspaceOutput>,
    pub mode: Mode,
}

impl Host {
    pub fn new() -> Self {
        Self {
            home: tempfile::tempdir_in("/tmp").unwrap(),
            context: WorkspaceContext {
                workspace: Configured {
                    name: "private:default".into(),
                    config: Default::default(),
                },
                agent_id: 1.into(),
                id: 42.into(),
            },
            ids: Mutex::default(),
            counts: Mutex::default(),
            replies: Mutex::default(),
            fault: Fault::None,
            lost: Notify::new(),
            stub: None,
            mode: Mode::Resident,
        }
    }

    pub fn provider(&self) -> Harness<&Self> {
        Harness {
            workspace: Binding::new(self, self.context.clone()),
            mode: self.mode,
        }
    }

    pub fn empty(&self) -> bool {
        fs::read_dir(self.home.path()).unwrap().next().is_none()
    }

    pub fn package(&self) -> PathBuf {
        fs::read_dir(self.home.path().join(".fleet/harness"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path()
    }

    pub fn children(&self) -> usize {
        fs::read_to_string(self.package().join("children"))
            .unwrap()
            .lines()
            .count()
    }

    pub fn socket(&self) -> PathBuf {
        self.package().join("run/sock")
    }

    pub fn stop(&self, request: &[u8]) -> std::io::Result<()> {
        let mut socket = UnixStream::connect(self.socket())?;
        socket.set_read_timeout(Some(Duration::from_secs(4)))?;
        socket.write_all(request)?;
        socket.shutdown(Shutdown::Write)?;
        assert_eq!(socket.read(&mut [0])?, 0);
        Ok(())
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        if self.home.path().join(".fleet/harness").is_dir() {
            let _ = self.stop(b"shutdown");
        }
    }
}

impl Workspaces for Host {
    type Error = Infallible;

    async fn open(&self, context: &WorkspaceContext) -> Result<(), Infallible> {
        assert_eq!(context, &self.context);
        self.counts.lock().unwrap().opens += 1;
        Ok(())
    }

    async fn write(
        &self,
        context: &WorkspaceContext,
        file: &WorkspaceWrite,
    ) -> Result<(), Infallible> {
        assert_eq!(context, &self.context);
        assert!(file.create_parents && file.expected.is_none());
        let path = self.home.path().join(&file.path);
        let parent = path.parent().unwrap();
        fs::create_dir_all(parent).unwrap();
        let mut tmp = tempfile::NamedTempFile::new_in(parent).unwrap();
        tmp.write_all(&file.content).unwrap();
        tmp.persist(path).unwrap();
        let mut counts = self.counts.lock().unwrap();
        counts.writes += 1;
        counts.installed += file.content.len();
        Ok(())
    }

    async fn exec(
        &self,
        context: &WorkspaceContext,
        is_retry: bool,
        command: &WorkspaceCommand,
    ) -> Result<WorkspaceOutput, Infallible> {
        assert_eq!(context, &self.context);
        assert!(!is_retry);
        assert!(self.ids.lock().unwrap().insert(command.id.clone()));
        if let Some(output) = &self.stub {
            return Ok(output.clone());
        }
        let output = sprite::run(self.home.path(), context.id.into(), command).await;
        {
            let mut counts = self.counts.lock().unwrap();
            counts.execs += 1;
            counts.stdin += command.stdin.len();
            counts.stdout += output.stdout.head.len();
        }
        if output.exit == WorkspaceExit::Code(78) {
            return Ok(output);
        }
        assert_eq!(
            output.exit,
            WorkspaceExit::Code(0),
            "{}",
            String::from_utf8_lossy(&output.stderr.head)
        );
        let count = {
            let mut replies = self.replies.lock().unwrap();
            replies.push(serde_json::from_slice(&output.stdout.head).unwrap());
            replies.len()
        };
        match self.fault {
            Fault::LoseSecond if count == 2 => {
                self.lost.notify_one();
                future::pending::<()>().await;
            }
            Fault::SleepAfterPreview if count == 2 => {
                assert_eq!(self.replies.lock().unwrap()[1]["type"], "preview");
                self.stop(b"poweroff").unwrap();
            }
            _ => {}
        }
        Ok(output)
    }

    async fn get(&self, _: &WorkspaceName) -> Result<Option<Workspace>, Infallible> {
        unreachable!()
    }

    async fn release(&self, _: &WorkspaceContext) -> Result<(), Infallible> {
        unreachable!()
    }

    async fn read(&self, _: &WorkspaceContext, _: &str, _: u64) -> Result<Vec<u8>, Infallible> {
        unreachable!()
    }

    async fn cancel(&self, _: &WorkspaceContext, _: &str) -> Result<(), Infallible> {
        unreachable!()
    }
}
