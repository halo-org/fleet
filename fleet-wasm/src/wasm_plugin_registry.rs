use crate::{WasmCapability, WasmState, bindings::registry};
use core::fmt;
use fleet_core::JsonObject;
use fleet_kit::{Registry, RegistryErrorKind};
use futures_util::future::BoxFuture;
use std::sync::Arc;
use wasmtime::component::{Accessor, HasSelf};

/// Plugins and providers that WebAssembly tool calls can manage.
#[derive(Clone)]
pub struct WasmPluginRegistry {
    registry: Arc<dyn RegistryObject>,
    writable: bool,
}

trait RegistryObject: Send + Sync {
    fn plugins(&self) -> BoxFuture<'_, Result<Vec<String>, registry::RegistryError>>;
    fn preview_plugin(
        &self,
        url: String,
        name: Option<String>,
    ) -> BoxFuture<'_, Result<String, registry::RegistryError>>;
    fn put_plugin(
        &self,
        name: String,
        plugin: JsonObject,
        expected: Option<u128>,
    ) -> BoxFuture<'_, Result<(), registry::RegistryError>>;
    fn delete_plugin(
        &self,
        name: String,
        expected: u128,
    ) -> BoxFuture<'_, Result<(), registry::RegistryError>>;
    fn providers(&self) -> BoxFuture<'_, Result<Vec<String>, registry::RegistryError>>;
    fn preview_provider(
        &self,
        plugin: String,
        config: JsonObject,
        name: Option<String>,
    ) -> BoxFuture<'_, Result<String, registry::RegistryError>>;
    fn put_provider(
        &self,
        name: String,
        provider: JsonObject,
        expected: Option<u128>,
    ) -> BoxFuture<'_, Result<(), registry::RegistryError>>;
    fn delete_provider(
        &self,
        name: String,
        expected: u128,
    ) -> BoxFuture<'_, Result<(), registry::RegistryError>>;
}

impl WasmPluginRegistry {
    /// Wraps a registry.
    pub fn new(registry: impl Registry + Send + Sync + 'static) -> Self {
        Self {
            registry: Arc::new(registry),
            writable: true,
        }
    }

    /// Restricts the capability to listing plugins and providers and previewing provider configs.
    #[must_use]
    pub const fn read_only(mut self) -> Self {
        self.writable = false;
        self
    }
}

impl fmt::Debug for WasmPluginRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WasmPluginRegistry").finish_non_exhaustive()
    }
}

impl<R: Registry + Send + Sync> RegistryObject for R {
    fn plugins(&self) -> BoxFuture<'_, Result<Vec<String>, registry::RegistryError>> {
        Box::pin(async move {
            let plugins = Registry::plugins(self)
                .await
                .map_err(|source| error(&source))?;
            Ok(plugins.iter().map(crate::convert::json).collect())
        })
    }

    fn preview_plugin(
        &self,
        url: String,
        name: Option<String>,
    ) -> BoxFuture<'_, Result<String, registry::RegistryError>> {
        Box::pin(async move {
            let preview = Registry::preview_plugin(self, &url, name.as_deref())
                .await
                .map_err(|source| error(&source))?;
            Ok(crate::convert::json(&preview))
        })
    }

    fn put_plugin(
        &self,
        name: String,
        plugin: JsonObject,
        expected: Option<u128>,
    ) -> BoxFuture<'_, Result<(), registry::RegistryError>> {
        Box::pin(async move {
            Registry::put_plugin(self, &name, &plugin, expected)
                .await
                .map_err(|source| error(&source))
        })
    }

    fn delete_plugin(
        &self,
        name: String,
        expected: u128,
    ) -> BoxFuture<'_, Result<(), registry::RegistryError>> {
        Box::pin(async move {
            Registry::delete_plugin(self, &name, expected)
                .await
                .map_err(|source| error(&source))
        })
    }

    fn providers(&self) -> BoxFuture<'_, Result<Vec<String>, registry::RegistryError>> {
        Box::pin(async move {
            let providers = Registry::providers(self)
                .await
                .map_err(|source| error(&source))?;
            Ok(providers.iter().map(crate::convert::json).collect())
        })
    }

    fn preview_provider(
        &self,
        plugin: String,
        config: JsonObject,
        name: Option<String>,
    ) -> BoxFuture<'_, Result<String, registry::RegistryError>> {
        Box::pin(async move {
            let preview = Registry::preview_provider(self, &plugin, &config, name.as_deref())
                .await
                .map_err(|source| error(&source))?;
            Ok(crate::convert::json(&preview))
        })
    }

    fn put_provider(
        &self,
        name: String,
        provider: JsonObject,
        expected: Option<u128>,
    ) -> BoxFuture<'_, Result<(), registry::RegistryError>> {
        Box::pin(async move {
            Registry::put_provider(self, &name, &provider, expected)
                .await
                .map_err(|source| error(&source))
        })
    }

    fn delete_provider(
        &self,
        name: String,
        expected: u128,
    ) -> BoxFuture<'_, Result<(), registry::RegistryError>> {
        Box::pin(async move {
            Registry::delete_provider(self, &name, expected)
                .await
                .map_err(|source| error(&source))
        })
    }
}

