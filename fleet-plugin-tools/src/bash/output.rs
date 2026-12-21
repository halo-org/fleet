use crate::{
    WorkspaceBinding, WorkspacesError, WorkspacesErrorKind,
    types::{WorkspaceCommand, WorkspaceEvent, WorkspaceExit},
    workspace_access,
};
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

pub(super) async fn run(
    workspace: WorkspaceBinding,
    is_retry: bool,
    command: WorkspaceCommand,
    limit: u64,
) -> Result<Output, WorkspacesError> {
    let mut events = workspace_access::exec(workspace, is_retry, command).await?;
    let mut stdout = Capture::default();
    let mut stderr = Capture::default();
    let limit = usize::try_from(limit).unwrap_or(usize::MAX);
    while let Some(event) = events.next().await {
        match event? {
            WorkspaceEvent::Stdout(bytes) => stdout.push(&bytes, limit),
            WorkspaceEvent::Stderr(bytes) => stderr.push(&bytes, limit),
            WorkspaceEvent::Exit(exit) => {
                return Ok(Output {
                    exit,
                    stdout: stdout.finish(),
                    stderr: stderr.finish(),
                });
            }
        }
    }
    Err(WorkspacesError {
        kind: WorkspacesErrorKind::Other,
        message: "workspace stream ended without exit".into(),
    })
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
        let excess = self
            .tail
            .len()
            .saturating_add(tail.len())
            .saturating_sub(limit.div_euclid(2));
        let discard = excess.min(self.tail.len());
        self.tail.drain(..discard);
        let (_, retained) = tail.split_at(excess.saturating_sub(discard));
        self.tail.extend(retained);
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
    fn zero_limit_counts_every_byte() {
        let mut capture = Capture::default();
        capture.push(b"abc", 0);
        capture.push(b"def", 0);

        let output = capture.finish();

        assert_eq!(output.head, b"");
        assert_eq!(output.omitted, 6);
        assert_eq!(output.tail, b"");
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
