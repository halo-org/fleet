//! Runs host plugin commands with and without the process capability.

#![cfg(test)]
#![cfg(unix)]
#![expect(
    clippy::significant_drop_tightening,
    reason = "the registry remains available through execution"
)]

use fleet_core::{Configured, JsonObject};
use fleet_kit::{
    OutputChannel, ProcessEvent, WorkspaceCommand, WorkspaceContext, WorkspaceExit, Workspaces as _,
};
use fleet_wasm::{Wasm, WasmCapabilities, WasmCommand, WasmMount, WasmProcessAccess, WasmRegistry};
use serde_json::json;
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::Command,
};

/// Loads a plugin from `FLEET_TEST_WASM`, or builds the fixtures if unset.
fn module(name: &str) -> Vec<u8> {
    let directory = std::env::var_os("FLEET_TEST_WASM").map_or_else(build, PathBuf::from);
    fs::read(directory.join(format!("{name}.wasm"))).unwrap()
}

fn build() -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let target = root.join("target/process-fixture");
    let output = Command::new(env!("CARGO"))
        .current_dir(root)
        .args([
            "build",
            "--offline",
            "--locked",
            "-p",
            "fleet-plugin-host",
            "--target",
            "wasm32-unknown-unknown",
            "--config",
            "profile.dev.opt-level=1",
        ])
        .arg("--target-dir")
        .arg(&target)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    target.join("wasm32-unknown-unknown/debug")
}

fn command(name: &str) -> WorkspaceCommand {
    WorkspaceCommand {
        id: name.into(),
        program: "/bin/sh".into(),
        args: vec!["-c".into(), format!("echo {name} >> ran")],
        env: BTreeMap::new(),
        cwd: None,
        pipe_stdin: false,
        timeout_ms: Some(5000),
        output_limit: None,
    }
}

#[test]
fn host_workspace_commands() {
    let directory = std::env::temp_dir().join(format!("fleet-process-{}", std::process::id()));
    drop(fs::remove_dir_all(&directory));
    let wasm = Wasm::new().unwrap();
    let component = wasm.compile(&module("fleet_plugin_host")).unwrap();
    let registry = WasmRegistry::new();
    let listed = WasmCommand {
        program: "/bin/sh".into(),
        args: vec!["-c".into(), "echo listed >> ran".into()],
        cwd: Some(directory.to_str().unwrap().into()),
        inherit_env: true,
        env: Vec::new(),
    };
    for (name, process) in [
        ("granted", WasmProcessAccess::Any),
        ("denied", WasmProcessAccess::None),
        ("listed", WasmProcessAccess::Commands(vec![listed])),
    ] {
        let state = directory.join(name);
        fs::create_dir_all(&state).unwrap();
        let capabilities = WasmCapabilities {
            filesystem: vec![
                WasmMount {
                    host_path: directory.clone(),
                    guest_path: directory.to_str().unwrap().into(),
                    read_only: false,
                },
                WasmMount {
                    host_path: state,
                    guest_path: "/state".into(),
                    read_only: false,
                },
            ],
            process,
            ..WasmCapabilities::default()
        };
        let provider = wasm
            .provider(&component, &JsonObject::new(), capabilities)
            .unwrap();
        registry.insert(name, provider).unwrap();
    }
    let context = |name: &str| WorkspaceContext {
        workspace: Configured {
            name: format!("{name}:default").into(),
            config: json!({ "cwd": directory }).as_object().unwrap().clone(),
        },
        agent_id: 1.into(),
        id: 1.into(),
    };

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            for name in ["denied", "granted", "listed"] {
                registry.open(&context(name)).await.unwrap();
            }
            check_grants(&registry, &context).await;
            closed_stdin(&registry, &context("granted")).await;
            tokio::time::timeout(
                core::time::Duration::from_secs(5),
                interactive(&registry, &context("granted")),
            )
            .await
            .unwrap();
            tokio::time::timeout(
                core::time::Duration::from_secs(5),
                backpressure(&registry, &context("granted")),
            )
            .await
            .unwrap();
            counts_only(&registry, &context("granted")).await;
            idle_timeout(&registry, &context("granted")).await;
        });

    let ran = fs::read_to_string(directory.join("ran")).unwrap();
    fs::remove_dir_all(&directory).unwrap();
    assert_eq!(ran, "granted\nlisted\n");
}

async fn check_grants(registry: &WasmRegistry, context: impl Fn(&str) -> WorkspaceContext) {
    let error = registry
        .spawn(&context("denied"), false, &command("denied"))
        .await
        .err()
        .unwrap();
    assert_eq!(error.to_string(), "this provider was not granted process");
    let output = registry
        .spawn(&context("granted"), false, &command("granted"))
        .await
        .unwrap();
    assert_eq!(
        output.next().await.unwrap(),
        ProcessEvent::Exit(WorkspaceExit::Code(0))
    );
    let error = registry
        .spawn(&context("listed"), false, &command("unlisted"))
        .await
        .err()
        .unwrap();
    assert_eq!(
        error.to_string(),
        "this provider was not granted the command /bin/sh"
    );
    let output = registry
        .spawn(&context("listed"), false, &command("listed"))
        .await
        .unwrap();
    assert_eq!(
        output.next().await.unwrap(),
        ProcessEvent::Exit(WorkspaceExit::Code(0))
    );
}

