//! Production stores, HTTP handlers and registry, without a server, outbound grants or real keys.

use super::*;
use fleet_core::{ModelContext, ModelResponseChunk, Models as _};

fn settings() -> Config {
    serde_json::from_value(json!({
        "plugins": {
            "cli": { "path": plugins().join("fleet_wasm_test_worker.wasm") },
        },
    }))
    .unwrap()
}

fn backend() -> Value {
    json!({
        "plugin": "vm",
        "config": { "account": true },
        "capabilities": { "credentials": true },
    })
}

fn cached(directory: &Path, bytes: &[u8]) -> Value {
    let digest = sha256(bytes);
    fs::write(
        directory.join("cache").join(format!("{digest}.wasm")),
        bytes,
    )
    .unwrap();
    json!({"url": "https://fixture.invalid/vm.wasm", "sha256": digest})
}

async fn install(fleet: &Fleet, directory: &Path) {
    let vm = cached(directory, &component("fleet_wasm_test_worker"));
    let (status, _) = put_plugin(fleet, "vm", None, &vm).await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, _) = put_provider(fleet, "dev", None, &backend()).await;
    assert_eq!(status, StatusCode::CREATED);
    sign_in(fleet, "dev:account").await;
}

async fn consumer(fleet: &Fleet, name: &str) -> Value {
    let version = provider(fleet, name).await.unwrap()["version"].clone();
    let vm = plugin(fleet, "vm").await.unwrap();
    json!({
        "plugin": "cli",
        "capabilities": { "workspaces": {
            "provider": name,
            "version": version,
            "sha256": vm["sha256"],
            "consumer_sha256": sha256(&component("fleet_wasm_test_worker")),
        }},
    })
}

fn homes(fleet: &Fleet) -> crate::providers::Homes {
    fleet
        .providers()
        .unwrap()
        .list()
        .remove("personal")
        .unwrap()
        .0
        .stored
        .provider
        .unwrap()
        .homes
}

async fn generate(registry: &WasmRegistry) -> Result<(), WasmError> {
    let context = ModelContext {
        model: Configured {
            name: "personal:probe".into(),
            config: JsonObject::new(),
        },
        agent_id: 1.into(),
        system_prompt: String::new(),
        tools: vec![],
        role_extensions: JsonObject::new(),
    };
    let mut stream = pin!(registry.generate(&context, None, &[]));
    assert!(matches!(
        stream.next().await.unwrap()?,
        ModelResponseChunk::ResponseEnd(_)
    ));
    Ok(())
}

async fn check_busy(fleet: &Fleet, registry: &WasmRegistry, published: &Value) {
    let held = fleet.workspace_locks().wrap(registry.clone());
    held.use_environment(&WorkspaceContext::private(
        "dev:default".into(),
        homes(fleet).records["dev"].id(),
        "personal".into(),
    ))
    .await;
    let (status, _) = delete(fleet, "/providers/personal", &published["version"]).await;
    assert_eq!(status, StatusCode::CONFLICT);
    drop(held);
}

