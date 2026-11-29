use crate::{
    Authentication, AuthenticationError, ErrorChain, Fleet, Plugins, ProviderConfig,
    ProviderCredentials, ProviderRequirements, ProviderStore, StoredProvider, TaskHandles,
};
use core::{error::Error, fmt};
use fleet_core::JsonObject;
use fleet_kit::Connection;
use fleet_wasm::{WasmOrigin, WasmProvider, WasmRegistry};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

/// Why a stored provider whose record cannot be read is not loaded.
pub const INVALID_RECORD: &str = "the stored record is not valid for this version of Fleet";

/// Stored providers and the live registry they are loaded into.
///
/// The store is the source of truth. Writes take effect for the next call, while calls in
/// flight finish on the provider they started with.
#[derive(Clone)]
pub struct Providers(Arc<State>);

/// A stored provider and its status.
#[derive(Clone)]
pub struct ProviderEntry {
    /// The stored provider.
    pub stored: StoredProvider,
    /// Whether the provider is loaded.
    pub status: ProviderStatus,
}

/// Whether a stored provider is loaded.
#[derive(Clone)]
pub enum ProviderStatus {
    /// The provider is in the registry.
    Loaded,
    /// The provider could not be loaded, for the given reason.
    Failed(String),
}

/// An error returned by [`Providers`].
#[derive(Debug)]
pub enum ProvidersError {
    /// Shutdown has begun.
    ShuttingDown,
    /// The provider name is invalid.
    InvalidName,
    /// The provider's version does not match.
    PreconditionFailed,
    /// The provider could not be loaded or described.
    Load(Box<dyn Error + Send + Sync>),
    /// The provider store failed.
    Store(&'static str, Box<dyn Error + Send + Sync>),
    /// The provider's connections could not be updated.
    Authentication(AuthenticationError),
}

struct State {
    store: ProviderStore,
    plugins: Plugins,
    registry: Arc<WasmRegistry>,
    task_handles: Arc<TaskHandles<WasmRegistry>>,
    fleet: Fleet,
    authentication: Authentication,
    directory: PathBuf,
    entries: Mutex<BTreeMap<String, ProviderEntry>>,
    credentials: Mutex<BTreeMap<String, ProviderCredentials>>,
    writes: tokio::sync::Mutex<()>,
}

/// A provider that is ready to be registered.
struct Loaded {
    provider: WasmProvider,
    credentials: ProviderCredentials,
    origins: Vec<WasmOrigin>,
    connections: Vec<Connection>,
}

impl Providers {
    /// Loads the stored providers.
    ///
    /// A provider that cannot be loaded, or whose record cannot be read, is reported and recorded
    /// as failed. Plugin
    /// mounts are relative to `directory`. In the sandbox, providers may use only
    /// capabilities within Fleet.
    pub async fn open(
        store: ProviderStore,
        plugins: Plugins,
        directory: &Path,
        authentication: &Authentication,
        fleet: &Fleet,
    ) -> Result<Self, ProvidersError> {
        let registry = Arc::new(WasmRegistry::new());
        let task_handles = Arc::new(TaskHandles::new());
        task_handles.bind(&registry);
        let providers = Self(Arc::new(State {
            store,
            plugins,
            registry,
            task_handles,
            fleet: fleet.clone(),
            authentication: authentication.clone(),
            directory: directory.into(),
            entries: Mutex::default(),
            credentials: Mutex::default(),
            writes: tokio::sync::Mutex::new(()),
        }));
        let state = &*providers.0;
        let stored = state.store.list()?;
        for (name, stored) in stored {
            let loaded = match &stored.provider {
                Some(provider) => match providers.load(&name, provider).await {
                    Ok(loaded) => providers.register(&name, loaded).await,
                    Err(error) => Err(error),
                },
                None => Err(ProvidersError::Load(INVALID_RECORD.into())),
            };
            let status = match loaded {
                Ok(()) => {
                    if let Err(error) = state.authentication.delete_unregistered(&name).await {
                        eprintln!(
                            "Could not delete stale credentials of provider {name}: {}",
                            ErrorChain(&error)
                        );
                    }
                    ProviderStatus::Loaded
                }
                Err(error) => {
                    let reason = error.reason();
                    eprintln!("Could not load provider {name}: {reason}");
                    ProviderStatus::Failed(reason)
                }
            };
            providers
                .entries()
                .insert(name, ProviderEntry { stored, status });
        }
        Ok(providers)
    }

    /// Returns the live registry.
    pub fn registry(&self) -> &WasmRegistry {
        &self.0.registry
    }

    /// Returns the bundled plugins.
    pub fn plugins(&self) -> &Plugins {
        &self.0.plugins
    }

    /// Lists the stored providers.
    pub fn list(&self) -> BTreeMap<String, ProviderEntry> {
        self.entries().clone()
    }