impl registry::Host for WasmState {}

impl registry::HostWithStore<WasmState> for HasSelf<WasmState> {
    async fn list_plugins(
        store: &Accessor<WasmState, Self>,
    ) -> Result<Vec<String>, registry::RegistryError> {
        host(store)?.registry.plugins().await
    }

    async fn preview_plugin(
        store: &Accessor<WasmState, Self>,
        url: String,
        name: Option<String>,
    ) -> Result<String, registry::RegistryError> {
        writable(store)?.registry.preview_plugin(url, name).await
    }

    async fn put_plugin(
        store: &Accessor<WasmState, Self>,
        name: String,
        plugin: String,
        expected: Option<registry::Version>,
    ) -> Result<(), registry::RegistryError> {
        let host = writable(store)?;
        let plugin = object(&plugin)?;
        host.registry
            .put_plugin(name, plugin, expected.map(version))
            .await
    }

    async fn delete_plugin(
        store: &Accessor<WasmState, Self>,
        name: String,
        expected: registry::Version,
    ) -> Result<(), registry::RegistryError> {
        writable(store)?
            .registry
            .delete_plugin(name, version(expected))
            .await
    }

    async fn list_providers(
        store: &Accessor<WasmState, Self>,
    ) -> Result<Vec<String>, registry::RegistryError> {
        host(store)?.registry.providers().await
    }

    async fn preview_provider(
        store: &Accessor<WasmState, Self>,
        plugin: String,
        config: String,
        name: Option<String>,
    ) -> Result<String, registry::RegistryError> {
        let host = host(store)?;
        let config = object(&config)?;
        host.registry.preview_provider(plugin, config, name).await
    }

    async fn put_provider(
        store: &Accessor<WasmState, Self>,
        name: String,
        provider: String,
        expected: Option<registry::Version>,
    ) -> Result<(), registry::RegistryError> {
        let host = writable(store)?;
        let provider = object(&provider)?;
        host.registry
            .put_provider(name, provider, expected.map(version))
            .await
    }

    async fn delete_provider(
        store: &Accessor<WasmState, Self>,
        name: String,
        expected: registry::Version,
    ) -> Result<(), registry::RegistryError> {
        writable(store)?
            .registry
            .delete_provider(name, version(expected))
            .await
    }
}

fn host(
    store: &Accessor<WasmState, HasSelf<WasmState>>,
) -> Result<WasmPluginRegistry, registry::RegistryError> {
    store.with(|mut access| {
        let state = access.get();
        state.registry().ok_or_else(|| {
            state
                .require(WasmCapability::Registry)
                .map_or_else(denied, |()| registry::RegistryError {
                    kind: registry::RegistryErrorKind::Other,
                    message: "the registry is not available in this operation".into(),
                })
        })
    })
}

fn writable(
    store: &Accessor<WasmState, HasSelf<WasmState>>,
) -> Result<WasmPluginRegistry, registry::RegistryError> {
    let host = host(store)?;
    if !host.writable {
        return Err(denied("registry write access is required".into()));
    }
    Ok(host)
}

const fn denied(message: String) -> registry::RegistryError {
    registry::RegistryError {
        kind: registry::RegistryErrorKind::AccessDenied,
        message,
    }
}