#[test]
fn switching_and_revocation_park_the_login_until_owner_deletion() {
    let directory = temporary_directory();
    let mut saved = None;
    runtime().block_on(async {
        run_installed(settings(), &directory, async |fleet, registry| {
            install(fleet, &directory).await;
            let cli = consumer(fleet, "dev").await;
            let (status, _) = put_provider(fleet, "personal", None, &cli).await;
            assert_eq!(status, StatusCode::CREATED);
            let published = provider(fleet, "personal").await.unwrap();
            let (status, _) = put_provider(fleet, "personal", None, &cli).await;
            assert_eq!(status, StatusCode::CREATED);
            assert_eq!(provider(fleet, "personal").await.unwrap(), published);
            assert_eq!(
                published["capabilities"]["workspaces"],
                cli["capabilities"]["workspaces"]
            );
            assert_eq!(published["workspace_backends"], json!(["dev"]));
            assert!(published.get("homes").is_none());
            generate(registry).await.unwrap();
            let first = homes(fleet);
            check_busy(fleet, registry, &published).await;
            let stale = WasmRegistry::new();
            stale
                .insert("personal", registry.get("personal").unwrap())
                .unwrap();

            let (status, _) = put_provider(fleet, "other", None, &backend()).await;
            assert_eq!(status, StatusCode::CREATED);
            sign_in(fleet, "other:account").await;
            replace_provider(fleet, "personal", &consumer(fleet, "other").await).await;
            generate(registry).await.unwrap();
            let error = generate(&stale).await.unwrap_err();
            assert!(error.to_string().contains("no longer current"));
            let both = homes(fleet);
            assert_ne!(both.records["dev"], both.records["other"]);
            replace_provider(fleet, "personal", &json!({"plugin": "cli"})).await;
            assert!(generate(registry).await.is_err());
            replace_provider(fleet, "personal", &cli).await;
            assert_eq!(homes(fleet).records["dev"], first.records["dev"]);
            saved = Some(both);
        })
        .await;
        run_installed(settings(), &directory, async |fleet, registry| {
            assert_eq!(homes(fleet), saved.clone().unwrap());
            generate(registry).await.unwrap();
            let dev = provider(fleet, "dev").await.unwrap();
            let (status, _) = delete(fleet, "/providers/dev", &dev["version"]).await;
            assert_eq!(status, StatusCode::CONFLICT);
            let key = json!({"method": "key", "key": "another-fixture"});
            let (status, _) = call(
                fleet,
                "PUT",
                "/connections/dev:account/credential",
                Some(&key),
            )
            .await;
            assert_eq!(status, StatusCode::NO_CONTENT);
            let error = generate(registry).await.unwrap_err();
            assert!(error.to_string().contains("key changed"));
            let owner = provider(fleet, "personal").await.unwrap();
            let (status, _) = delete(fleet, "/providers/personal", &owner["version"]).await;
            assert_eq!(status, StatusCode::CONFLICT);
            assert!(!homes(fleet).releasing);
            sign_in(fleet, "dev:account").await;
            generate(registry).await.unwrap();
            let mut failing = backend();
            failing["config"]["fail_release"] = json!(true);
            replace_provider(fleet, "other", &failing).await;
            let (status, _) = delete(fleet, "/providers/personal", &owner["version"]).await;
            assert_eq!(status, StatusCode::BAD_GATEWAY);
            assert!(homes(fleet).releasing);
        })
        .await;
        run_installed(settings(), &directory, async |fleet, registry| {
            let owner = provider(fleet, "personal").await.unwrap();
            assert_eq!(owner["status"], "failed");
            replace_provider(fleet, "other", &backend()).await;
            upgrade_backend(fleet, &directory).await;
            assert!(generate(registry).await.is_err());
            let (status, _) = delete(fleet, "/providers/personal", &owner["version"]).await;
            assert_eq!(status, StatusCode::NO_CONTENT);
            assert_eq!(connected(fleet, "dev:account").await, Some(true));
            let cli = consumer(fleet, "dev").await;
            let (status, _) = put_provider(fleet, "personal", None, &cli).await;
            assert_eq!(status, StatusCode::CREATED);
            assert_ne!(
                homes(fleet).records["dev"],
                saved.as_ref().unwrap().records["dev"]
            );
        })
        .await;
    });
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn approvals_check_both_code_and_provider_and_require_a_leaf() {
    let directory = temporary_directory();
    runtime().block_on(run_installed(
        settings(),
        &directory,
        async |fleet, registry| {
            install(fleet, &directory).await;
            let cli = consumer(fleet, "dev").await;
            let dev = provider(fleet, "dev").await.unwrap();
            let (status, _) = put_provider(fleet, "dev", dev["version"].as_str(), &cli).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            let (status, _) = put_provider(fleet, "personal", None, &cli).await;
            assert_eq!(status, StatusCode::CREATED);
            let first = homes(fleet);
            let mut recursive = backend();
            recursive["capabilities"]["workspaces"] = json!(["personal"]);
            let (status, _) = put_provider(fleet, "dev", dev["version"].as_str(), &recursive).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            let mut edited = backend();
            edited["config"]["title"] = json!("updated");
            replace_provider(fleet, "dev", &edited).await;
            assert!(
                generate(registry)
                    .await
                    .unwrap_err()
                    .to_string()
                    .contains("version")
            );
            replace_provider(fleet, "personal", &consumer(fleet, "dev").await).await;
            let version = provider(fleet, "dev").await.unwrap()["version"].clone();
            upgrade_backend(fleet, &directory).await;
            assert_eq!(provider(fleet, "dev").await.unwrap()["version"], version);
            assert!(
                generate(registry)
                    .await
                    .unwrap_err()
                    .to_string()
                    .contains("component changed")
            );
            replace_provider(fleet, "personal", &consumer(fleet, "dev").await).await;
            generate(registry).await.unwrap();
            assert_eq!(homes(fleet).records["dev"].id(), first.records["dev"].id());
        },
    ));
    fs::remove_dir_all(directory).unwrap();
}

async fn upgrade_backend(fleet: &Fleet, directory: &Path) {
    let vm = plugin(fleet, "vm").await.unwrap();
    let mut bytes = component("fleet_wasm_test_worker");
    bytes.extend_from_slice(b"\x00\x02\x01x");
    let upgrade = cached(directory, &bytes);
    let (status, body) = put_plugin(fleet, "vm", vm["version"].as_str(), &upgrade).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
}
