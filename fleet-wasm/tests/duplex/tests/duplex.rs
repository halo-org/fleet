//! Exercises the duplex model component on Fleet's Wasmtime host.

#![cfg(test)]
#![cfg(any(target_os = "linux", target_os = "macos"))]

use core::{assert_matches, time::Duration};
use fleet_core::{
    Configured, ContentBlock, JsonObject, MessageOrigin, ModelContext, ModelInput, ModelOutput,
    ModelResponseChunk as Chunk, Models,
};
use fleet_wasm::{
    Wasm, WasmCapabilities, WasmCommand, WasmComponent, WasmProcessAccess, WasmRegistry,
};
use futures_util::StreamExt as _;
use serde_json::json;
use std::{
    fs::{self, File},
    path::Path,
    process::Command,
    sync::OnceLock,
};
use tokio::time;

fn component() -> &'static (Wasm, WasmComponent) {
    static COMPONENT: OnceLock<(Wasm, WasmComponent)> = OnceLock::new();
    COMPONENT.get_or_init(|| {
        let target = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../target/duplex-fixture");
        let output = Command::new(env!("CARGO"))
            .args([
                "build",
                "--offline",
                "--locked",
                "-p",
                "fleet-wasm-test-duplex",
                "--target",
                "wasm32-unknown-unknown",
                "--config",
                "profile.dev.opt-level=1",
                "--target-dir",
            ])
            .arg(&target)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let bytes =
            fs::read(target.join("wasm32-unknown-unknown/debug/fleet_wasm_test_duplex.wasm"))
                .unwrap();
        let wasm = Wasm::new().unwrap();
        let component = wasm.compile(&bytes).unwrap();
        (wasm, component)
    })
}

fn command(dir: &Path) -> WasmCommand {
    WasmCommand {
        program: "/usr/bin/python3".into(),
        args: vec!["-I".into(), "-c".into(), include_str!("../child.py").into()],
        cwd: Some(dir.to_str().unwrap().into()),
        inherit_env: false,
        env: vec![],
    }
}

fn registry(dir: &Path, allowed: WasmCommand) -> WasmRegistry {
    let (wasm, component) = component();
    let command = command(dir);
    let config = json!({
        "program": command.program,
        "args": command.args,
        "cwd": command.cwd,
    });
    let provider = wasm
        .provider(
            component,
            config.as_object().unwrap(),
            WasmCapabilities {
                workers: true,
                process: WasmProcessAccess::Commands(vec![allowed]),
                ..WasmCapabilities::default()
            },
        )
        .unwrap();
    let registry = WasmRegistry::new();
    registry.insert("local", provider).unwrap();
    registry
}

fn run(future: impl Future<Output = ()>) {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            time::timeout(Duration::from_secs(15), future)
                .await
                .unwrap();
        });
}

fn context() -> ModelContext {
    ModelContext {
        model: Configured {
            name: "local:echo".into(),
            config: JsonObject::new(),
        },
        agent_id: 1.into(),
        system_prompt: String::new(),
        tools: Vec::new(),
        role_extensions: JsonObject::new(),
    }
}

fn prompt(text: &str) -> [ModelInput; 1] {
    [ModelInput::User(
        MessageOrigin::Client,
        vec![ContentBlock::Text(text.into())],
    )]
}

fn group_running(dir: &Path) {
    assert_matches!(
        File::open(dir.join("pid")).unwrap().try_lock(),
        Err(fs::TryLockError::WouldBlock)
    );
}

async fn group_stopped(dir: &Path) {
    let file = File::open(dir.join("pid")).unwrap();
    time::timeout(Duration::from_secs(2), async {
        loop {
            match file.try_lock() {
                Ok(()) => break,
                Err(fs::TryLockError::WouldBlock) => time::sleep(Duration::from_millis(10)).await,
                Err(fs::TryLockError::Error(error)) => panic!("lock failed: {error}"),
            }
        }
    })
    .await
    .expect("leader and descendant release the lock");
}