fn object(value: &str) -> Result<JsonObject, registry::RegistryError> {
    serde_json::from_str(value).map_err(|source| registry::RegistryError {
        kind: registry::RegistryErrorKind::InvalidRequest,
        message: source.to_string(),
    })
}

fn version(version: registry::Version) -> u128 {
    (u128::from(version.high) << 64) | u128::from(version.low)
}

fn error(error: &impl fleet_core::Error<RegistryErrorKind>) -> registry::RegistryError {
    let mut message = error.to_string();
    let mut source = error.source();
    while let Some(error) = source {
        message.push_str(": ");
        message.push_str(&error.to_string());
        source = error.source();
    }
    registry::RegistryError {
        kind: match error.kind() {
            RegistryErrorKind::PreconditionFailed => {
                registry::RegistryErrorKind::PreconditionFailed
            }
            RegistryErrorKind::InvalidRequest => registry::RegistryErrorKind::InvalidRequest,
            RegistryErrorKind::Other => registry::RegistryErrorKind::Other,
        },
        message,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::WasmEnvironment;
    use core::{assert_matches, convert::Infallible};
    use serde_json::Value;
    use std::sync::Mutex;
    use wasmtime::{Config, Engine, Store};

    type Host = HasSelf<WasmState>;

    /// A registry that records the calls it receives.
    #[derive(Clone, Default)]
    struct Recorder(Arc<Mutex<Vec<String>>>);

    impl Recorder {
        fn record(&self, call: String) -> JsonObject {
            self.0.lock().unwrap().push(call);
            JsonObject::new()
        }

        fn calls(&self) -> Vec<String> {
            self.0.lock().unwrap().clone()
        }
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "the recorder answers immediately"
    )]
    impl Registry for Recorder {
        type Error = Infallible;

        async fn plugins(&self) -> Result<Vec<JsonObject>, Infallible> {
            Ok(vec![self.record("plugins".into())])
        }

        async fn preview_plugin(
            &self,
            url: &str,
            name: Option<&str>,
        ) -> Result<JsonObject, Infallible> {
            Ok(self.record(format!("preview_plugin {url} {name:?}")))
        }

        async fn put_plugin(
            &self,
            name: &str,
            plugin: &JsonObject,
            expected: Option<u128>,
        ) -> Result<(), Infallible> {
            let plugin = Value::from(plugin.clone());
            self.record(format!("put_plugin {name} {plugin} {expected:?}"));
            Ok(())
        }

        async fn delete_plugin(&self, name: &str, expected: u128) -> Result<(), Infallible> {
            self.record(format!("delete_plugin {name} {expected}"));
            Ok(())
        }

        async fn providers(&self) -> Result<Vec<JsonObject>, Infallible> {
            Ok(vec![self.record("providers".into())])
        }

        async fn preview_provider(
            &self,
            plugin: &str,
            config: &JsonObject,
            name: Option<&str>,
        ) -> Result<JsonObject, Infallible> {
            let config = Value::from(config.clone());
            Ok(self.record(format!("preview_provider {plugin} {config} {name:?}")))
        }

        async fn put_provider(
            &self,
            name: &str,
            provider: &JsonObject,
            expected: Option<u128>,
        ) -> Result<(), Infallible> {
            let provider = Value::from(provider.clone());
            self.record(format!("put_provider {name} {provider} {expected:?}"));
            Ok(())
        }

        async fn delete_provider(&self, name: &str, expected: u128) -> Result<(), Infallible> {
            self.record(format!("delete_provider {name} {expected}"));
            Ok(())
        }
    }

    fn run(registry: WasmPluginRegistry, test: impl AsyncFnOnce(&Accessor<WasmState>)) {
        let mut state = WasmState::new(WasmEnvironment::default(), None);
        state.set_registry(Some(registry));
        let mut config = Config::new();
        config.wasm_component_model_async(true);
        let mut store = Store::new(&Engine::new(&config).unwrap(), state);
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(store.run_concurrent(async |accessor| test(accessor).await))
            .unwrap();
    }

    /// Calls every function, returning the results of the reads and then of the writes.
    async fn call_all(
        accessor: &Accessor<WasmState>,
    ) -> [Vec<Result<(), registry::RegistryError>>; 2] {
        let version = registry::Version { high: 1, low: 1 };
        let reads = vec![
            <Host as registry::HostWithStore<WasmState>>::list_plugins(accessor)
                .await
                .map(|plugins| assert_eq!(plugins, ["{}"])),
            <Host as registry::HostWithStore<WasmState>>::list_providers(accessor)
                .await
                .map(|providers| assert_eq!(providers, ["{}"])),
            <Host as registry::HostWithStore<WasmState>>::preview_provider(
                accessor,
                "roles".into(),
                r#"{"write":[]}"#.into(),
                None,
            )
            .await
            .map(|preview| assert_eq!(preview, "{}")),
            <Host as registry::HostWithStore<WasmState>>::preview_provider(
                accessor,
                "roles".into(),
                "{}".into(),
                Some("work".into()),
            )
            .await
            .map(|preview| assert_eq!(preview, "{}")),
        ];
        let writes = vec![
            <Host as registry::HostWithStore<WasmState>>::preview_plugin(
                accessor,
                "https://example.com/plugin.wasm".into(),
                None,
            )
            .await
            .map(|preview| assert_eq!(preview, "{}")),
            <Host as registry::HostWithStore<WasmState>>::put_plugin(
                accessor,
                "custom".into(),
                r#"{"url":"https://example.com/plugin.wasm"}"#.into(),
                Some(version),
            )
            .await,
            <Host as registry::HostWithStore<WasmState>>::delete_plugin(
                accessor,
                "custom".into(),
                version,
            )
            .await,
            <Host as registry::HostWithStore<WasmState>>::put_provider(
                accessor,
                "work".into(),
                r#"{"plugin":"roles"}"#.into(),
                None,
            )
            .await,
            <Host as registry::HostWithStore<WasmState>>::delete_provider(
                accessor,
                "work".into(),
                version,
            )
            .await,
        ];
        [reads, writes]
    }

    #[test]
    fn write_access_allows_every_function() {
        let recorder = Recorder::default();
        run(
            WasmPluginRegistry::new(recorder.clone()),
            async |accessor| {
                for result in call_all(accessor).await.concat() {
                    result.unwrap();
                }
            },
        );

        assert_eq!(
            recorder.calls(),
            [
                "plugins",
                "providers",
                r#"preview_provider roles {"write":[]} None"#,
                r#"preview_provider roles {} Some("work")"#,
                "preview_plugin https://example.com/plugin.wasm None",
                r#"put_plugin custom {"url":"https://example.com/plugin.wasm"} Some(18446744073709551617)"#,
                "delete_plugin custom 18446744073709551617",
                r#"put_provider work {"plugin":"roles"} None"#,
                "delete_provider work 18446744073709551617",
            ]
        );
    }

    #[test]
    fn read_access_allows_only_reads() {
        let recorder = Recorder::default();
        run(
            WasmPluginRegistry::new(recorder.clone()).read_only(),
            async |accessor| {
                let [reads, writes] = call_all(accessor).await;
                for result in reads {
                    result.unwrap();
                }
                for result in writes {
                    let error = result.unwrap_err();
                    assert_matches!(error.kind, registry::RegistryErrorKind::AccessDenied);
                    assert_eq!(error.message, "registry write access is required");
                }
            },
        );

        assert_eq!(
            recorder.calls(),
            [
                "plugins",
                "providers",
                r#"preview_provider roles {"write":[]} None"#,
                r#"preview_provider roles {} Some("work")"#,
            ]
        );
    }

    #[test]
    fn objects_must_be_json_objects() {
        let recorder = Recorder::default();
        run(
            WasmPluginRegistry::new(recorder.clone()),
            async |accessor| {
                let error = <Host as registry::HostWithStore<WasmState>>::put_provider(
                    accessor,
                    "work".into(),
                    "[]".into(),
                    None,
                )
                .await
                .unwrap_err();
                assert_matches!(error.kind, registry::RegistryErrorKind::InvalidRequest);
                assert_eq!(
                    error.message,
                    "invalid type: sequence, expected a map at line 1 column 0"
                );
            },
        );

        assert_eq!(recorder.calls(), Vec::<String>::new());
    }
}
