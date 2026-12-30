use super::*;
use fleet_core::{ModelContext, ModelResponseChunk, Models};

fn context(owner: &str, agent: u128) -> ModelContext {
    ModelContext {
        model: Configured {
            name: format!("{owner}:probe").into(),
            config: JsonObject::new(),
        },
        agent_id: agent.into(),
        system_prompt: String::new(),
        tools: Vec::new(),
        role_extensions: JsonObject::new(),
    }
}

async fn generate(registry: &WasmRegistry, owner: &str, agent: u128) -> String {
    let context = context(owner, agent);
    let first = pin!(registry.generate(&context, None, &[]))
        .next()
        .await
        .unwrap()
        .unwrap();
    let ModelResponseChunk::ResponseEnd(response) = first else {
        panic!("expected workspace probe")
    };
    response.continuation_token.unwrap()
}

#[test]
fn models_and_workers_share_the_provider_environment_until_deletion() {
    let directory = temporary_directory();
    let state = directory.join("bindings");
    fs::create_dir(&state).unwrap();
    let config = || {
        let mut config = super::config(json!({}));
        config.plugins.insert(
            "host".parse().unwrap(),
            crate::PluginConfig::Local {
                path: plugins().join("fleet_plugin_host.wasm"),
            },
        );
        config
    };
    let worker = component("fleet_wasm_test_worker");
    let workspace = json!({ "name": "host:default", "config": { "cwd": "/project" } });
    let mut model = json!({
        "plugin": "custom",
        "capabilities": { "workers": true, "workspace": workspace }
    });
    let mut id = String::new();
    runtime().block_on(async {
        let files = served(&[("/v1", &worker), ("/v2", &worker)]);
        let origin = serve(&files).await;
        let pin = |path: &str| json!({ "url": format!("{origin}/{path}"), "sha256": sha256(&worker) });
        run_installed(config(), &directory, async |fleet, registry| {
            let (status, _) = put_plugin(fleet, "custom", None, &pin("v1")).await;
            assert_eq!(status, StatusCode::CREATED);
            let host = json!({
                "plugin": "host",
                "capabilities": { "filesystem": [
                    { "host_path": state, "guest_path": "/state", "read_only": false },
                    { "host_path": directory.join("data"), "guest_path": "/project", "read_only": false }
                ] }
            });
            let (status, _) = put_provider(fleet, "host", None, &host).await;
            assert_eq!(status, StatusCode::CREATED);
            let (status, catalog) = call(fleet, "GET", "/workspaces", None).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(catalog[0]["name"], "host:default");
            assert_eq!(
                catalog[0]["extensions"]["fleet.schema"]["required"],
                json!(["cwd"])
            );
            for owner in ["a", "b"] {
                let (status, body) = put_provider(fleet, owner, None, &model).await;
                assert_eq!(status, StatusCode::CREATED, "{body}");
                let listed = provider(fleet, owner).await.unwrap();
                assert_eq!(listed["capabilities"]["workspace"], workspace);
            }
            assert!(
                Models::get(registry, &"a:probe".into())
                    .await
                    .unwrap()
                    .is_none()
            );
            assert_eq!(fs::read_dir(&state).unwrap().count(), 0);
            id = generate(registry, "a", 1).await;
            assert_eq!(generate(registry, "a", 2).await, id);
            registry
                .compact(&context("a", 3), None, &[], None)
                .await
                .unwrap();
            assert_ne!(generate(registry, "b", 1).await, id);
            model["config"] = json!({"label":"edited"});
            replace_provider(fleet, "a", &model).await;
            let version = plugin(fleet, "custom").await.unwrap()["version"].clone();
            let (status, body) = put_plugin(fleet, "custom", version.as_str(), &pin("v2")).await;
            assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
            assert_eq!(generate(registry, "a", 4).await, id);
        })
        .await;
        assert!(state.join(&id).exists());
        run_installed(config(), &directory, async |fleet, registry| {
            assert_eq!(generate(registry, "a", 5).await, id);
            let owner = provider(fleet, "a").await.unwrap();
            let marker = state.join(&id);
            let saved = state.join("saved");
            fs::rename(&marker, &saved).unwrap();
            fs::create_dir(&marker).unwrap();
            let (status, _) = delete(fleet, "/providers/a", &owner["version"]).await;
            assert_eq!(status, StatusCode::BAD_GATEWAY);
            assert_eq!(provider(fleet, "a").await.unwrap()["version"], owner["version"]);
            fs::remove_dir(&marker).unwrap();
            fs::rename(saved, marker).unwrap();
            let (status, body) = delete(fleet, "/providers/a", &owner["version"]).await;
            assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
            assert!(!state.join(&id).exists());
            assert_eq!(fs::read_dir(&state).unwrap().count(), 1);
            let (status, _) = put_provider(fleet, "a", None, &model).await;
            assert_eq!(status, StatusCode::CREATED);
            assert_ne!(generate(registry, "a", 1).await, id);
        })
        .await;
    });
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn replacement_waits_for_workspace_worker_cleanup() {
    run_config(fixture_config(), async |fleet, registry| {
        let mut model = json!({
            "plugin": "fixture",
            "config": {"drain": true},
            "capabilities": {"workers": true, "workspace": {"name": "sandbox:default"}}
        });
        let (status, _) = put_provider(fleet, "model", None, &model).await;
        assert_eq!(status, StatusCode::CREATED);
        let old = WasmRegistry::new();
        old.insert("model", registry.get("model").unwrap()).unwrap();
        let id = generate(registry, "model", 1).await;

        tokio::time::pause();
        model["config"] = json!({});
        let context = context("model", 2);
        let mut replace = pin!(replace_provider(fleet, "model", &model));
        let draining = async {
            while old.compact(&context, None, &[], None).await.is_ok() {
                tokio::task::yield_now().await;
            }
        };
        assert!(matches!(
            future::select(pin!(draining), &mut replace).await,
            future::Either::Left(_)
        ));
        let error = registry
            .compact(&context, None, &[], None)
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "worker provider is shutting down");

        replace.await;
        assert_eq!(generate(registry, "model", 3).await, id);
    });
}