#[test]
fn two_generates_stream_from_one_child_until_shutdown() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let registry = registry(dir, command(dir));
    let context = context();
    run(async {
        let model = Models::get(&registry, &context.model.name)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(model.name, context.model.name);
        let mut pid = None;
        let large = "λ\n".repeat(64 * 1024);
        for (count, text) in [(1, "hello"), (2, large.as_str())] {
            let input = prompt(text);
            let mut stream = core::pin::pin!(registry.generate(&context, None, &input));
            let start = stream.next().await.unwrap().unwrap();
            assert_eq!(start, Chunk::TextStart(0));
            let prefix = stream.next().await.unwrap().unwrap();
            let pid = pid.get_or_insert_with(|| fs::read_to_string(dir.join("pid")).unwrap());
            let prefix_text = format!("{}/{count}:", pid.trim());
            assert_eq!(prefix, Chunk::TextDelta(0, prefix_text.clone()));
            group_running(dir);
            assert!(!dir.join("eof").exists());
            eprintln!(
                "{prefix_text} first delta received, releasing {} bytes",
                text.len()
            );
            fs::write(dir.join(format!("resume-{count}")), []).unwrap();

            let delta = stream.next().await.unwrap().unwrap();
            assert_eq!(delta, Chunk::TextDelta(0, text.into()));
            let output = ModelOutput::Text(prefix_text + text);
            let end = stream.next().await.unwrap().unwrap();
            assert_eq!(end, Chunk::OutputEnd(0, output.clone()));
            let Chunk::ResponseEnd(response) = stream.next().await.unwrap().unwrap() else {
                panic!("missing response end");
            };
            assert_eq!(response.output, [output]);
            assert!(stream.next().await.is_none());
        }
        time::timeout(Duration::from_secs(4), registry.shutdown())
            .await
            .expect("clean shutdown before forced worker drop");
        group_stopped(dir).await;
        assert!(dir.join("eof").exists());
        let error = registry
            .generate(&context, None, &prompt("late"))
            .boxed()
            .next()
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(error.to_string(), "worker provider is shutting down");
    });
}

async fn abandon_reply(registry: &WasmRegistry, dir: &Path) {
    let context = context();
    let input = prompt("blocked");
    let mut stream = core::pin::pin!(registry.generate(&context, None, &input));
    let start = stream.next().await.unwrap().unwrap();
    assert_eq!(start, Chunk::TextStart(0));
    let prefix = stream.next().await.unwrap().unwrap();
    let pid = fs::read_to_string(dir.join("pid")).unwrap();
    assert_eq!(prefix, Chunk::TextDelta(0, format!("{}/1:", pid.trim())));
}

#[test]
fn dropping_one_provider_only_stops_its_own_group() {
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    let first = registry(a.path(), command(a.path()));
    let second = registry(b.path(), command(b.path()));
    run(async move {
        abandon_reply(&first, a.path()).await;
        abandon_reply(&second, b.path()).await;
        group_running(a.path());
        drop(first);
        group_stopped(a.path()).await;
        group_running(b.path());
        drop(second);
        group_stopped(b.path()).await;
    });
}

#[test]
fn shutdown_cleans_up_a_worker_blocked_after_the_caller_leaves() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let registry = registry(dir, command(dir));
    run(async {
        abandon_reply(&registry, dir).await;
        group_running(dir);
        let start = time::Instant::now();
        registry.shutdown().await;
        assert!(start.elapsed() >= Duration::from_secs(5));
        eprintln!(
            "blocked worker shutdown took {} ms",
            start.elapsed().as_millis()
        );
        group_stopped(dir).await;
        assert!(!dir.join("eof").exists());
    });
}

#[test]
fn a_partial_reply_fails_and_the_next_call_gets_a_fresh_child() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let registry = registry(dir, command(dir));
    run(async {
        let gate = dir.join("resume-1");
        fs::write(&gate, b"exit").unwrap();
        let context = context();
        let input = prompt("interrupted");
        let mut stream = core::pin::pin!(registry.generate(&context, None, &input));
        let start = stream.next().await.unwrap().unwrap();
        assert_eq!(start, Chunk::TextStart(0));
        let prefix = stream.next().await.unwrap().unwrap();
        assert_matches!(prefix, Chunk::TextDelta(0, _));
        let error = stream.next().await.unwrap().unwrap_err();
        eprintln!("child exited mid-response: {error}");
        assert!(stream.next().await.is_none());
        group_stopped(dir).await;

        fs::write(gate, []).unwrap();
        let chunks = registry
            .generate(&context, None, &prompt("new request"))
            .collect::<Vec<_>>()
            .await;
        let pid = fs::read_to_string(dir.join("pid")).unwrap();
        let Ok(Chunk::ResponseEnd(response)) = chunks.last().unwrap() else {
            panic!("fresh child did not finish the reply");
        };
        assert_eq!(
            response.output,
            [ModelOutput::Text(format!("{}/1:new request", pid.trim()))]
        );
        registry.shutdown().await;
        group_stopped(dir).await;
    });
}

#[test]
fn mismatched_argv_cannot_start_the_child() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let mut allowed = command(dir);
    allowed.args.push("extra".into());
    let registry = registry(dir, allowed);
    run(async {
        let result = registry
            .generate(&context(), None, &prompt("denied"))
            .boxed()
            .next()
            .await
            .unwrap();
        let error = result.unwrap_err();
        assert_eq!(
            error.to_string(),
            "this provider was not granted the command /usr/bin/python3"
        );
        registry.shutdown().await;
        assert!(!dir.join("pid").exists());
    });
}
