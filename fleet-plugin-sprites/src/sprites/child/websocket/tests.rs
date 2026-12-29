//! Script the WebSocket host at the message boundary.

#![expect(
    clippy::unnecessary_wraps,
    reason = "script messages and faults in the same sequence"
)]

use super::*;
use crate::{
    WorkspaceExit,
    bindings::fleet::providers::websockets::{CloseStatus, Rejection},
};
use core::{cell::RefCell, future::ready, task::Poll};
use futures_util::FutureExt as _;
use std::collections::VecDeque;

const VERSION: &str = "2026-12-01";
const INFO: &str = r#"{"type":"session_info","session_id":"s&=+","tty":false}"#;
const SEED: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

type Frame = Result<Message, Fault>;

#[derive(Default)]
struct Peer {
    urls: Vec<String>,
    writes: Vec<(usize, Vec<u8>)>,
    frames: VecDeque<Frame>,
    reject: Option<Fault>,
    rotated: bool,
    now: u64,
}

thread_local! {
    static PEER: RefCell<Peer> = RefCell::default();
}

pub(super) mod monotonic_clock {
    pub fn now() -> u64 {
        super::PEER.with_borrow(|peer| peer.now)
    }

    pub async fn wait_for(duration: u64) {
        let until = now().saturating_add(duration);
        super::future::poll_fn(|_| {
            if now() >= until {
                super::Poll::Ready(())
            } else {
                super::Poll::Pending
            }
        })
        .await;
    }
}

pub(super) fn key() -> impl Future<Output = Result<String, WorkspacesError>> {
    ready(Ok(PEER.with_borrow(|peer| {
        if peer.rotated { "rotated" } else { "test" }.to_owned()
    })))
}

pub(super) struct Socket(usize);

pub(super) fn connect(
    url: String,
    headers: Vec<(String, String)>,
) -> impl Future<Output = Result<Socket, Fault>> {
    let headers = headers
        .into_iter()
        .collect::<std::collections::BTreeMap<_, _>>();
    assert_eq!(headers["sprites-api-version"], VERSION);
    assert_eq!(headers["authorization"], "Bearer test");
    ready(PEER.with_borrow_mut(|peer| {
        peer.urls.push(url);
        peer.reject.take().map_or(Ok(Socket(peer.urls.len())), Err)
    }))
}

impl Socket {
    pub(super) async fn send(&self, data: Option<Message>) -> Result<(), Fault> {
        let Some(Message::Binary(bytes)) = data else {
            panic!()
        };
        let block = bytes == b"\0block";
        let fail = bytes == b"\0fail";
        PEER.with_borrow_mut(|peer| peer.writes.push((self.0, bytes)));
        if block {
            future::pending::<()>().await;
        }
        if fail {
            return Err(Fault::Transport);
        }
        Ok(())
    }

    pub(super) async fn receive(&self) -> Frame {
        future::poll_fn(|_| {
            PEER.with_borrow_mut(|peer| peer.frames.pop_front().map_or(Poll::Pending, Poll::Ready))
        })
        .await
    }
}

fn run<T>(future: impl Future<Output = T>) -> T {
    future.now_or_never().unwrap()
}

fn frames(frames: impl IntoIterator<Item = Frame>) {
    PEER.with_borrow_mut(|peer| peer.frames.extend(frames));
}

fn info() -> Frame {
    Ok(Message::Text(INFO.into()))
}

fn stdout(data: &str) -> Frame {
    Ok(Message::Binary([&[1], data.as_bytes()].concat()))
}

fn close(code: u16) -> Frame {
    Err(Fault::Closed(Some(CloseStatus {
        code,
        reason: "secret".into(),
    })))
}

fn records(lines: &[&str]) -> String {
    use core::fmt::Write as _;
    let mut digest = SEED.to_owned();
    let mut output = String::new();
    for line in lines {
        digest = format!("{:x}", Sha256::digest(format!("{digest}{line}\n")));
        writeln!(output, "{digest} {line}").unwrap();
    }
    output
}

fn sprite() -> Sprite {
    Sprite::new("dev".into(), Some(VERSION.into()))
}

fn launch() -> Exec {
    PEER.set(Peer::default());
    frames([info(), stdout(&format!("ready {SEED}\n"))]);
    run(sprite().launch_session(VERSION, Vec::new(), Stdin::piped(true, None))).unwrap()
}

