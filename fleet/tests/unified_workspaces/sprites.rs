//! Offline probe through the real Wasm registry and Sprites plugin.

use core::{convert::Infallible, future::ready};
use fleet_core::{Configured, Error as _, JsonObject, Models as _};
use fleet_kit::{
    Credential, Credentials, WorkspaceActor, WorkspaceCommand, WorkspaceContext,
    WorkspaceResolvers, WorkspaceWrite, Workspaces, WorkspacesErrorKind,
};
use fleet_wasm::{Wasm, WasmCapabilities, WasmCredentials, WasmRegistry, WasmWorkspaceAccess};
use futures_util::StreamExt as _;
use serde_json::json;
use std::sync::{Arc, Mutex};

use crate::host::{Host, Records};

#[derive(Clone, Default)]
struct SignedOut(Arc<Mutex<Vec<String>>>);

impl Credentials for SignedOut {
    type Error = Infallible;

    fn get(
        &self,
        name: &str,
    ) -> impl Future<Output = Result<Option<Credential>, Infallible>> + Send {
        self.0.lock().unwrap().push(name.into());
        ready(Ok(None))
    }

    fn reject(
        &self,
        _: &str,
        _: Option<&str>,
        _: Option<&str>,
    ) -> impl Future<Output = Result<bool, Infallible>> + Send {
        ready(Ok(false))
    }
}

/// Pin a host-trusted component before checking its concrete backend opt-in.
async fn snapshot(live: &WasmRegistry) -> Option<WasmRegistry> {
    let backend = WasmRegistry::new();
    backend.insert("dev", live.get("dev")?).unwrap();
    let name = "dev:default".into();
    if WorkspaceResolvers::get(&backend, &name)
        .await
        .unwrap()
        .is_some()
    {
        return None;
    }
    let metadata = Workspaces::get(&backend, &name).await.unwrap()?;
    (metadata.extensions.get("fleet.private-environments") == Some(&json!(true))).then_some(backend)
}

#[test]
fn sprites_checks_every_operation_before_requesting_a_credential() {
    let wasm = Wasm::new().unwrap();
    let credentials = SignedOut::default();
    let component = crate::module(&wasm, "fleet_plugin_sprites");
    let config: JsonObject = serde_json::from_value(json!({
        "connections": { "github": { "title": "GitHub" } }
    }))
    .unwrap();
    let registry = WasmRegistry::new();
    let sprites = wasm
        .provider(
            &component,
            &config,
            WasmCapabilities {
                credentials: Some(WasmCredentials::new(credentials.clone())),
                ..WasmCapabilities::default()
            },
        )
        .unwrap();
    registry.insert("dev", sprites.clone()).unwrap();
    registry.insert("alias", sprites).unwrap();
    let host_plugin = crate::module(&wasm, "fleet_plugin_host");
    let local = wasm
        .provider(
            &host_plugin,
            &JsonObject::new(),
            WasmCapabilities::default(),
        )
        .unwrap();
    let consumer = crate::module(&wasm, "fleet_wasm_test_worker");
    crate::run(async {
        let pinned = snapshot(&registry).await.unwrap();
        registry.insert("dev", local).unwrap();
        assert!(snapshot(&registry).await.is_none());
        let host = Host::new(Records::default(), crate::backend(pinned, "7", "org-a"));
        let id = host
            .publish("personal", "cli", crate::approval("7"))
            .unwrap();
        let private = WorkspaceContext::private("alias:default".into(), id, "personal".into());
        let ordinary = WorkspaceContext::agent(
            Configured {
                name: "alias:default".into(),
                config: JsonObject::new(),
            },
            id,
            42.into(),
        );
        let connection = json!({"TOKEN":{"connection":"github"}});
        let mut alias = ordinary.clone();
        alias.workspace.config.insert(
            "sprite".into(),
            format!("fleet-p-{:032x}", u128::from(id)).into(),
        );
        alias
            .workspace
            .config
            .insert("env".into(), connection.clone());
        let mut injected = private.clone();
        injected
            .workspace
            .config
            .insert("env".into(), connection.clone());
        let mut forged = private.clone();
        forged.actor = WorkspaceActor::Agent(42.into());
        let command = WorkspaceCommand {
            id: "one".into(),
            program: "fixture".into(),
            args: vec![],
            env: std::collections::BTreeMap::new(),
            cwd: None,
            stdin: vec![],
            timeout_ms: 1000,
            output_limit: 1024,
        };
        for invalid in [&alias, &injected, &forged] {
            rejected(&registry, invalid, &command).await;
        }
        assert!(credentials.0.lock().unwrap().is_empty());
        let mut normal = ordinary;
        normal.workspace.config.insert("env".into(), connection);
        let error = registry.exec(&normal, false, &command).await.unwrap_err();
        assert_eq!(error.to_string(), "connection github is not signed in");
        let error = registry.exec(&private, false, &command).await.unwrap_err();
        assert_eq!(error.to_string(), "Sprites is not signed in");
        let grant = WasmWorkspaceAccess::generation(host.access("personal").unwrap());
        let model = crate::model(&wasm, &consumer, Some(grant));
        let context = crate::context(42);
        let mut stream = core::pin::pin!(model.generate(&context, None, &[]));
        let error = stream.next().await.unwrap().unwrap_err();
        assert!(
            error.to_string().ends_with("Sprites is not signed in"),
            "{error}"
        );
        assert_eq!(
            *credentials.0.lock().unwrap(),
            ["github", "sprites", "sprites"]
        );
    });
}

async fn rejected(registry: &WasmRegistry, invalid: &WorkspaceContext, command: &WorkspaceCommand) {
    let file = WorkspaceWrite {
        path: "file".into(),
        content: vec![],
        expected: None,
        create_parents: false,
    };

    for error in [
        registry.open(invalid).await.unwrap_err(),
        registry.read(invalid, "file", 1).await.unwrap_err(),
        registry.write(invalid, &file).await.unwrap_err(),
        registry.exec(invalid, false, command).await.unwrap_err(),
        registry.cancel(invalid, "one").await.unwrap_err(),
        registry.release(invalid).await.unwrap_err(),
    ] {
        let kind: WorkspacesErrorKind = error.kind();
        assert_eq!(kind, WorkspacesErrorKind::InvalidConfiguration);
    }
}