    /// Returns the access a provider config requires, if its plugin describes it.
    ///
    /// Nothing changes. With the name of a stored provider of the same plugin, write-only
    /// properties the config omits are first taken from that provider, as when replacing it.
    pub async fn preview(
        &self,
        plugin: String,
        config: JsonObject,
        name: Option<String>,
    ) -> Result<Option<ProviderRequirements>, ProvidersError> {
        let providers = self.clone();
        self.0
            .fleet
            .spawn_mutation(async move |_| providers.describe(plugin, config, name).await)
            .await
            .map_err(|_| ProvidersError::ShuttingDown)?
    }

    /// Creates or replaces a provider if its version matches.
    ///
    /// An `expected` version of `None` creates the provider only if it does not exist. When
    /// replacing a provider of the same plugin, write-only properties the config omits keep their
    /// stored values. The provider's requirements are checked and the provider is loaded before
    /// anything changes, so nothing changes if either fails. Writing a loaded provider again
    /// checks its requirements without replacing it or changing its version.
    pub async fn put(
        &self,
        name: String,
        provider: ProviderConfig,
        expected: Option<u128>,
    ) -> Result<(), ProvidersError> {
        let providers = self.clone();
        self.0
            .fleet
            .spawn_mutation(async move |_| providers.write(name, provider, expected).await)
            .await
            .map_err(|_| ProvidersError::ShuttingDown)?
    }

    /// Deletes a provider if its version matches.
    ///
    /// Its workers are stopped, and its connections are removed along with their saved
    /// credentials and client registrations.
    pub async fn delete(&self, name: String, expected: u128) -> Result<(), ProvidersError> {
        let providers = self.clone();
        self.0
            .fleet
            .spawn_mutation(async move |_| providers.remove(name, expected).await)
            .await
            .map_err(|_| ProvidersError::ShuttingDown)?
    }

    /// Stops the workers of every loaded provider.
    pub async fn shutdown(&self) {
        self.0.registry.shutdown().await;
    }

    async fn describe(
        &self,
        plugin: String,
        mut config: JsonObject,
        name: Option<String>,
    ) -> Result<Option<ProviderRequirements>, ProvidersError> {
        let state = &*self.0;
        if let Some(name) = name {
            let entry =
                self.entries().get(&name).cloned().ok_or_else(|| {
                    ProvidersError::Load(format!("unknown provider {name}").into())
                })?;
            if let Some(stored) = entry.stored.provider
                && stored.plugin == plugin
                && let Some(schema) = state.plugins.schema(&plugin)
            {
                crate::plugins::keep_secrets(schema, &stored.config, &mut config);
            }
        }
        state
            .plugins
            .requirements(&plugin, &config)
            .await
            .map_err(ProvidersError::Load)
    }

    async fn write(
        &self,
        name: String,
        mut provider: ProviderConfig,
        expected: Option<u128>,
    ) -> Result<(), ProvidersError> {
        if !crate::roles::valid_name(&name) {
            return Err(ProvidersError::InvalidName);
        }
        let state = &*self.0;
        let _write = state.writes.lock().await;
        let current = self.entries().get(&name).cloned();
        if let Some(current) = &current
            && let Some(stored) = current.stored.provider.as_ref()
            && stored.plugin == provider.plugin
            && let Some(schema) = state.plugins.schema(&provider.plugin)
        {
            crate::plugins::keep_secrets(schema, &stored.config, &mut provider.config);
        }
        let unchanged = current
            .as_ref()
            .filter(|current| current.stored.provider.as_ref() == Some(&provider));
        if unchanged.is_none() && current.as_ref().map(|current| current.stored.version) != expected
        {
            return Err(ProvidersError::PreconditionFailed);
        }
        state
            .plugins
            .requirements(&provider.plugin, &provider.config)
            .await
            .map_err(ProvidersError::Load)?;
        if unchanged.is_some_and(|current| matches!(current.status, ProviderStatus::Loaded)) {
            return state
                .authentication
                .delete_unregistered(&name)
                .await
                .map_err(ProvidersError::Authentication);
        }
        let loaded = self.load(&name, &provider).await?;
        let version = match state
            .store
            .put(name.clone(), provider.clone(), expected)
            .await
        {
            Ok(version) => version,
            Err(error) => {
                loaded.credentials.retire();
                loaded.provider.shutdown().await;
                return Err(error);
            }
        };
        let result = self.register(&name, loaded).await;
        let status = match &result {
            Ok(()) => ProviderStatus::Loaded,
            Err(error) => ProviderStatus::Failed(error.reason()),
        };
        let stored = StoredProvider {
            provider: Some(provider),
            version,
        };
        self.entries()
            .insert(name.clone(), ProviderEntry { stored, status });
        result?;
        state
            .authentication
            .delete_unregistered(&name)
            .await
            .map_err(ProvidersError::Authentication)
    }