#[test]
fn only_the_reviewed_concrete_workspace_is_available() {
    run_config(fixture_config(), async |fleet, registry| {
        let mut model =
            json!({"plugin":"fixture", "capabilities":{"workers":true,"workspaces":["sandbox"]}});
        let (status, _) = put_provider(fleet, "model", None, &model).await;
        assert_eq!(status, StatusCode::CREATED);
        let context = context("model", 1);
        let error = pin!(registry.generate(&context, None, &[]))
            .next()
            .await
            .unwrap()
            .unwrap_err();
        assert!(error.to_string().contains("workspace access"));
        registry
            .compact(&context, None, &[], None)
            .await
            .unwrap_err();
        let listed = provider(fleet, "model").await.unwrap();
        for workspace in [
            json!({"name":"missing:default"}),
            json!({"name":"agents:parent"}),
            json!({"name":"model:default"}),
            json!({"name":"sandbox:default","id":"42"}),
        ] {
            model["capabilities"]["workspace"] = workspace;
            let (status, _) =
                put_provider(fleet, "model", listed["version"].as_str(), &model).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
        }
        model["capabilities"]["workspace"] = json!({"name":"sandbox:default"});
        replace_provider(fleet, "model", &model).await;
        let listed = provider(fleet, "model").await.unwrap();
        model["capabilities"]["workspace"]["config"] = json!({"different":true});
        let (status, _) = put_provider(fleet, "model", listed["version"].as_str(), &model).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let backend = provider(fleet, "sandbox").await.unwrap();
        let (status, _) = delete(fleet, "/providers/sandbox", &backend["version"]).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _) = put_provider(
            fleet,
            "sandbox",
            backend["version"].as_str(),
            &json!({"plugin":"roles"}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    });
}

fn native_config() -> Config {
    let directory = if std::env::var_os("FLEET_TEST_WASM").is_some() {
        plugins().to_owned()
    } else {
        build_packages(&["fleet-plugin-agy", "fleet-plugin-claude-code"])
    };
    let mut config = config(json!({}));
    for name in ["agy", "claude_code"] {
        config.plugins.insert(
            name.parse().unwrap(),
            crate::PluginConfig::Local {
                path: directory.join(format!("fleet_plugin_{name}.wasm")),
            },
        );
    }
    config
}

#[test]
fn native_models_request_a_workspace_but_do_not_need_one_for_lookup() {
    run_config(native_config(), async |fleet, registry| {
        for (plugin, threshold) in [("agy", None), ("claude_code", Some(75))] {
            let mut models = vec![json!({
                "name": "claude-test",
                "context_window": 100,
                "compaction_threshold": 75
            })];
            if plugin == "agy" {
                models.push(json!({ "name": "native", "context_window": 100 }));
            }
            let request = json!({
                "plugin": plugin,
                "config": { "provider_id": "test", "models": models }
            });
            let (status, preview) = call(fleet, "POST", "/provider-previews", Some(&request)).await;
            assert_eq!(status, StatusCode::OK, "{preview}");
            let access = &preview["requirements"];
            assert_eq!(access["workspace"], true);
            assert_eq!(access["workspaces"], false);
            assert_eq!(access["workers"], true);
            assert_eq!(access["blobs"], true);
            assert_eq!(access["process"], false);

            let (status, body) = put_provider(fleet, plugin, None, &request).await;
            assert_eq!(status, StatusCode::CREATED, "{body}");
            for entry in models {
                let name = format!("{plugin}:{}", entry["name"].as_str().unwrap());
                let model = Models::get(registry, &name.into()).await.unwrap().unwrap();
                assert_eq!(model.context_window, 100);
                assert_eq!(model.compaction_threshold, threshold);
            }
        }
    });
}

#[test]
fn upgrading_sprites_cannot_bypass_the_backend_guard() {
    let directory = temporary_directory();
    let sprites = component("fleet_plugin_sprites");
    let mut lookalike = sprites.clone();
    lookalike.extend_from_slice(b"\0\x05\x04test");
    runtime().block_on(run_installed(
        config(json!({})),
        &directory,
        async |fleet, _| {
            let files = served(&[("/sprites", &sprites), ("/other", &lookalike)]);
            let origin = serve(&files).await;
            let pin = json!({"url": format!("{origin}/sprites"), "sha256": sha256(&sprites)});
            let (status, _) = put_plugin(fleet, "sprites", None, &pin).await;
            assert_eq!(status, StatusCode::CREATED);
            let mut backend = json!({
                "plugin": "sprites",
                "config": { "api_beta": "2026-12-01" },
                "capabilities": { "credentials": true }
            });
            let (status, _) = put_provider(fleet, "sprites2", None, &backend).await;
            assert_eq!(status, StatusCode::CREATED);
            let owner = json!({
                "plugin": "roles",
                "capabilities": {"workspace": {"name": "sprites2:default"}}
            });
            let (status, _) = put_provider(fleet, "owner", None, &owner).await;
            assert_eq!(status, StatusCode::CREATED);

            let installed = plugin(fleet, "sprites").await.unwrap();
            let version = installed["version"].as_str();
            let initial = provider(fleet, "sprites2").await.unwrap();
            backend["config"]["reattach_piped"] = json!(true);
            for (field, value) in [
                ("/config/api_beta", json!("other")),
                ("/config/reattach_piped", json!("true")),
                ("/capabilities/credentials", json!(false)),
                ("/plugin", json!("sandbox")),
            ] {
                let mut changed = backend.clone();
                *changed.pointer_mut(field).unwrap() = value;
                let (status, _) =
                    put_provider(fleet, "sprites2", initial["version"].as_str(), &changed).await;
                assert_eq!(status, StatusCode::BAD_REQUEST, "{field}");
            }
            let other = json!({"url": format!("{origin}/other"), "sha256": sha256(&lookalike)});
            for mut upgrade in [pin, other.clone()] {
                upgrade["providers"] = json!({
                    "sprites2": {"version": initial["version"], "config": backend["config"]}
                });
                let (status, _) = put_plugin(fleet, "sprites", version, &upgrade).await;
                assert_eq!(status, StatusCode::BAD_REQUEST);
            }
            assert_eq!(plugin(fleet, "sprites").await.unwrap(), installed);
            let (status, _) = put_plugin(fleet, "sprites", version, &other).await;
            assert_eq!(status, StatusCode::NO_CONTENT);
            let (status, _) =
                put_provider(fleet, "sprites2", initial["version"].as_str(), &backend).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(provider(fleet, "sprites2").await.unwrap(), initial);
        },
    ));
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn sprites_transport_edits_keep_native_workspaces_and_live_credentials() {
    let mut config = native_config();
    config.plugins.insert(
        "sprites".parse().unwrap(),
        crate::PluginConfig::Local {
            path: plugins().join("fleet_plugin_sprites.wasm"),
        },
    );
    let backend = json!({
        "plugin": "sprites",
        "config": {"api_beta": "2026-12-01", "connections": {"repo": {"title": "Repository"}}},
        "capabilities": {"credentials": true}
    });
    let mut enabled = backend.clone();
    enabled["config"]["reattach_piped"] = json!(true);
    run_config(config, async |fleet, registry| {
        let (status, _) = put_provider(fleet, "sprites2", None, &backend).await;
        assert_eq!(status, StatusCode::CREATED);
        let key = json!({"method": "api-key", "key": "offline"});
        let credential = "/connections/sprites2:sprites/credential";
        let (status, _) = call(fleet, "PUT", credential, Some(&key)).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let old = WasmRegistry::new();
        old.insert("sprites2", registry.get("sprites2").unwrap())
            .unwrap();
        for (name, plugin) in [("agy", "agy"), ("claude-code", "claude_code")] {
            let model = json!({
                "plugin": plugin,
                "config": {"provider_id": name, "models": [
                    {"name": "claude-test", "context_window": 100, "compaction_threshold": 75}
                ]},
                "capabilities": {"workers": true, "blobs": true, "workspace": {"name": "sprites2:default"}}
            });
            let (status, _) = put_provider(fleet, name, None, &model).await;
            assert_eq!(status, StatusCode::CREATED);
        }
        let providers = fleet.providers().unwrap();
        let owners = || {
            let entries = providers.list();
            ["agy", "claude-code"].map(|name| {
                let stored = &entries[name].0.stored;
                (stored.version, stored.provider.clone().unwrap())
            })
        };
        let before = owners();
        let id = before[0].1.workspace_id.unwrap();
        assert_ne!(id, before[1].1.workspace_id.unwrap());
        let initial = provider(fleet, "sprites2").await.unwrap();
        let version = initial["version"].as_str();
        let mut changed = enabled.clone();
        changed["config"]["connections"] = json!({});
        let (status, _) = put_provider(fleet, "sprites2", version, &changed).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(provider(fleet, "sprites2").await.unwrap(), initial);
        if std::env::var_os("FLEET_TEST_WASM").is_none()
            && option_env!("FLEET_SPRITES_SHA256").is_none()
        {
            let (status, _) = put_provider(fleet, "sprites2", version, &enabled).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "unrecognized local build");
            return;
        }
        let mut write = enabled.clone();
        write["name"] = json!("sprites2");
        write["version"] = initial["version"].clone();
        let result = execute(registry, "registry:write_provider", false, write)
            .await
            .unwrap();
        assert!(!result.is_error, "{}", text(&result));
        let current = provider(fleet, "sprites2").await.unwrap();
        assert_eq!(current["config"], enabled["config"]);
        assert_ne!(current["version"], initial["version"]);
        assert_eq!(owners(), before);
        let (status, _) = put_provider(fleet, "sprites2", version, &backend).await;
        assert_eq!(status, StatusCode::PRECONDITION_FAILED);
        let mut disabled = backend.clone();
        disabled["config"]["reattach_piped"] = json!(false);
        replace_provider(fleet, "sprites2", &disabled).await;
        replace_provider(fleet, "sprites2", &backend).await;
        assert_eq!(
            provider(fleet, "sprites2").await.unwrap()["config"],
            backend["config"]
        );
        assert_eq!(owners(), before);
        assert_eq!(connected(fleet, "sprites2:sprites").await, Some(true));
        let context = WorkspaceContext {
            workspace: Configured {
                name: "sprites2:default".into(),
                config: JsonObject::new(),
            },
            agent_id: u128::from(id).into(),
            id,
        };
        let error = old.cancel(&context, "offline").await.unwrap_err();
        assert!(error.to_string().contains("access denied"), "{error}");
    });
}

#[test]
fn failed_backends_can_be_repaired_and_unrecoverable_workspaces_abandoned() {
    let directory = temporary_directory();
    let state = directory.join("state");
    let moved = directory.join("moved");
    fs::create_dir(&state).unwrap();
    let config = || {
        let mut config = fixture_config();
        config.plugins.insert(
            "host".parse().unwrap(),
            crate::PluginConfig::Local {
                path: plugins().join("fleet_plugin_host.wasm"),
            },
        );
        config
    };
    let host = |path: &Path| {
        json!({
            "plugin": "host",
            "capabilities": { "filesystem": [
                { "host_path": path, "guest_path": "/state", "read_only": false }
            ] }
        })
    };
    let owner = json!({
        "plugin": "fixture",
        "capabilities": { "workspace": { "name": "host:default", "config": { "cwd": "/" } } }
    });
    runtime().block_on(async {
        run_installed(config(), &directory, async |fleet, _| {
            let (status, _) = put_provider(fleet, "host", None, &host(&state)).await;
            assert_eq!(status, StatusCode::CREATED);
            for name in ["a", "b"] {
                let (status, _) = put_provider(fleet, name, None, &owner).await;
                assert_eq!(status, StatusCode::CREATED);
            }
            let version = provider(fleet, "a").await.unwrap()["version"].clone();
            let (status, _) = delete(fleet, "/providers/a?abandon_workspace=true", &version).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
        })
        .await;
        fs::rename(&state, &moved).unwrap();
        run_installed(config(), &directory, async |fleet, _| {
            let version = provider(fleet, "a").await.unwrap()["version"].clone();
            let (status, _) = delete(fleet, "/providers/a", &version).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            let (status, _) = delete(fleet, "/providers/a?abandon_workspace=true", &version).await;
            assert_eq!(status, StatusCode::NO_CONTENT);
            replace_provider(fleet, "host", &host(&moved)).await;
            let version = provider(fleet, "b").await.unwrap()["version"].clone();
            let (status, _) = delete(fleet, "/providers/b", &version).await;
            assert_eq!(status, StatusCode::NO_CONTENT);
        })
        .await;
    });
    fs::remove_dir_all(directory).unwrap();
}
