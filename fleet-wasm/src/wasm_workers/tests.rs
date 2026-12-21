use super::*;
use crate::{Wasm, WasmCapabilities, WasmEnvironment, WasmRegistry};
use core::assert_matches;
use fleet_core::{Configured, ContentBlock, JsonObject, PromptContext, PromptOutput, Prompts as _};
use serde_json::json;
use std::{
    path::{Path, PathBuf},
    process::Command,
    sync::OnceLock,
};

#[cfg(target_os = "linux")]
mod login;

fn run<T>(future: impl Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            tokio::time::timeout(Duration::from_secs(15), future)
                .await
                .unwrap()
        })
}

/// Loads the worker from `FLEET_TEST_WASM`, or builds it if that is unset.
fn component(wasm: &Wasm) -> crate::WasmComponent {
    static BYTES: OnceLock<Vec<u8>> = OnceLock::new();
    let bytes = BYTES.get_or_init(|| {
        let directory = std::env::var_os("FLEET_TEST_WASM").map_or_else(build, PathBuf::from);
        std::fs::read(directory.join("fleet_wasm_test_worker.wasm")).unwrap()
    });
    wasm.compile(bytes).unwrap()
}

fn build() -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let target = root.join("target/worker-fixture");
    let output = Command::new(env!("CARGO"))
        .current_dir(root)
        .args([
            "build",
            "--offline",
            "--locked",
            "-p",
            "fleet-wasm-test-worker",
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

fn provider(wasm: &Wasm, component: &crate::WasmComponent) -> crate::WasmProvider {
    wasm.provider(
        component,
        &JsonObject::new(),
        WasmCapabilities {
            workers: true,
            ..WasmCapabilities::default()
        },
    )
    .unwrap()
}

fn registry(provider: crate::WasmProvider) -> WasmRegistry {
    let registry = WasmRegistry::new();
    registry.insert("test", provider).unwrap();
    registry
}

fn context(config: JsonObject) -> PromptContext {
    PromptContext {
        prompt: Configured {
            name: "test:echo".into(),
            config,
        },
        agent_id: 1.into(),
    }
}

async fn echo(provider: &WasmRegistry, text: &str) -> String {
    render(provider, context(JsonObject::new()), text).await
}

async fn render(provider: &WasmRegistry, context: PromptContext, text: &str) -> String {
    let input = json!({ "text": text }).as_object().unwrap().clone();
    let response = provider.render(&context, &input).await.unwrap();
    let PromptOutput::Assistant(blocks) = response.output.first().unwrap() else {
        panic!("expected assistant output")
    };
    let ContentBlock::Text(text) = blocks.first().unwrap() else {
        panic!("expected text")
    };
    text.clone()
}

#[cfg(target_os = "linux")]
async fn wait_for_exit(pid: u32) {
    tokio::time::timeout(Duration::from_secs(4), async {
        while Path::new(&format!("/proc/{pid}")).exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn reconnect_to_worker_owned_child() {
    async fn call(registry: &WasmRegistry, name: &str, text: &str) -> String {
        let seconds = if name == "abandoned" { 2 } else { 10 };
        let config = json!({ "interactive_seconds": seconds });
        let mut context = context(config.as_object().unwrap().clone());
        context.prompt.name = format!("test:{name}").into();
        render(registry, context, text).await
    }

    async fn start(registry: &WasmRegistry, name: &str) -> u32 {
        let challenge = call(registry, name, "start").await;
        let pid = challenge
            .trim_end()
            .strip_prefix("challenge:")
            .unwrap()
            .parse()
            .unwrap();
        assert!(Path::new(&format!("/proc/{pid}")).exists());
        pid
    }

    let wasm = Wasm::new().unwrap();
    let component = component(&wasm);
    let load = || {
        let command = crate::WasmCommand {
            program: "/bin/sh".into(),
            args: vec![
                "-c".into(),
                include_str!("../../tests/worker/challenge.sh").into(),
            ],
            cwd: None,
            inherit_env: false,
            env: Vec::new(),
        };
        let capabilities = WasmCapabilities {
            workers: true,
            process: crate::WasmProcessAccess::Commands(vec![command]),
            ..WasmCapabilities::default()
        };
        wasm.provider(&component, &JsonObject::new(), capabilities)
            .unwrap()
    };
    let registry = registry(load());
    run(async {
        let pid = start(&registry, "session").await;
        let reply = format!("reply:{pid}");
        let wrong = call(&registry, "other", &reply).await;
        assert_eq!(wrong, "no session");
        let result = call(&registry, "session", &reply).await;
        assert_eq!(result, format!("accepted:{pid}\n"));
        wait_for_exit(pid).await;

        let abandoned = start(&registry, "abandoned").await;
        wait_for_exit(abandoned).await;

        let old = start(&registry, "reload").await;
        let replaced = registry.insert("test", load()).unwrap().unwrap();
        replaced.shutdown().await;
        wait_for_exit(old).await;
        let stale = call(&registry, "reload", &format!("reply:{old}")).await;
        assert_eq!(stale, "no session");
        registry.shutdown().await;
    });
}

#[test]
fn fresh_calls_share_private_workers_and_stream_with_backpressure() {
    let wasm = Wasm::new().unwrap();
    let component = component(&wasm);
    let first = provider(&wasm, &component);
    let second = provider(&wasm, &component);
    let alias = registry(first.clone());
    let first = registry(first);
    let second = registry(second);

    run(async {
        let mut replies: [String; 2] = future::join(echo(&first, "hello"), echo(&alias, "hello"))
            .await
            .into();
        replies.sort();
        assert_eq!(
            replies,
            ["1:{\"text\":\"hello\"}", "2:{\"text\":\"hello\"}"]
        );
        let separate = echo(&second, "separate").await;
        assert_eq!(separate, "1:{\"text\":\"separate\"}");

        let text = "x".repeat(256 * 1024);
        let mut replies: [String; 2] = future::join(echo(&first, &text), echo(&alias, &text))
            .await
            .into();
        replies.sort();
        assert_eq!(
            replies,
            [
                format!("3:{{\"text\":\"{text}\"}}"),
                format!("4:{{\"text\":\"{text}\"}}")
            ]
        );

        first.shutdown().await;
        second.shutdown().await;
    });
}

#[test]
fn calls_in_flight_finish_on_replaced_providers() {
    let wasm = Wasm::new().unwrap();
    let component = component(&wasm);
    let provider = registry(provider(&wasm, &component));

    run(async {
        assert_eq!(echo(&provider, "first").await, "1:{\"text\":\"first\"}");
        let (reply, replaced) = future::join(echo(&provider, "second"), async {
            provider.insert("test", self::provider(&wasm, &component))
        })
        .await;
        assert_eq!(reply, "2:{\"text\":\"second\"}");
        assert_eq!(echo(&provider, "third").await, "1:{\"text\":\"third\"}");

        replaced.unwrap().unwrap().shutdown().await;
        assert_eq!(echo(&provider, "fourth").await, "2:{\"text\":\"fourth\"}");
        provider.remove("test").unwrap().shutdown().await;
        let error = provider
            .render(&context(JsonObject::new()), &JsonObject::new())
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "prompt test:echo was not found");
    });
}

#[test]
fn providers_without_the_grant_load_but_cannot_connect() {
    let wasm = Wasm::new().unwrap();
    let component = component(&wasm);
    let denied = wasm
        .provider(&component, &JsonObject::new(), WasmCapabilities::default())
        .unwrap();
    let denied = registry(denied);
    let granted = registry(provider(&wasm, &component));

    run(async {
        let error = denied
            .render(&context(JsonObject::new()), &JsonObject::new())
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "this provider was not granted workers");
        let reply = echo(&granted, "ready").await;
        assert_eq!(reply, "1:{\"text\":\"ready\"}");
        granted.shutdown().await;
    });
}

#[test]
fn failed_startup_and_conflicting_initialization_are_reported() {
    let wasm = Wasm::new().unwrap();
    let component = component(&wasm);
    let provider = registry(provider(&wasm, &component));

    run(async {
        let failed = context(json!({ "fail": true }).as_object().unwrap().clone());
        let error = provider
            .render(&failed, &JsonObject::new())
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "fixture startup failure");

        echo(&provider, "ready").await;
        let different = context(json!({ "different": true }).as_object().unwrap().clone());
        let error = provider
            .render(&different, &JsonObject::new())
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "worker initialization does not match the existing worker"
        );
        provider.shutdown().await;
    });
}

#[test]
fn dropping_a_call_closes_its_connection_and_retirement_is_atomic() {
    let mut config = wasmtime::Config::new();
    config.wasm_component_model_async(true);
    let engine = wasmtime::Engine::new(&config).unwrap();
    let listener = Listener::new();
    let connections = Arc::new(Semaphore::new(1));
    let client = listener.connect(&connections).unwrap().unwrap();
    let state = client.state().clone();
    let mut store = WasmState::new(WasmEnvironment::default(), None).into_store(&engine);
    store.data_mut().table().push(client).unwrap();

    run(async {
        let server = listener.accept().await.unwrap();
        assert!(!listener.try_retire());
        drop(store);
        let closed = server.state().closed().await;
        closed.unwrap();
        assert!(!state.is_open());
        assert!(listener.try_retire());
        let connection = listener.connect(&connections).unwrap();
        assert!(connection.is_none());
        let connection = listener.accept().await;
        assert!(connection.is_none());
    });
}

#[test]
fn shutdown_stops_uncooperative_workers_and_prevents_restart() {
    let wasm = Wasm::new().unwrap();
    let component = component(&wasm);
    let provider = registry(provider(&wasm, &component));

    run(async {
        let spin = context(json!({ "spin": true }).as_object().unwrap().clone());
        let (result, ()) = future::join(provider.render(&spin, &JsonObject::new()), async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            provider.shutdown().await;
        })
        .await;
        let error = result.unwrap_err();
        assert_eq!(error.to_string(), "worker did not stop within five seconds");
        let result = provider
            .render(&context(JsonObject::new()), &JsonObject::new())
            .await;
        assert_matches!(result, Err(_));
    });
}
