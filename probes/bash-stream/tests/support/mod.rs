pub mod exec;
mod runtime;

use exec::{Frame, Input, Run, Workspace};
use fleet_core::{ContentBlock, ToolContext, ToolEvent, ToolOutput};
use fleet_kit::{TaskStatus, TaskWait, WorkspaceExit, WorkspacesErrorKind};
use fleet_store::Store;
use futures_util::{
    StreamExt,
    stream::{self, BoxStream},
};
use std::{convert::Infallible, sync::Mutex, time::Duration};
use tokio::{io::AsyncWriteExt, process::ChildStdin};

pub const LIMIT: Duration = Duration::from_secs(5);
const KEEP: usize = 64;

#[derive(Clone, Copy)]
pub enum Background {
    After(Duration),
    Prompt,
    Ready,
}

#[derive(Clone, Copy, Default)]
pub enum Loss {
    #[default]
    None,
    BeforeDetach,
    AfterDetach,
}

pub struct Probe {
    pub store: Store,
    pub workspace: Workspace,
    pub command: &'static str,
    pub background: Background,
    pub timeout: Duration,
    pub loss: Loss,
    pub declared_async: bool,
    pub cancel: bool,
    // Deliberately extra tool-side state. One writer for this agent and call only.
    writer: Mutex<Option<ChildStdin>>,
}

type Events<'a> = BoxStream<'a, Result<ToolEvent, Infallible>>;

pub fn text(message: impl Into<String>, is_error: bool) -> ToolOutput {
    ToolOutput {
        content: vec![ContentBlock::Text(message.into())],
        structured_content: None,
        is_error,
    }
}

fn output<'a>(message: impl Into<String>, is_error: bool) -> Events<'a> {
    stream::iter([Ok(ToolEvent::Output(text(message, is_error)))]).boxed()
}

#[derive(Default)]
pub struct Capture {
    pub total: usize,
    bytes: Vec<u8>,
}

impl Capture {
    pub fn push(&mut self, bytes: &[u8]) {
        self.total += bytes.len();
        self.bytes.extend_from_slice(bytes);
        if self.bytes.len() > KEEP {
            self.bytes.drain(KEEP / 2..self.bytes.len() - KEEP / 2);
        }
    }

    pub fn render(&self) -> String {
        if self.total <= KEEP {
            return String::from_utf8_lossy(&self.bytes).into_owned();
        }
        let (head, tail) = self.bytes.split_at(KEEP / 2);
        format!(
            "{}[omitted {} bytes]{}",
            String::from_utf8_lossy(head),
            self.total - KEEP,
            String::from_utf8_lossy(tail)
        )
    }

    async fn read(&mut self, run: &mut Run) -> Option<WorkspaceExit> {
        match run
            .events
            .recv()
            .await
            .expect("missing terminal frame")
            .unwrap()
        {
            Frame::Stdout(bytes) => self.push(&bytes),
            Frame::Stderr(bytes) => panic!("unexpected wrapper stderr: {bytes:?}"),
            Frame::Exit(exit) => return Some(exit),
        }
        None
    }

    fn result(&self, exit: WorkspaceExit) -> ToolOutput {
        text(
            format!("{} [{exit:?}]", self.render()),
            exit != WorkspaceExit::Code(0),
        )
    }
}

impl Probe {
    pub fn new(command: &'static str, background: Background) -> Self {
        Self {
            store: Store::memory().unwrap(),
            workspace: Workspace::new(),
            command,
            background,
            timeout: LIMIT,
            loss: Loss::None,
            declared_async: false,
            cancel: false,
            writer: Mutex::default(),
        }
    }

    async fn bash(&self, ctx: &ToolContext, retry: bool) -> Events<'_> {
        let id = &ctx.call_id;
        let calls = self.store.tool_call_access(ctx.agent_id, id.clone());
        calls.bind("compile").await.unwrap();
        let state = self.store.tool_access_scope(ctx.agent_id, id.clone());
        let saved = state.state().await.unwrap();
        if !retry {
            state.checkpoint(b"build", &[], 512).await.unwrap();
        }
        let input = match self.background {
            Background::Prompt => Input::Interactive,
            _ => Input::Fixed(Vec::new()),
        };
        let command = format!("exec 2>&1; {}", self.command);
        let mut run = match self
            .workspace
            .exec(id.as_ref(), retry, &command, input, self.timeout)
        {
            Ok(run) => run,
            Err(WorkspacesErrorKind::UnsafeToRetry) => {
                let saved = String::from_utf8(saved.unwrap()).unwrap();
                let repeat = saved
                    .strip_prefix("build\n")
                    .map(|preview| Ok(ToolEvent::Detached(text(preview, false))));
                return stream::iter(repeat)
                    .chain(output("may have run", true))
                    .boxed();
            }
            Err(error) => panic!("unexpected dispatch error: {error}"),
        };
        let mut capture = Capture::default();
        let until_detach = async {
            match self.background {
                Background::After(delay) if !delay.is_zero() => tokio::time::sleep(delay).await,
                Background::After(_) => (),
                _ => std::future::pending().await,
            }
        };
        tokio::pin!(until_detach);
        loop {
            tokio::select! {
                biased;
                _ = &mut until_detach => break,
                exit = capture.read(&mut run) => {
                    if let Some(exit) = exit {
                        return stream::iter([Ok(ToolEvent::Output(capture.result(exit)))]).boxed();
                    }
                    match self.background {
                        Background::Ready if capture.bytes.ends_with(b"READY") => break,
                        Background::Prompt if capture.bytes.ends_with(b"? ") => break,
                        _ => (),
                    }
                }
            }
        }
        *self.writer.lock().unwrap() = run.stdin.take();
        let preview = format!("compile: {}", capture.render());
        state
            .checkpoint(format!("build\n{preview}").as_bytes(), &[], 512)
            .await
            .unwrap();
        let detach = stream::iter([Ok(ToolEvent::Detached(text(preview, false)))]);
        match self.loss {
            Loss::BeforeDetach => stream::empty().boxed(),
            Loss::AfterDetach => detach.boxed(),
            Loss::None => detach
                .chain(stream::once(async move {
                    loop {
                        if let Some(exit) = capture.read(&mut run).await {
                            self.writer.lock().unwrap().take();
                            return Ok(ToolEvent::Output(capture.result(exit)));
                        }
                    }
                }))
                .boxed(),
        }
    }

    async fn follow_up(&self, ctx: &ToolContext, reply: Option<&str>, retry: bool) -> Events<'_> {
        let calls = self
            .store
            .tool_call_access(ctx.agent_id, ctx.call_id.clone());
        loop {
            let state = calls
                .state(None, &["compile".into()], &Default::default())
                .await
                .unwrap();
            let TaskStatus::Pending(id) = &state.task_handles["compile"] else {
                assert_eq!(
                    state.task_handles["compile"],
                    TaskStatus::Completed("build".into())
                );
                return output("finished", false);
            };
            assert_eq!(id.as_ref(), "build");
            if let Some(reply) = reply {
                if retry {
                    return output("input may have arrived", true);
                }
                let mut pipe = self.writer.lock().unwrap().take().expect("live route");
                pipe.write_all(reply.as_bytes()).await.unwrap();
                drop(pipe);
                return output("written, not acknowledged", false);
            }
            if self.cancel {
                calls
                    .interrupt("cancel", std::slice::from_ref(id))
                    .await
                    .unwrap();
            }
            calls
                .wait(state.revision, TaskWait::All(vec![id.clone()]))
                .await
                .unwrap();
        }
    }
}
