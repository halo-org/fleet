//! Runs host plugin commands with and without the process capability.

#![cfg(test)]
#![cfg(unix)]
#![expect(
    clippy::significant_drop_tightening,
    reason = "the registry remains available through execution"
)]

use core::time::Duration;
use fleet_core::{Configured, JsonObject};
use fleet_kit::{
    WorkspaceCommand, WorkspaceContext, WorkspaceEvent, WorkspaceExit, Workspaces as _,
};
use fleet_wasm::{Wasm, WasmCapabilities, WasmCommand, WasmMount, WasmProcessAccess, WasmRegistry};
use futures_util::StreamExt as _;
use serde_json::json;
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::Command,
};

/// Loads the host plugin from `FLEET_TEST_WASM`, or builds it if that is unset.
fn module() -> Vec<u8> {
    let directory = std::env::var_os("FLEET_TEST_WASM").map_or_else(build, PathBuf::from);
    fs::read(directory.join("fleet_plugin_host.wasm")).unwrap()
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
        stdin: Vec::new(),
        timeout_ms: 5000,
    }
}

fn host(test: &str) -> (PathBuf, WasmRegistry) {
    let directory =
        std::env::temp_dir().join(format!("fleet-process-{test}-{}", std::process::id()));
    drop(fs::remove_dir_all(&directory));
    let wasm = Wasm::new().unwrap();
    let component = wasm.compile(&module()).unwrap();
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
    (directory, registry)
}

fn context(directory: &Path, name: &str) -> WorkspaceContext {
    WorkspaceContext {
        workspace: Configured {
            name: format!("{name}:default").into(),
            config: json!({ "cwd": directory }).as_object().unwrap().clone(),
        },
        agent_id: 1.into(),
        id: 1.into(),
    }
}

#[test]
fn commands_require_the_process_grant() {
    let (directory, registry) = host("grant");
    let context = |name| context(&directory, name);
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            for name in ["denied", "granted", "listed"] {
                registry.open(&context(name)).await.unwrap();
            }
            let error = registry
                .exec(&context("denied"), false, &command("denied"))
                .await
                .err()
                .unwrap();
            assert_eq!(error.to_string(), "this provider was not granted process");
            let mut output = registry
                .exec(&context("granted"), false, &command("granted"))
                .await
                .unwrap();
            assert_eq!(
                output.next().await.unwrap().unwrap(),
                WorkspaceEvent::Exit(WorkspaceExit::Code(0))
            );
            let error = registry
                .exec(&context("listed"), false, &command("unlisted"))
                .await
                .err()
                .unwrap();
            assert_eq!(
                error.to_string(),
                "this provider was not granted the command /bin/sh"
            );
            let mut output = registry
                .exec(&context("listed"), false, &command("listed"))
                .await
                .unwrap();
            assert_eq!(
                output.next().await.unwrap().unwrap(),
                WorkspaceEvent::Exit(WorkspaceExit::Code(0))
            );
        });

    let ran = fs::read_to_string(directory.join("ran")).unwrap();
    fs::remove_dir_all(&directory).unwrap();
    assert_eq!(ran, "granted\nlisted\n");
}

#[test]
fn exec_streams_with_backpressure_and_enforces_the_deadline() {
    let (directory, registry) = host("stream");
    let context = context(&directory, "granted");
    let mut command = command("pipes");
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            registry.open(&context).await.unwrap();
            command.stdin = (0..=255).cycle().take(256 * 1024).collect();
            let script = "printf x
while [ ! -f go ]; do sleep .01; done
head -c 4194304 /dev/zero >&2
touch done
cat
exit 7";
            command.args = vec!["-c".into(), script.into()];
            let mut events = registry.exec(&context, false, &command).await.unwrap();
            let first = events.next().await.unwrap().unwrap();
            assert_eq!(first, WorkspaceEvent::Stdout(vec![b'x']));
            fs::write(directory.join("go"), []).unwrap();
            tokio::time::sleep(Duration::from_millis(150)).await;
            assert!(!directory.join("done").exists());
            let mut stdout = Vec::new();
            let mut stderr = 0_usize;
            let exit = loop {
                match events.next().await.unwrap().unwrap() {
                    WorkspaceEvent::Stdout(bytes) => stdout.extend(bytes),
                    WorkspaceEvent::Stderr(bytes) => {
                        assert!(bytes.iter().all(|&byte| byte == 0));
                        stderr = stderr.saturating_add(bytes.len());
                    }
                    WorkspaceEvent::Exit(exit) => break exit,
                }
            };
            assert!(events.next().await.is_none());
            assert_eq!(exit, WorkspaceExit::Code(7));
            assert_eq!(stdout, command.stdin);
            assert_eq!(stderr, 4 * 1024 * 1024);
            assert!(directory.join("done").exists());

            command.id = "blocked".into();
            command.stdin.clear();
            command.args = vec!["-c".into(), "exec cat /dev/zero".into()];
            command.timeout_ms = 200;
            let mut events = registry.exec(&context, false, &command).await.unwrap();
            tokio::time::sleep(Duration::from_millis(400)).await;
            let first = events.next().await.unwrap().unwrap();
            assert!(matches!(first, WorkspaceEvent::Stdout(_)));
            let last = events.next().await.unwrap().unwrap();
            assert_eq!(last, WorkspaceEvent::Exit(WorkspaceExit::TimedOut));
        });
    fs::remove_dir_all(directory).unwrap();
}