#[test]
fn resumes_partial_records_without_replaying_launch_or_input() {
    let exec = launch();
    run(exec.send(Some(b"bundle"))).unwrap();
    let data = records(&["1 YQ==", ".", "2 Yg==", "exit 17"]);
    let split = data.find("Yg==").unwrap() + 2;
    let (before, after) = data.split_at(split);
    frames([
        stdout(before),
        Err(Fault::Transport),
        info(),
        stdout(after),
        Ok(Message::Binary(vec![3, 0])),
    ]);

    assert!(matches!(run(exec.next()).unwrap(), ProcessEvent::Stdout(s) if s == b"a"));
    assert!(matches!(run(exec.next()).unwrap(), ProcessEvent::Stderr(s) if s == b"b"));
    run(exec.send(None)).unwrap();
    assert!(matches!(
        run(exec.next()).unwrap(),
        ProcessEvent::Exit(WorkspaceExit::Code(17))
    ));
    let peer = PEER.take();
    assert_eq!(peer.urls.len(), 2);
    assert!(peer.urls[0].contains("/exec?cmd=bash&cmd=-c&cmd="));
    let offset = format!("ready {SEED}\n{before}").len();
    assert_eq!(
        peer.urls[1],
        format!("wss://api.sprites.dev/v1/sprites/dev/exec?id=s%26%3D%2B&output_offset={offset}")
    );
    assert!(peer.writes[0].1.ends_with(b"reattach"));
    assert_eq!(peer.writes[1..], [(1, b"\0bundle".to_vec()), (2, vec![4])]);
}

#[test]
fn a_heartbeat_proves_continuity_but_does_not_reset_the_attempt_limit() {
    for code in [1012, 1013] {
        let exec = launch();
        let data = records(&["."; 8]);
        let (first, second) = data.split_at(records(&["."; 7]).len());
        frames([close(code), info()]);
        let mut read = Box::pin(exec.next());
        for heartbeat in first.split_inclusive('\n') {
            frames([stdout(heartbeat)]);
            assert!(read.as_mut().now_or_never().is_none());
            PEER.with_borrow_mut(|peer| peer.now = peer.now.saturating_add(10 * SECOND));
        }
        frames([
            Err(Fault::Transport),
            info(),
            stdout(second),
            Err(Fault::Transport),
        ]);
        let error = run(read).unwrap_err();
        assert!(error.contains("transport failed"), "{error}");
        let peer = PEER.take();
        assert_eq!(peer.urls.len(), 3);
        let offset = format!("ready {SEED}\n{first}").len();
        assert!(peer.urls[2].ends_with(&format!("output_offset={offset}")));
    }
}

#[test]
fn rejects_wrong_session_before_accepting_input() {
    for frame in [
        Ok(Message::Text(INFO.replace("s&=+", "other"))),
        Ok(Message::Text(INFO.replace("false", "true"))),
        Ok(Message::Text("{}".into())),
        stdout("unexpected"),
    ] {
        let exec = launch();
        frames([close(1012), frame, stdout(&records(&["1 YQ=="]))]);
        let error = run(exec.next()).unwrap_err();
        assert!(error.contains("reattach failed"), "{error}");
        assert!(!error.contains("secret") && !error.contains("s&=+"));
        assert!(run(exec.send(Some(b"more"))).is_err());
        let peer = PEER.take();
        assert_eq!(peer.urls.len(), 2);
        assert_eq!(peer.writes.len(), 1);
    }
}

#[test]
fn rejects_gaps_and_duplicate_records_even_when_the_session_matches() {
    let first = records(&["1 YQ=="]);
    let skipped = records(&["1 YQ==", ".", "exit 0"]);
    for replay in [first.as_str(), skipped.rsplit_once(".\n").unwrap().1] {
        let exec = launch();
        frames([
            stdout(&first),
            Err(Fault::Transport),
            info(),
            stdout(replay),
        ]);
        assert!(matches!(run(exec.next()).unwrap(), ProcessEvent::Stdout(_)));
        assert!(run(exec.next()).unwrap_err().contains("discontinuous"));
        assert!(run(exec.send(None)).is_err());
    }
}

#[test]
fn default_and_timed_pipes_keep_the_original_protocol() {
    for stdin in [Stdin::piped(false, None), Stdin::piped(true, Some(5000))] {
        frames([info(), stdout("ready\n1 YQ==\n"), Err(Fault::Transport)]);
        let exec = run(sprite().launch_session(VERSION, Vec::new(), stdin)).unwrap();
        assert!(matches!(run(exec.next()).unwrap(), ProcessEvent::Stdout(s) if s == b"a"));
        assert!(run(exec.next()).is_err());
        let peer = PEER.take();
        assert!(peer.writes[0].1.ends_with(b"piped"));
        assert_eq!(peer.urls.len(), 1);
    }
}

#[test]
fn never_reattaches_before_ready_or_after_exit() {
    frames([info(), Err(Fault::Transport)]);
    assert!(run(sprite().launch_session(VERSION, Vec::new(), Stdin::Reattach)).is_err());
    assert_eq!(PEER.take().urls.len(), 1);
    let exec = launch();
    frames([stdout(&records(&["exit 0"])), Err(Fault::Transport)]);
    assert!(run(exec.next()).is_err());
    assert_eq!(PEER.take().urls.len(), 1);
}

#[test]
fn never_reattaches_on_ambiguous_or_terminal_failures() {
    for failure in [
        close(1000),
        close(1008),
        close(1011),
        Err(Fault::Closed(None)),
        Err(Fault::Timeout),
        Err(Fault::TooLarge),
        info(),
        stdout("bad\n"),
        Ok(Message::Binary(vec![3, 0])),
    ] {
        let exec = launch();
        frames([failure]);
        let error = run(exec.next()).unwrap_err();
        assert!(!error.contains("secret"));
        assert_eq!(PEER.take().urls.len(), 1);
    }
}