    async fn remove(&self, name: String, expected: u128) -> Result<(), ProvidersError> {
        let state = &*self.0;
        let _write = state.writes.lock().await;
        let Some(mut entry) = self.entries().get(&name).cloned() else {
            return Err(ProvidersError::PreconditionFailed);
        };
        if entry.stored.version != expected {
            return Err(ProvidersError::PreconditionFailed);
        }
        let credentials = self.credentials().remove(&name);
        if let Some(credentials) = credentials {
            credentials.retire();
        }
        if let Some(provider) = state.registry.remove(&name) {
            provider.shutdown().await;
        }
        state.task_handles.forget(&name);
        state.authentication.unregister(&name).await;
        let result = match state.authentication.delete_unregistered(&name).await {
            Ok(()) => state.store.delete(name.clone(), expected).await,
            Err(error) => Err(ProvidersError::Authentication(error)),
        };
        let mut entries = self.entries();
        match &result {
            Ok(()) => entries.remove(&name),
            Err(error) => {
                entry.status = ProviderStatus::Failed(error.reason());
                entries.insert(name, entry)
            }
        };
        drop(entries);
        result
    }

    /// Builds a provider and describes its connections without changing anything.
    async fn load(&self, name: &str, provider: &ProviderConfig) -> Result<Loaded, ProvidersError> {
        let state = &*self.0;
        if state.fleet.sandbox().is_some()
            && let Some(access) = provider.outside_access()
        {
            return Err(ProvidersError::Load(
                format!("provider {name} uses {access}, which the sandbox does not allow").into(),
            ));
        }
        let credentials = state.authentication.scope(name);
        let capabilities = crate::plugins::capabilities_for(
            &provider.capabilities,
            &state.registry,
            &state.task_handles,
            &state.fleet,
            name,
            &state.directory,
            &credentials,
        )
        .map_err(ProvidersError::Load)?;
        let origins = capabilities.http.clone();
        let provider = state
            .plugins
            .provider(&provider.plugin, &provider.config, capabilities)
            .map_err(ProvidersError::Load)?;
        let connections = tokio::time::timeout(
            crate::plugins::DESCRIBE_TIMEOUT,
            provider.connections(state.authentication.host_id()),
        )
        .await
        .map_err(|_| "the provider did not describe its connections within 10 seconds".into())
        .and_then(|connections| Ok(connections?))
        .and_then(|connections| {
            Authentication::check(name, &connections)?;
            Ok(connections)
        });
        let connections = match connections {
            Ok(connections) => connections,
            Err(error) => {
                provider.shutdown().await;
                return Err(ProvidersError::Load(error));
            }
        };
        Ok(Loaded {
            provider,
            credentials,
            origins,
            connections,
        })
    }

    /// Puts a loaded provider and its connections in place of any it replaces.
    ///
    /// The replaced provider loses access to credentials, its workers stop and the task handle
    /// declarations read from its tools are forgotten. If the connections cannot be
    /// registered, the provider is removed instead.
    async fn register(&self, name: &str, loaded: Loaded) -> Result<(), ProvidersError> {
        let state = &*self.0;
        let registered = state
            .authentication
            .register(name, &loaded.origins, loaded.connections)
            .await;
        let (replaced, credentials) = if registered.is_ok() {
            let replaced = state
                .registry
                .insert(name, loaded.provider)
                .expect("provider names are valid");
            (
                replaced,
                self.credentials().insert(name.into(), loaded.credentials),
            )
        } else {
            state.authentication.unregister(name).await;
            loaded.credentials.retire();
            loaded.provider.shutdown().await;
            (state.registry.remove(name), self.credentials().remove(name))
        };
        state.task_handles.forget(name);
        if let Some(credentials) = credentials {
            credentials.retire();
        }
        if let Some(replaced) = replaced {
            replaced.shutdown().await;
        }
        state.authentication.probe();
        registered.map_err(ProvidersError::Authentication)
    }

    fn entries(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, ProviderEntry>> {
        self.0
            .entries
            .lock()
            .expect("provider lock is not poisoned")
    }

    fn credentials(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, ProviderCredentials>> {
        self.0
            .credentials
            .lock()
            .expect("credential lock is not poisoned")
    }
}

impl ProvidersError {
    pub fn store(context: &'static str, error: impl Error + Send + Sync + 'static) -> Self {
        Self::Store(context, Box::new(error))
    }

    /// Returns why a provider is not loaded.
    fn reason(&self) -> String {
        match self {
            Self::Load(source) => ErrorChain(source.as_ref()).to_string(),
            error => ErrorChain(error).to_string(),
        }
    }
}

impl fmt::Display for ProvidersError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ShuttingDown => f.write_str("shutdown has begun"),
            Self::InvalidName => f.write_str("invalid provider name"),
            Self::PreconditionFailed => f.write_str("provider version does not match"),
            Self::Load(_) => f.write_str("could not load provider"),
            Self::Store(context, _) => f.write_str(context),
            Self::Authentication(_) => f.write_str("could not update provider connections"),
        }
    }
}

impl Error for ProvidersError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Load(source) | Self::Store(_, source) => Some(source.as_ref()),
            Self::Authentication(source) => Some(source),
            Self::ShuttingDown | Self::InvalidName | Self::PreconditionFailed => None,
        }
    }
}
