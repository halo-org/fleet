//! Describes providers through the setup export with nothing granted.

#![cfg(test)]
#![expect(
    clippy::significant_drop_tightening,
    reason = "the host remains available through the calls"
)]

use core::pin::pin;
use fleet_core::JsonObject;
use fleet_wasm::{
    Wasm, WasmCapabilities, WasmComponent, WasmError, WasmRegistryAccess, WasmRequirements,
};
use futures_util::future::{self, Either};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    process::Command,
};

/// Loads the test worker from `FLEET_TEST_WASM`, or builds it if that is unset.
fn component(wasm: &Wasm) -> WasmComponent {
    let directory = std::env::var_os("FLEET_TEST_WASM").map_or_else(build, PathBuf::from);
    wasm.compile(&std::fs::read(directory.join("fleet_wasm_test_worker.wasm")).unwrap())
        .unwrap()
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

fn run<T>(future: impl Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(future)
}

fn requirements(
    wasm: &Wasm,
    component: &WasmComponent,
    config: Value,
) -> Result<WasmRequirements, WasmError> {
    let Value::Object(config) = config else {
        panic!("config must be an object")
    };
    run(wasm.requirements(component, &config)).map(Option::unwrap)
}

#[test]
fn components_without_setup_describe_nothing() {
    let wasm = Wasm::new().unwrap();
    let component = wasm.compile(b"\0asm\x0d\0\x01\0").unwrap();

    assert!(run(wasm.schema(&component)).unwrap().is_none());
    assert!(
        run(wasm.requirements(&component, &JsonObject::new()))
            .unwrap()
            .is_none()
    );
}

#[test]
fn setup_reads_the_config_with_nothing_granted() {
    let wasm = Wasm::new().unwrap();
    let component = component(&wasm);

    let schema = run(wasm.schema(&component)).unwrap().unwrap();
    assert_eq!(
        Value::Object(schema),
        json!({
            "type": "object",
            "properties": {
                "token": { "type": "string", "writeOnly": true },
            },
        })
    );
    let empty = requirements(&wasm, &component, json!({})).unwrap();
    assert!(empty.workers);
    assert!(!empty.credentials);
    assert_eq!(empty.registry, WasmRegistryAccess::None);
    let token = requirements(&wasm, &component, json!({ "token": "secret" })).unwrap();
    assert!(token.credentials);
    let config = json!({ "requirements": "registry" });
    let registry = requirements(&wasm, &component, config).unwrap();
    assert_eq!(registry.registry, WasmRegistryAccess::Read);
    for (requirements, message) in [
        ("workers", "this provider was not granted workers"),
        ("invalid", "fixture rejects this config"),
    ] {
        let config = json!({ "requirements": requirements });
        let error = self::requirements(&wasm, &component, config).unwrap_err();
        assert_eq!(error.to_string(), message);
    }
}

#[test]
fn computing_calls_yield_and_can_be_dropped() {
    let wasm = Wasm::new().unwrap();
    let component = component(&wasm);
    let spin = json!({ "requirements": "spin", "spin": true })
        .as_object()
        .unwrap()
        .clone();
    let provider = wasm
        .provider(&component, &spin, WasmCapabilities::default())
        .unwrap();

    let requirements = run(async {
        let spinning = future::join(
            wasm.requirements(&component, &spin),
            provider.connections("host"),
        );
        let empty = JsonObject::new();
        let requirements = wasm.requirements(&component, &empty);
        match future::select(pin!(spinning), pin!(requirements)).await {
            Either::Left(_) => panic!("a computing call returned"),
            Either::Right((requirements, _)) => requirements,
        }
    });

    assert!(requirements.unwrap().unwrap().workers);
}
