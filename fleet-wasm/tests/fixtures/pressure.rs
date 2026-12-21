use super::{Fixed, bash, process_path, providers};
use core::{pin::pin, time::Duration};
use fleet_kit::{
    ProcessEvent, WorkspaceAccess as _, WorkspaceCommand, WorkspaceExit, WorkspaceProcess,
};
use fleet_wasm::WasmRegistry;
use futures_util::future::{self, Either};
use serde_json::json;
use std::{
    fs,
    path::{Path, PathBuf},
    time::Instant,
};
use tokio::time::{sleep, timeout};

const MIB: usize = 1024 * 1024;
const CHILDREN: usize = 96;

fn descriptors() -> usize {
    fs::read_dir("/proc/self/fd").unwrap().count()
}

fn sample(label: &str) {
    let status = fs::read_to_string("/proc/self/status").unwrap();
    let rss = status.lines().find(|s| s.starts_with("VmRSS:")).unwrap();
    let stat = fs::read_to_string("/proc/stat").unwrap();
    let steal = stat.split_whitespace().nth(8).unwrap();
    eprintln!(
        "{label}: {} fds, {rss}, VM steal ticks: {steal}",
        descriptors()
    );
}

async fn launch(access: &Fixed, id: String, script: String) -> Box<dyn WorkspaceProcess> {
    let command = WorkspaceCommand {
        id,
        program: "/bin/sh".into(),
        args: vec!["-c".into(), script],
        env: std::collections::BTreeMap::new(),
        cwd: None,
    };
    access
        .spawn(&access.binding, false, &command)
        .await
        .unwrap()
}

async fn echo(access: &Fixed, index: usize, bytes: usize, chunk: usize) -> usize {
    let id = format!("echo-{index}-{bytes}-{chunk}");
    let child = launch(access, id, "exec cat".into()).await;
    let send = async {
        for _ in (0..bytes).step_by(chunk) {
            child.send(Some(vec![42; chunk])).await.unwrap();
        }
        child.send(None).await.unwrap();
    };
    let drain = async {
        let mut received = 0_usize;
        let mut reads = 0_usize;
        loop {
            match child.next().await.unwrap() {
                ProcessEvent::Stdout(data) => {
                    assert!((1..=65536).contains(&data.len()));
                    assert!(data.iter().all(|b| *b == 42));
                    received = received.saturating_add(data.len());
                    reads = reads.saturating_add(1);
                }
                ProcessEvent::Exit(WorkspaceExit::Code(0)) => break,
                event => panic!("unexpected {event:?}"),
            }
        }
        assert_eq!(received, bytes);
        reads
    };
    future::join(send, drain).await.1
}

async fn throughput(access: &Fixed, tools: &WasmRegistry) {
    for (n, size, chunk) in [(1, 64 * MIB, 16384), (16, 4 * MIB, 16384), (1, MIB, 64)] {
        let start = Instant::now();
        let reads = future::join_all((0..n).map(|i| echo(access, i, size, chunk))).await;
        eprintln!(
            "cat {n} x {size} bytes ({chunk}/send, {} reads): {} ms",
            reads.iter().sum::<usize>(),
            start.elapsed().as_millis()
        );
        sample("echo");
    }
    for i in 0..3 {
        let start = Instant::now();
        let output = bash(
            tools,
            &format!("bulk-{i}"),
            json!({"command": "exec head -c 67108864 /dev/zero"}),
        )
        .await;
        assert!(output.contains("Omitted 67108856 bytes"));
        eprintln!("Bash 64 MiB: {} ms", start.elapsed().as_millis());
        sample("Bash");
    }
}

