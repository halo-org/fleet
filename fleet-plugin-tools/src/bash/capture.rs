use crate::{
    WorkspaceBinding, WorkspacesError, WorkspacesErrorKind,
    bindings::wasi::clocks::monotonic_clock,
    types::{ProcessEvent, WorkspaceCommand, WorkspaceExit},
    workspace_access,
};
use futures_util::future::{self, Either};
use std::collections::VecDeque;

pub(super) struct Output {
    pub exit: WorkspaceExit,
    pub stdout: CapturedOutput,
    pub stderr: CapturedOutput,
}

pub(super) struct CapturedOutput {
    pub head: Vec<u8>,
    pub omitted: u64,
    pub tail: Vec<u8>,
}

pub(super) struct Run {
    pub command: WorkspaceCommand,
    pub timeout_ms: u64,
    pub output_limit: u64,
}

impl Run {
    pub async fn capture(
        self,
        workspace: WorkspaceBinding,
        is_retry: bool,
    ) -> Result<Output, WorkspacesError> {
        let mut stdout = Capture::default();
        let mut stderr = Capture::default();
        let limit = usize::try_from(self.output_limit).unwrap_or(usize::MAX);
        let id = self.command.id.clone();
        let exit = {
            let run = async {
                let child =
                    workspace_access::spawn(workspace.clone(), is_retry, self.command).await?;
                child.send(None).await.map_err(error)?;
                loop {
                    match child.next().await.map_err(error)? {
                        ProcessEvent::Stdout(data) => stdout.push(&data, limit),
                        ProcessEvent::Stderr(data) => stderr.push(&data, limit),
                        ProcessEvent::Exit(exit) => return Ok::<_, WorkspacesError>(exit),
                    }
                }
            };
            let timeout = monotonic_clock::wait_for(self.timeout_ms.saturating_mul(1_000_000));
            match future::select(Box::pin(run), Box::pin(timeout)).await {
                Either::Left((result, _)) => result?,
                Either::Right(((), pending)) => {
                    drop(pending);
                    workspace_access::cancel(workspace.clone(), id).await?;
                    WorkspaceExit::TimedOut
                }
            }
        };
        Ok(Output {
            exit,
            stdout: stdout.finish(),
            stderr: stderr.finish(),
        })
    }
}

const fn error(message: String) -> WorkspacesError {
    WorkspacesError {
        kind: WorkspacesErrorKind::Other,
        message,
    }
}

#[derive(Default)]
struct Capture {
    head: Vec<u8>,
    omitted: u64,
    tail: VecDeque<u8>,
}

impl Capture {
    fn push(&mut self, bytes: &[u8], limit: usize) {
        let head = limit
            .div_ceil(2)
            .saturating_sub(self.head.len())
            .min(bytes.len());
        let (head, tail) = bytes.split_at(head);
        self.head.extend_from_slice(head);
        self.tail.extend(tail);
        let excess = self.tail.len().saturating_sub(limit.div_euclid(2));
        self.tail.drain(..excess);
        self.omitted = self
            .omitted
            .saturating_add(u64::try_from(excess).unwrap_or(u64::MAX));
    }

    fn finish(self) -> CapturedOutput {
        let mut head = self.head;
        let mut tail = Vec::from(self.tail);
        if self.omitted == 0 {
            head.append(&mut tail);
        }
        CapturedOutput {
            head,
            omitted: self.omitted,
            tail,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_keeps_head_and_tail() {
        let mut capture = Capture::default();
        for chunk in [b"abc".as_slice(), b"defg", b"hij"] {
            capture.push(chunk, 5);
        }

        let output = capture.finish();

        assert_eq!(output.head, b"abc");
        assert_eq!(output.omitted, 5);
        assert_eq!(output.tail, b"ij");
    }

    #[test]
    fn capture_keeps_short_output_in_head() {
        let mut capture = Capture::default();
        capture.push(b"abcd", 5);

        let output = capture.finish();

        assert_eq!(output.head, b"abcd");
        assert_eq!(output.omitted, 0);
        assert_eq!(output.tail, b"");
    }
}