#[test]
fn a_changed_credential_prevents_reattachment() {
    let exec = launch();
    PEER.with_borrow_mut(|peer| peer.rotated = true);
    frames([Err(Fault::Transport)]);
    assert!(run(exec.next()).unwrap_err().contains("credential changed"));
    assert_eq!(PEER.take().urls.len(), 1);
}

#[test]
fn never_reattaches_during_or_after_an_interrupted_send_or_eof() {
    for data in [b"block", b"fail".as_slice()] {
        let exec = launch();
        let input = [vec![0; 32768], data.to_vec()].concat();
        let mut write = Box::pin(exec.send(Some(&input)));
        assert!(!matches!(write.as_mut().now_or_never(), Some(Ok(()))));
        frames([Err(Fault::Transport)]);
        assert!(run(exec.next()).unwrap_err().contains("stdin not idle"));
        assert_eq!(PEER.take().urls.len(), 1);
    }
    let exec = launch();
    run(exec.send(None)).unwrap();
    frames([Err(Fault::Transport)]);
    assert!(run(exec.next()).is_err());
    assert_eq!(PEER.take().urls.len(), 1);
}

#[test]
fn one_deadline_includes_greeting_and_partial_replay() {
    let exec = launch();
    frames([Err(Fault::Transport)]);
    let mut read = Box::pin(exec.next());
    assert!(read.as_mut().now_or_never().is_none());
    PEER.with_borrow_mut(|peer| peer.now = 15 * SECOND);
    frames([info(), stdout("partial")]);
    assert!(read.as_mut().now_or_never().is_none());
    assert!(run(exec.send(Some(b"busy"))).is_err());
    PEER.with_borrow_mut(|peer| peer.now = 20 * SECOND);
    assert!(run(read).unwrap_err().contains("reattach timed out"));
    assert_eq!(PEER.take().writes.len(), 1);
}

#[cfg(target_os = "linux")]
#[test]
fn cancellation_stops_the_original_supervisor_during_reattach() {
    use std::{
        io::{BufRead as _, BufReader, Write as _},
        process::{Command, Stdio},
    };

    let start = |bootstrap: &str, write: usize| {
        let mut process = Command::new("bash")
            .args(["-c", bootstrap])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        PEER.with_borrow(|peer| {
            let data = peer.writes[write].1.strip_prefix(&[0]).unwrap();
            process.stdin.as_mut().unwrap().write_all(data).unwrap();
        });
        process
    };
    let key = format!("{:032x}-{:064x}", std::process::id(), 1);
    let header = crate::exec::body(
        crate::exec::Command {
            id: key.clone(),
            program: "sleep".into(),
            args: vec!["10".into()],
            env: vec![],
            stdin: vec![],
            timeout_ms: None,
            output_limit: 0,
        },
        "/",
    )
    .unwrap();
    let sprite = sprite();
    frames([info()]);
    let mut launch = Box::pin(sprite.launch_session(VERSION, header, Stdin::Reattach));
    assert!(launch.as_mut().now_or_never().is_none());
    let mut process = start(START, 0);
    let mut output = BufReader::new(process.stdout.take().unwrap());
    let mut ready = String::new();
    output.read_line(&mut ready).unwrap();
    frames([stdout(&ready), Err(Fault::Transport), info()]);
    let exec = run(launch).unwrap();
    let mut read = Box::pin(exec.next());
    assert!(read.as_mut().now_or_never().is_none());

    frames([info(), Ok(Message::Binary(vec![3, 0]))]);
    run(sprite.cancel_session(VERSION, &key)).unwrap();
    assert!(start(STOP, 1).wait_with_output().unwrap().status.success());
    assert!(process.wait().unwrap().success());
    std::fs::remove_dir(format!("/tmp/fleet-exec-{key}.stop")).unwrap();
    let mut exit = String::new();
    output.read_line(&mut exit).unwrap();
    frames([stdout(&exit), Ok(Message::Binary(vec![3, 0]))]);
    assert!(matches!(
        run(read).unwrap(),
        ProcessEvent::Exit(WorkspaceExit::Code(137))
    ));
    assert_eq!(PEER.take().urls.len(), 3);
}

#[test]
fn absent_session_is_an_error_and_cancellation_still_uses_an_independent_exec() {
    let exec = launch();
    frames([Err(Fault::Transport)]);
    PEER.with_borrow_mut(|peer| {
        peer.reject = Some(Fault::Rejected(Rejection {
            status: 404,
            challenge: None,
        }));
    });
    assert!(run(exec.next()).unwrap_err().contains("HTTP 404"));
    drop(exec);
    frames([info(), Ok(Message::Binary(vec![3, 0]))]);
    run(sprite().cancel_session(VERSION, "key")).unwrap();
    let peer = PEER.take();
    assert_eq!(peer.urls.len(), 3);
    assert!(peer.urls[2].ends_with(&query(&[("cmd", STOP)])));
    assert_eq!(peer.writes.len(), 3);
    assert!(peer.writes[1].1.ends_with(b"\0key\0"));
    assert_eq!(peer.writes[2], (3, vec![4]));
}
