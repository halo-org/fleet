//! Offline ownership and grant probes. No API keys or HTTP capability.

#![cfg(test)]
#![expect(
    clippy::significant_drop_tightening,
    reason = "catalog guards and registries live through the operations under test"
)]

mod fake;
mod host;
#[cfg(unix)]
mod recovery;
#[cfg(unix)]
mod sealed;
mod sprites;

use core::assert_matches;
use fake::Fake;
use fleet_core::{Configured, JsonObject, ModelContext, ModelResponseChunk, Models as _};
use fleet_kit::{WorkspaceAccess as _, WorkspaceContext};
use fleet_wasm::{Wasm, WasmCapabilities, WasmComponent, WasmRegistry, WasmWorkspaceAccess};
use futures_util::StreamExt as _;
use host::{Approval, Backend, Failure, Host, Records};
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
            "fleet-plugin-tools",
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

fn approval(version: &str) -> Approval {
    Approval {
        provider: "dev".into(),
        version: version.into(),
    }
}

fn backend<W>(workspaces: W, version: &str, scope: &str) -> Backend<W> {
    Backend {
        workspaces,
        publication: approval(version),
        scope: scope.into(),
    }
}

#[test]
fn no_role_settings_or_self_grant() {
    for extra in [
        json!({"agent_id":"1"}),
        json!({"id":"1"}),
        json!({"sprite":"team"}),
        json!({"env":{"TOKEN":{"connection":"github"}}}),
        json!({"config":{}}),
    ] {
        let mut value = json!({"provider":"dev","version":"7"});
        value
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        assert!(serde_json::from_value::<Approval>(value).is_err());
    }
    let host = Host::new(Records::default(), backend((), "7", "org-a"));
    assert_matches!(host.access("personal").map(drop), Err(Failure::Denied));
    assert_matches!(
        host.publish("dev", "cli", approval("7")),
        Err(Failure::Denied)
    );
    assert_matches!(
        host.publish("personal", "cli", approval("6")),
        Err(Failure::BackendChanged)
    );
    host.replace_backend(backend((), "7", "")).unwrap();
    assert_matches!(
        host.publish("personal", "cli", approval("7")),
        Err(Failure::Denied)
    );
}

#[test]
fn reapproval_preserves_identity_but_never_redirects_a_grant() {
    run(async {
        let vm = Arc::new(Fake::default());
        let host = Host::new(Records::default(), backend(vm.clone(), "7", "org-a"));
        let id = host.publish("personal", "cli", approval("7")).unwrap();
        let old = host.access("personal").unwrap();
        let view = old.open().await.unwrap();
        assert_matches!(host.revoke("personal"), Err(Failure::Busy));
        drop(view);
        host.replace_backend(backend(vm.clone(), "8", "org-a"))
            .unwrap();
        assert_matches!(old.open().await.map(drop), Err(Failure::BackendChanged));
        assert_eq!(host.publish("personal", "cli", approval("8")).unwrap(), id);
        assert_matches!(old.open().await.map(drop), Err(Failure::Denied));
        let saved = host.snapshot();
        drop(host);

        let host = Host::new(
            serde_json::from_slice(&saved).unwrap(),
            backend(vm.clone(), "8", "org-a"),
        );
        let current = host.access("personal").unwrap();
        drop(current.open().await.unwrap());
        let opened = vm.opened.lock().unwrap().clone();
        assert_eq!(opened[0], opened[1]);
        assert_ne!(host.publish("work", "cli", approval("8")).unwrap(), id);
        let other = Arc::new(Fake::default());
        host.replace_backend(backend(other.clone(), "8", "org-b"))
            .unwrap();
        assert_matches!(current.open().await.map(drop), Err(Failure::BackendChanged));
        let new = host.publish("personal", "cli", approval("8")).unwrap();
        assert_ne!(id, new);
        assert_ne!(
            new,
            host.publish("personal", "different", approval("8"))
                .unwrap()
        );
        assert_matches!(
            host.purge(id, &approval("8")).await,
            Err(Failure::BackendChanged)
        );
        assert!(other.opened.lock().unwrap().is_empty());
        assert!(other.released.lock().unwrap().is_empty());
    });
}

#[test]
fn explicit_cleanup_retries_the_detached_target_without_opening() {
    run(async {
        let vm = Arc::new(Fake::default());
        let host = Host::new(Records::default(), backend(vm.clone(), "7", "org-a"));
        let id = host.publish("personal", "cli", approval("7")).unwrap();
        assert_matches!(host.purge(id, &approval("7")).await, Err(Failure::Denied));
        host.revoke("personal").unwrap();
        assert!(vm.released.lock().unwrap().is_empty());
        *vm.fail_release.lock().unwrap() = true;
        assert_matches!(
            host.purge(id, &approval("7")).await,
            Err(Failure::Release(_))
        );
        let saved = host.snapshot();
        drop(host);

        let host = Host::new(
            serde_json::from_slice(&saved).unwrap(),
            backend(vm.clone(), "8", "org-a"),
        );
        let new = host.publish("personal", "cli", approval("8")).unwrap();
        assert_ne!(id, new);
        *vm.fail_release.lock().unwrap() = false;
        assert_matches!(
            host.purge(id, &approval("7")).await,
            Err(Failure::BackendChanged)
        );
        host.purge(id, &approval("8")).await.unwrap();
        assert_matches!(host.purge(id, &approval("8")).await, Err(Failure::Denied));
        let target = WorkspaceContext::private("dev:default".into(), id, "personal".into());
        assert_eq!(*vm.released.lock().unwrap(), [target.clone(), target]);
        assert!(vm.opened.lock().unwrap().is_empty());
    });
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
    let host = Host::new(Records::default(), backend(vm.clone(), "7", "org-a"));
    let id = host.publish("personal", "cli", approval("7")).unwrap();
    let grant = WasmWorkspaceAccess::generation(host.access("personal").unwrap());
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
        host.revoke("personal").unwrap();
        let error = generate(&registry, 1).await.unwrap_err();
        assert_eq!(error.to_string(), "environment grant is not active");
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
