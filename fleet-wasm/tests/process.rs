//! Runs host plugin commands with and without the process capability.

#![cfg(test)]
#![cfg(unix)]
#![expect(
    clippy::significant_drop_tightening,
    reason = "the registry remains available through execution"
)]

mod common;
#[path = "fixtures/duplex.rs"]
mod duplex;

use fleet_core::{Configured, JsonObject};
use fleet_kit::{ProcessEvent, WorkspaceCommand, WorkspaceContext, WorkspaceExit, Workspaces as _};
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
            "-p",
            "fleet-wasm-test-worker",
            "-p",
            "fleet-plugin-tools",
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
    }
}

#[test]
fn commands_require_the_process_grant() {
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
            tokio::time::timeout(
                core::time::Duration::from_secs(5),
                interactive(&registry, &context("granted")),
            )
            .await
            .unwrap();
        });

    let ran = fs::read_to_string(directory.join("ran")).unwrap();
    fs::remove_dir_all(&directory).unwrap();
    assert_eq!(ran, "granted\nlisted\n");
}

async fn interactive(registry: &WasmRegistry, context: &WorkspaceContext) {
    let script = "read name; echo hello-$name; read reply || exit 8; echo $reply; cat; exit 7";
    let mut cmd = command("fixed");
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

    // Keep stdin open outside the group until the writer goes away. The leader
    // exits only after the send has started and the new session exists.
    let script = r#"
import os, subprocess, sys
os.read(0, 1)
wait = "import select; p = select.poll(); p.register(0, 0); p.poll(10000)"
subprocess.Popen([sys.executable, "-I", "-c", wait], start_new_session=True,
                 stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
sys.exit(9)
"#;
    let early = WorkspaceCommand {
        id: "early".into(),
        program: "/usr/bin/python3".into(),
        args: vec!["-I".into(), "-c".into(), script.into()],
        ..cmd
    };
    let child = registry.spawn(context, false, &early).await.unwrap();
    let (written, status) =
        futures_util::future::join(child.send(Some(vec![0; 512 * 1024])), child.next()).await;
    assert!(written.is_err());
    assert_eq!(status.unwrap(), ProcessEvent::Exit(WorkspaceExit::Code(9)));
}