async fn reclaimed(pids: &[PathBuf], baseline: usize) {
    let start = Instant::now();
    timeout(Duration::from_secs(2), async {
        while descriptors() != baseline || pids.iter().any(|p| p.try_exists().unwrap()) {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    eprintln!("reclaimed in {} ms", start.elapsed().as_millis());
    sample("after");
}

async fn blocked(dir: &Path, access: &Fixed, tools: &WasmRegistry, round: usize) {
    let baseline = descriptors();
    let start = Instant::now();
    let children = future::join_all((0..CHILDREN).map(|i| {
        let program = if i.is_multiple_of(2) {
            "dd if=/dev/zero bs=4096 3<&0"
        } else {
            "sleep 60"
        };
        launch(
            access,
            format!("stall-{round}-{i}"),
            format!("echo $$ > {round}-{i}; exec {program}"),
        )
    }))
    .await;
    eprintln!("{CHILDREN} spawns: {} ms", start.elapsed().as_millis());
    sample("launched");
    let blocked = future::join_all(children.iter().enumerate().map(|(i, child)| async move {
        let send = async {
            let result = child.send(Some(vec![1; 256 * 1024])).await;
            panic!("send returned: {result:?}");
        };
        let read = async {
            if !i.is_multiple_of(2) {
                let result = child.next().await;
                panic!("read returned: {result:?}");
            }
        };
        future::join(send, read).await;
    }));
    let watchdog = async {
        sleep(Duration::from_millis(200)).await;
        sample("stalled");
        let mut pids: Vec<_> = (0..CHILDREN)
            .map(|i| process_path(dir, &format!("{round}-{i}")))
            .collect();
        let before = written(&pids);
        let start = Instant::now();
        let output = bash(
            tools,
            &format!("timer-{round}"),
            json!({
                "command": format!("echo $$ > timer-{round}; exec yes"),
                "timeout_ms": 250,
            }),
        )
        .await;
        assert!(output.contains("[timed out]"));
        eprintln!("busy Bash 250 ms: {} ms", start.elapsed().as_millis());
        sleep(Duration::from_millis(500)).await;
        sample("still stalled");
        assert_eq!(written(&pids), before);
        eprintln!("no next: max wchar = {}", before.iter().max().unwrap());
        pids.push(process_path(dir, &format!("timer-{round}")));
        pids
    };
    let pids = match future::select(pin!(blocked), pin!(watchdog)).await {
        Either::Right((pids, _)) => pids,
        Either::Left(_) => unreachable!(),
    };
    drop(children);
    reclaimed(&pids, baseline).await;
}

fn written(pids: &[PathBuf]) -> Vec<usize> {
    let mut counts = Vec::new();
    for path in pids.iter().step_by(2) {
        let io = fs::read_to_string(path.join("io")).unwrap();
        let bytes: usize = io
            .lines()
            .find_map(|s| s.strip_prefix("wchar: "))
            .unwrap()
            .parse()
            .unwrap();
        assert!(
            (8192..=MIB).contains(&bytes),
            "writer advanced {bytes} bytes"
        );
        counts.push(bytes);
    }
    counts
}

async fn paused(dir: &Path, tools: &WasmRegistry) {
    let baseline = descriptors();
    let input = json!({
        "command": "echo $$ > paused; exec dd if=/dev/zero bs=4096",
        "timeout_ms": 300,
    });
    let mut run = pin!(bash(tools, "paused", input));
    timeout(Duration::from_millis(100), &mut run)
        .await
        .unwrap_err();
    let child = process_path(dir, "paused");
    sleep(Duration::from_millis(500)).await;
    let status = fs::read_to_string(child.join("status")).unwrap();
    assert!(!status.contains("State:\tZ"), "paused child already exited");
    let resumed = Instant::now();
    let result = run.await;
    eprintln!(
        "unpolled at 600 ms: child alive, resume: {} ms",
        resumed.elapsed().as_millis()
    );
    assert!(result.contains("[timed out]"));
    reclaimed(&[child], baseline).await;

    let registry = tools.clone();
    let mut owner = tokio::task::JoinSet::new();
    owner.spawn(async move {
        let input = json!({
            "command": "echo $$ > driven; exec dd if=/dev/zero bs=4096",
            "timeout_ms": 300,
        });
        bash(&registry, "driven", input).await
    });
    sleep(Duration::from_millis(600)).await;
    let child = process_path(dir, "driven");
    assert!(!child.try_exists().unwrap(), "driven child outlived timer");
    let result = owner.join_next().await.unwrap().unwrap();
    assert!(result.contains("[timed out]"));
    reclaimed(&[child], baseline).await;

    let registry = tools.clone();
    owner.spawn(async move {
        let input = json!({"command": "echo $$ > abandoned; exec sleep 60"});
        bash(&registry, "abandoned", input).await
    });
    sleep(Duration::from_millis(100)).await;
    let child = process_path(dir, "abandoned");
    assert!(child.exists());
    drop(owner);
    reclaimed(&[child], baseline).await;
}

#[test]
#[ignore = "Linux resource probe; run alone with release plugins"]
fn concurrent_children() {
    let dir = std::env::temp_dir().join(format!("fleet-pressure-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    fs::create_dir(dir.join("state")).unwrap();
    let (tools, access) = providers(&dir);
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            timeout(Duration::from_secs(120), async {
                access.open().await.unwrap();
                sample("warm");
                throughput(&access, &tools).await;
                sleep(Duration::from_millis(50)).await;
                paused(&dir, &tools).await;
                for round in 0..3 {
                    blocked(&dir, &access, &tools, round).await;
                }
                tools.shutdown().await;
            })
            .await
            .unwrap();
        });
    fs::remove_dir_all(dir).unwrap();
}
