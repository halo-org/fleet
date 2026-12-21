//! What can another call recover? Exercise today's actual Bash wrapper as the control.

use std::{path::Path, process::Stdio, time::Duration};
use tokio::{io::AsyncReadExt, process::Command, time::timeout};

const BACKGROUND: &str = include_str!("../../../fleet-plugin-tools/src/bash/background.rs");
const LIMIT: Duration = Duration::from_secs(5);

fn wrapper(name: &str) -> &'static str {
    let start = format!("const {name}: &str = r#\"");
    BACKGROUND
        .split_once(&start)
        .unwrap()
        .1
        .split_once("\"#;")
        .unwrap()
        .0
}

fn bash(directory: &Path, command: &str) -> Command {
    let mut bash = Command::new("/bin/bash");
    bash.args(["-c", command, "bash"])
        .current_dir(directory)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    bash
}

async fn read(directory: &Path, command: &str) -> Vec<u8> {
    let output = timeout(LIMIT, bash(directory, command).output())
        .await
        .unwrap()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    output.stdout
}

#[tokio::test]
async fn a_stream_of_the_current_wrapper_would_only_show_a_dot() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut child = bash(root, wrapper("LOG"))
        .args([
            "log",
            "-c",
            r#"
        printf start; printf error >&2
        for i in {1..300}; do [[ -f go ]] && break; sleep .02; done
        [[ -f go ]] || exit 45
        head -c 1048576 /dev/zero; printf end; exit 7
    "#,
        ])
        .spawn()
        .unwrap();
    let mut pipe = child.stdout.take().unwrap();
    assert_eq!(timeout(LIMIT, pipe.read_u8()).await.unwrap().unwrap(), b'.');
    // A fresh call can see bytes even after the wrapper has closed its stdout pipe.
    assert_eq!(
        timeout(LIMIT, pipe.read(&mut [0])).await.unwrap().unwrap(),
        0
    );
    let live = read(
        root,
        r#"
        until [[ $(stat -c %s log/output.log) == 10 ]]; do sleep .02; done
        tail -c 5 log/output.log
    "#,
    )
    .await;
    assert_eq!(live, b"error");
    assert!(child.try_wait().unwrap().is_none());
    std::fs::write(root.join("go"), []).unwrap();
    assert_eq!(
        timeout(LIMIT, child.wait()).await.unwrap().unwrap().code(),
        Some(7)
    );
    drop(child);
    let collected = bash(root, wrapper("COLLECT"))
        .args(["log", "5", "3", "2", "keep"])
        .output()
        .await
        .unwrap();
    assert!(collected.status.success());
    assert_eq!(collected.stdout, b"stand");
    assert_eq!(collected.stderr, b"1048589\n");
    assert_eq!(
        read(root, "dd if=log/output.log bs=1 skip=5 count=5 status=none").await,
        b"error"
    );
    assert_eq!(read(root, "tail -c 3 log/output.log").await, b"end");
}

#[tokio::test]
async fn piping_to_tee_adds_a_wait_for_inherited_fds() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut child = bash(
        root,
        r#"
        {
            bash -c '
                (for i in {1..300}; do [[ -f go ]] && { printf late; exit; }; sleep .02; done) &
                printf early; exit 7
            '
            status=$?
            touch shell_exited
            exit "$status"
        } 2>&1 | tee output.log
        exit "${PIPESTATUS[0]}"
    "#,
    )
    .spawn()
    .unwrap();
    let mut pipe = child.stdout.take().unwrap();
    let mut preview = [0; 5];
    timeout(LIMIT, pipe.read_exact(&mut preview))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&preview, b"early");
    read(root, "until [[ -f shell_exited ]]; do sleep .01; done").await;
    assert!(child.try_wait().unwrap().is_none());
    std::fs::write(root.join("go"), []).unwrap();
    assert_eq!(
        timeout(LIMIT, child.wait()).await.unwrap().unwrap().code(),
        Some(7)
    );
    assert_eq!(read(root, "cat output.log").await, b"earlylate");
}
