//! Offline probe through the real, unmodified Wasm registry and Sprites plugin.

use core::{convert::Infallible, future::ready};
use fleet_core::{Configured, JsonObject};
use fleet_kit::{Credential, Credentials, WorkspaceContext, Workspaces as _};
use fleet_wasm::{Wasm, WasmCapabilities, WasmCredentials, WasmRegistry};
use serde_json::json;
use std::sync::{Arc, Mutex};

use crate::host::{Failure, Host, Records};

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

#[test]
#[ignore = "build fleet-plugin-sprites and set SPRITES_WASM (see README)"]
fn private_exec_requests_the_sprites_key_not_the_optional_connection() {
    let wasm = Wasm::new().unwrap();
    let bytes = std::fs::read(std::env::var_os("SPRITES_WASM").unwrap()).unwrap();
    let component = wasm.compile(&bytes).unwrap();
    let config: JsonObject = serde_json::from_value(json!({
        "connections": { "github": { "title": "GitHub" } }
    }))
    .unwrap();
    let credentials = SignedOut::default();
    let registry = WasmRegistry::new();
    let provider = wasm
        .provider(
            &component,
            &config,
            WasmCapabilities {
                credentials: Some(WasmCredentials::new(credentials.clone())),
                ..WasmCapabilities::default()
            },
        )
        .unwrap();
    registry.insert("dev", provider).unwrap();

    crate::run(async {
        let requirements = wasm
            .requirements(&component, &config)
            .await
            .unwrap()
            .unwrap();
        assert!(requirements.credentials);
        assert!(!requirements.workspaces);
        let normal = WorkspaceContext {
            workspace: Configured {
                name: "dev:default".into(),
                config: serde_json::from_value(json!({
                    "env": { "TOKEN": { "connection": "github" } }
                }))
                .unwrap(),
            },
            agent_id: 42.into(),
            id: 42.into(),
        };
        // Control: forwarding a normal workspace config would ask for GitHub before exec.
        let backend = crate::backend(registry, "7");
        let error = backend
            .agent_exec(&normal, &crate::command())
            .await
            .unwrap_err();
        let Failure::Workspace(error) = error else {
            panic!("expected workspace error")
        };
        assert_eq!(error.to_string(), "connection github is not signed in");
        assert_eq!(
            core::mem::take(&mut *credentials.0.lock().unwrap()),
            ["github"]
        );

        // Compare exec to exec: signed-out open fails before resolving env.
        let capture = Arc::new(crate::Fake::default());
        let probe = Host::new(Records::default(), crate::backend(capture.clone(), "7"));
        probe.put("personal", "claude", crate::approved()).unwrap();
        probe
            .access("personal")
            .unwrap()
            .exec(false, &crate::command())
            .await
            .unwrap();
        let private = capture.opened.lock().unwrap()[0].clone();
        let error = backend
            .workspaces
            .exec(&private, false, &crate::command())
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "Sprites is not signed in");
        assert_eq!(
            core::mem::take(&mut *credentials.0.lock().unwrap()),
            ["sprites"]
        );

        let host = Host::new(Records::default(), backend);
        host.put("personal", "claude", crate::approved()).unwrap();
        let access = host.access("personal").unwrap();
        let error = access.exec(false, &crate::command()).await.unwrap_err();
        let Failure::Workspace(error) = error else {
            panic!("expected workspace error")
        };
        assert_eq!(error.to_string(), "Sprites is not signed in");
        assert_eq!(*credentials.0.lock().unwrap(), ["sprites"]);
    });
}