async fn counts_only(registry: &WasmRegistry, context: &WorkspaceContext) {
    let mut cmd = command("counts");
    cmd.args = vec![
        "-c".into(),
        "head -c 524288 /dev/zero; printf err >&2".into(),
    ];
    cmd.output_limit = Some(0);
    let child = registry.spawn(context, false, &cmd).await.unwrap();
    let gaps = [child.next().await.unwrap(), child.next().await.unwrap()];
    assert!(gaps.contains(&ProcessEvent::Omitted(OutputChannel::Stdout, 524_288)));
    assert!(gaps.contains(&ProcessEvent::Omitted(OutputChannel::Stderr, 3)));
    assert_eq!(
        child.next().await.unwrap(),
        ProcessEvent::Exit(WorkspaceExit::Code(0))
    );
}

async fn idle_timeout(registry: &WasmRegistry, context: &WorkspaceContext) {
    let mut cmd = command("idle");
    cmd.args = vec![
        "-c".into(),
        "printf abcdefghi; sleep 0.6; echo late >> ran".into(),
    ];
    cmd.timeout_ms = Some(250);
    cmd.output_limit = Some(5);
    let child = registry.spawn(context, false, &cmd).await.unwrap();
    tokio::time::sleep(core::time::Duration::from_millis(800)).await;
    for event in [
        ProcessEvent::Stdout(b"abc".to_vec()),
        ProcessEvent::Omitted(OutputChannel::Stdout, 4),
        ProcessEvent::Stdout(b"hi".to_vec()),
        ProcessEvent::Exit(WorkspaceExit::TimedOut),
    ] {
        assert_eq!(child.next().await.unwrap(), event);
    }
}

async fn closed_stdin(registry: &WasmRegistry, context: &WorkspaceContext) {
    let mut cmd = command("closed");
    cmd.args = vec!["-c".into(), "test -p /dev/fd/0 && cat".into()];
    let closed = registry.spawn(context, false, &cmd).await.unwrap();
    assert!(closed.send(Some(vec![1])).await.is_err());
    assert_eq!(
        closed.next().await.unwrap(),
        ProcessEvent::Exit(WorkspaceExit::Code(0))
    );
}

async fn interactive(registry: &WasmRegistry, context: &WorkspaceContext) {
    let script = "read name; echo hello-$name; read reply || exit 8; echo $reply; cat; exit 7";
    let mut cmd = command("fixed");
    cmd.pipe_stdin = true;
    cmd.args = vec!["-c".into(), script.into()];
    let fixed = registry.spawn(context, false, &cmd).await.unwrap();
    fixed.send(Some(b"world\n".to_vec())).await.unwrap();
    fixed.send(None).await.unwrap();
    assert_eq!(
        fixed.next().await.unwrap(),
        ProcessEvent::Stdout(b"hello-world\n".to_vec())
    );
    assert_eq!(
        fixed.next().await.unwrap(),
        ProcessEvent::Exit(WorkspaceExit::Code(8))
    );
    drop(fixed);

    cmd.id = "interactive".into();
    cmd.timeout_ms = None;
    let child = registry.spawn(context, false, &cmd).await.unwrap();
    child.send(Some(Vec::new())).await.unwrap();
    child.send(Some(b"world\n".to_vec())).await.unwrap();
    assert_eq!(
        child.next().await.unwrap(),
        ProcessEvent::Stdout(b"hello-world\n".to_vec())
    );
    child.send(Some(b"bye\n".to_vec())).await.unwrap();
    child.send(None).await.unwrap();
    assert_eq!(
        child.next().await.unwrap(),
        ProcessEvent::Stdout(b"bye\n".to_vec())
    );
    assert_eq!(
        child.next().await.unwrap(),
        ProcessEvent::Exit(WorkspaceExit::Code(7))
    );
    assert!(child.send(Some(vec![1])).await.is_err());
}

async fn backpressure(registry: &WasmRegistry, context: &WorkspaceContext) {
    let mut cmd = command("duplex");
    cmd.pipe_stdin = true;
    cmd.args = vec!["-c".into(), "head -c 524288 /dev/zero >&2; cat".into()];
    let child = registry.spawn(context, false, &cmd).await.unwrap();
    let write = async {
        child.send(Some(vec![42; 512 * 1024])).await.unwrap();
        child.send(None).await.unwrap();
    };
    let read = async {
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        loop {
            match child.next().await.unwrap() {
                ProcessEvent::Stdout(bytes) => stdout.extend(bytes),
                ProcessEvent::Stderr(bytes) => stderr.extend(bytes),
                ProcessEvent::Exit(WorkspaceExit::Code(0)) => break,
                other => panic!("unexpected event: {other:?}"),
            }
        }
        assert_eq!(stdout, vec![42; 512 * 1024]);
        assert_eq!(stderr, vec![0; 512 * 1024]);
    };
    futures_util::future::join(write, read).await;

    let early = WorkspaceCommand {
        id: "early".into(),
        // A descendant holds stdin even after the child and both output pipes exit.
        args: vec![
            "-c".into(),
            "exec 3<&0; sleep 3 <&3 >/dev/null 2>&1 & exit 9".into(),
        ],
        ..cmd
    };
    let child = registry.spawn(context, false, &early).await.unwrap();
    let (written, status) = tokio::time::timeout(
        core::time::Duration::from_secs(2),
        futures_util::future::join(child.send(Some(vec![0; 512 * 1024])), child.next()),
    )
    .await
    .unwrap();
    assert!(written.is_err());
    assert_eq!(status.unwrap(), ProcessEvent::Exit(WorkspaceExit::Code(9)));
}
