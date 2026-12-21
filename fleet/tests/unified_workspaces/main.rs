//! Offline ownership and grant probes. No API keys or HTTP capability.

#![cfg(test)]
#![expect(
    clippy::significant_drop_tightening,
    reason = "registries live through the operations under test"
)]

mod fake;
mod sprites;

use core::assert_matches;
use fake::Fake;
use fleet_core::{Configured, JsonObject, ModelContext, ModelResponseChunk, Models as _};
use fleet_kit::WorkspaceContext;
use fleet_wasm::{Wasm, WasmCapabilities, WasmComponent, WasmRegistry, WasmWorkspaceAccess};
use futures_util::StreamExt as _;
use serde_json::json;
use std::{
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, OnceLock},
};

fn run(future: impl Future<Output = ()>) {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(future);
}

fn module(wasm: &Wasm, name: &str) -> WasmComponent {
    static PLUGINS: OnceLock<PathBuf> = OnceLock::new();
    let dir = PLUGINS
        .get_or_init(|| std::env::var_os("FLEET_TEST_WASM").map_or_else(build, PathBuf::from));
    wasm.compile(&std::fs::read(dir.join(format!("{name}.wasm"))).unwrap())
        .unwrap()
}

fn build() -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let target = root.join("target/workspace-fixture");
    let output = Command::new(env!("CARGO"))
        .current_dir(root)
        .args([
            "build",
            "--offline",
            "--locked",
            "--target",
            "wasm32-unknown-unknown",
            "--config",
            "profile.dev.opt-level=1",
            "-p",
            "fleet-wasm-test-worker",
            "-p",
            "fleet-plugin-host",
            "-p",
            "fleet-plugin-sprites",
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

fn model(
    wasm: &Wasm,
    component: &WasmComponent,
    workspace_access: Option<WasmWorkspaceAccess>,
) -> WasmRegistry {
    let registry = WasmRegistry::new();
    let provider = wasm
        .provider(
            component,
            &JsonObject::new(),
            WasmCapabilities {
                workspace_access,
                ..WasmCapabilities::default()
            },
        )
        .unwrap();
    registry.insert("personal", provider).unwrap();
    registry
}

fn context(agent: u128) -> ModelContext {
    ModelContext {
        model: Configured {
            name: "personal:probe".into(),
            config: JsonObject::new(),
        },
        agent_id: agent.into(),
        system_prompt: String::new(),
        tools: Vec::new(),
        role_extensions: serde_json::from_value(json!({"fleet.workspace":{"name":"host:default"}}))
            .unwrap(),
    }
}

#[test]
fn model_generation_borrows_one_private_workspace_across_agents() {
    let wasm = Wasm::new().unwrap();
    let component = module(&wasm, "fleet_wasm_test_worker");
    let vm = Arc::new(Fake::default());
    let id = 3.into();
    let grant = WasmWorkspaceAccess::generation(fleet_workspaces::ProviderWorkspace::new(
        vm.clone(),
        "dev:default".into(),
        id,
        "personal".into(),
    ));
    let registry = model(&wasm, &component, Some(grant));
    run(async {
        let denied = model(&wasm, &component, None);
        let generate = async |registry: &WasmRegistry, agent| {
            let context = context(agent);
            let mut stream = core::pin::pin!(registry.generate(&context, None, &[]));
            stream.next().await.unwrap()
        };
        let error = generate(&denied, 1).await.unwrap_err();
        assert_eq!(
            error.to_string(),
            "this provider was not granted workspace access"
        );
        fleet_core::Models::get(&registry, &context(1).model.name)
            .await
            .unwrap();
        registry
            .compact(&context(1), None, &[], None)
            .await
            .unwrap();
        assert!(vm.opened.lock().unwrap().is_empty());
        for agent in [1, 2] {
            let end = generate(&registry, agent).await.unwrap();
            assert_matches!(end, ModelResponseChunk::ResponseEnd(_));
        }
    });
    let target = WorkspaceContext::private("dev:default".into(), id, "personal".into());
    assert_eq!(*vm.opened.lock().unwrap(), [target.clone(), target.clone()]);
    let ran = vm.ran.lock().unwrap().clone();
    assert_eq!(ran.len(), 2);
    for (context, command) in ran {
        assert_eq!(context, target);
        assert_eq!(command.env["TOKEN"], r#"{"connection":"github"}"#);
    }
    let expected = ["write state", "read state", "cancel absent"]
        .into_iter()
        .cycle()
        .take(6)
        .map(|op| (target.clone(), op.to_owned()))
        .collect::<Vec<_>>();
    assert_eq!(*vm.operations.lock().unwrap(), expected);
    assert!(vm.released.lock().unwrap().is_empty());
}
