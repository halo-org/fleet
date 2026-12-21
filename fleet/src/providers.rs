mod workspaces;

pub use workspaces::Homes;

use crate::conventions::Name;
use crate::{
    Authentication, AuthenticationError, ErrorChain, Fleet, NestedCalls, PinnedPlugin, Plugin,
    PluginEntry, PluginSource, Plugins, PreparedConnections, ProviderConfig, ProviderCredentials,
    ProviderRequirements, ProviderStore, StoredPlugin, StoredProvider,
    plugins::ProviderCapabilities,
};
use core::{error::Error, fmt};
use fleet_core::JsonObject;
use fleet_wasm::{WasmProvider, WasmRegistry};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Weak},
};

/// Why a stored provider or plugin whose record cannot be read is not loaded.
pub const INVALID_RECORD: &str = "the stored record is not valid for this version of Fleet";

/// Stored providers and installed plugins, and the live registry providers are loaded into.
///
/// The store is the source of truth. Writes take effect for the next call, while calls in
/// flight finish on the provider they started with.
#[derive(Clone)]
pub struct Providers(Arc<State>);

/// [`Providers`] held by their own providers' capabilities without keeping them alive.
#[derive(Clone)]
pub struct WeakProviders(Weak<State>);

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

/// A plugin fetched for a preview.
pub struct PluginPreview {
    /// The SHA-256 of the component.
    pub sha256: String,
    /// The fetched plugin.
    pub plugin: Plugin,
    /// The requirements of each stored provider of the named plugin, if a name was given.
    pub providers: Option<BTreeMap<String, ProviderChange>>,
}

/// The requirements of a stored provider under its plugin and under a previewed one.
pub struct ProviderChange {
    /// The requirements under the plugin as it is, if they are available.
    pub current: Option<ProviderRequirements>,
    /// The requirements under the previewed plugin, or why it rejects the config.
    pub proposed: Result<Option<ProviderRequirements>, String>,
}

/// A replacement for a stored provider of a plugin being installed or upgraded.
pub struct ProviderReplacement {
    /// The version of the provider the replacement is based on.
    pub version: u128,
    /// The config, or `None` to keep the stored config.
    pub config: Option<JsonObject>,
    /// The capabilities, or `None` to keep the stored capabilities.
    pub capabilities: Option<ProviderCapabilities>,
}

/// An error returned by [`Providers`].
#[derive(Debug)]
pub enum ProvidersError {
    /// Shutdown has begun.
    ShuttingDown,
    /// The provider's or plugin's version does not match.
    PreconditionFailed,
    /// The version of a provider to replace does not match.
    ProviderChanged(String),
    /// The provider or plugin could not be loaded, described or changed.
    Load(Box<dyn Error + Send + Sync>),
    /// The backend failed to release a provider workspace.
    Release(Box<dyn Error + Send + Sync>),
    /// The provider store failed.
    Store(&'static str, Box<dyn Error + Send + Sync>),
    /// The provider's connections could not be updated.
    Authentication(AuthenticationError),
}

struct State {
    store: ProviderStore,
    plugins: Plugins,
    registry: Arc<WasmRegistry>,
    nested_calls: Arc<NestedCalls<WasmRegistry>>,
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
    connections: PreparedConnections,
}

impl Providers {
    /// Loads the stored providers.
    ///
    /// A provider that cannot be loaded, or whose record cannot be read, is reported and recorded
    /// as failed. Plugin
    /// mounts are relative to `directory`. In the sandbox, providers may use only
    /// capabilities within Fleet. Tool access retains at most `tool_access_budget` bytes of
    /// outputs and state before calls within a driving call fail.
    pub async fn open(
        store: ProviderStore,
        plugins: Plugins,
        directory: &Path,
        authentication: &Authentication,
        fleet: &Fleet,
        tool_access_budget: u64,
    ) -> Result<Self, ProvidersError> {
        let registry = Arc::new(WasmRegistry::new());
        let nested_calls = Arc::new(NestedCalls::new(tool_access_budget));
        nested_calls.bind(&registry);
        let weak_registry = Arc::downgrade(&registry);
        authentication.on_credential_change(move |provider| {
            if let Some(registry) = weak_registry.upgrade() {
                registry.forget_tool_list(provider);
            }
        });
        let providers = Self(Arc::new(State {
            store,
            plugins,
            registry,
            nested_calls,
            fleet: fleet.clone(),
            authentication: authentication.clone(),
            directory: directory.into(),
            entries: Mutex::default(),
            credentials: Mutex::default(),
            writes: tokio::sync::Mutex::new(()),
        }));
        let state = &*providers.0;
        let stored = state.store.list()?;
        for (name, record) in &stored {
            providers.entries().insert(
                name.clone(),
                ProviderEntry {
                    stored: record.clone(),
                    status: ProviderStatus::Failed("not loaded".into()),
                },
            );
        }
        for (name, stored) in stored {
            let loaded = match &stored.provider {
                Some(provider) => match state.plugins.get(&provider.plugin) {
                    Ok(plugin) => providers.load(&name, provider, &plugin).await,
                    Err(error) => Err(ProvidersError::Load(error)),
                },
                None => Err(ProvidersError::Load(INVALID_RECORD.into())),
            };
            let status = match loaded {
                Ok(loaded) => {
                    providers.register(&name, loaded).await;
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

    /// Returns the bundled and installed plugins.
    pub fn plugins(&self) -> &Plugins {
        &self.0.plugins
    }

    /// Lists the stored providers, each with its plugin if that is loaded.
    ///
    /// A plugin upgrade changes a plugin and its providers together for this list.
    pub fn list(&self) -> BTreeMap<String, (ProviderEntry, Option<Arc<Plugin>>)> {
        self.entries()
            .iter()
            .map(|(name, entry)| {
                let plugin = entry
                    .stored
                    .provider
                    .as_ref()
                    .and_then(|provider| self.0.plugins.get(&provider.plugin).ok());
                (name.clone(), (entry.clone(), plugin))
            })
            .collect()
    }

    /// Returns the status of a stored provider, or `None` if it does not exist.
    ///
    /// Waits for writes in progress, so a provider being loaded or deleted has its status after
    /// the write.
    pub async fn status(&self, name: &str) -> Option<ProviderStatus> {
        let _write = self.0.writes.lock().await;
        self.entries().get(name).map(|entry| entry.status.clone())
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
        name: Name,
        provider: ProviderConfig,
        expected: Option<u128>,
    ) -> Result<(), ProvidersError> {
        let providers = self.clone();
        self.0
            .fleet
            .spawn_mutation(async move |_| providers.write(name.into(), provider, expected).await)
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

    /// Fetches a plugin from a URL and describes it without changing anything but the cache.
    ///
    /// With the name of a plugin, each of its stored providers is described under that
    /// plugin as it is and under the fetched one.
    pub async fn preview_plugin(
        &self,
        url: String,
        name: Option<Name>,
    ) -> Result<PluginPreview, ProvidersError> {
        let providers = self.clone();
        let name = name.map(String::from);
        self.0
            .fleet
            .spawn_mutation(async move |_| providers.fetch(url, name).await)
            .await
            .map_err(|_| ProvidersError::ShuttingDown)?
    }

    /// Installs or upgrades a plugin if its version and those of the replaced providers match.
    ///
    /// An `expected` version of `None` installs the plugin only if it is not installed. The
    /// component must have the pinned SHA-256, and other writes do not wait while it is downloaded
    /// and compiled. Every stored provider naming the plugin is loaded from the new component,
    /// with any of `providers` applied, before anything changes, so nothing changes if any fails.
    /// Writing the installed plugin again without changes succeeds whatever the versions and
    /// keeps its version, and loads the plugin and its providers again if any of them failed to
    /// load.
    pub async fn put_plugin(
        &self,
        name: Name,
        plugin: PinnedPlugin,
        providers: BTreeMap<String, ProviderReplacement>,
        expected: Option<u128>,
    ) -> Result<(), ProvidersError> {
        let this = self.clone();
        self.0
            .fleet
            .spawn_mutation(async move |_| {
                this.install(name.into(), plugin, providers, expected).await
            })
            .await
            .map_err(|_| ProvidersError::ShuttingDown)?
    }

    /// Removes an installed plugin if its version matches and no stored provider uses it.
    pub async fn delete_plugin(&self, name: String, expected: u128) -> Result<(), ProvidersError> {
        let providers = self.clone();
        self.0
            .fleet
            .spawn_mutation(async move |_| providers.uninstall(name, expected).await)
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
        let entry = name
            .map(|name| {
                self.entries()
                    .get(&name)
                    .cloned()
                    .ok_or_else(|| ProvidersError::Load(format!("unknown provider {name}").into()))
            })
            .transpose()?;
        let loaded = state.plugins.get(&plugin).map_err(ProvidersError::Load)?;
        if let Some(stored) = entry.and_then(|entry| entry.stored.provider)
            && stored.plugin == plugin
            && let Some(schema) = loaded.schema()
        {
            crate::plugins::keep_secrets(schema, &stored.config, &mut config);
        }
        state
            .plugins
            .requirements(&plugin, &loaded, &config)
            .await
            .map_err(ProvidersError::Load)
    }

    async fn write(
        &self,
        name: String,
        mut provider: ProviderConfig,
        expected: Option<u128>,
    ) -> Result<(), ProvidersError> {
        let state = &*self.0;
        let _write = state.writes.lock().await;
        let current = self.entries().get(&name).cloned();
        let plugin = state.plugins.get(&provider.plugin);
        if let Some(entry) = &current
            && let Some(stored) = &entry.stored.provider
        {
            if stored.plugin == provider.plugin {
                provider.homes = stored.homes.clone();
                if let Ok(plugin) = &plugin
                    && let Some(schema) = plugin.schema()
                {
                    crate::plugins::keep_secrets(schema, &stored.config, &mut provider.config);
                }
            } else if !stored.homes.records.is_empty() && Some(entry.stored.version) == expected {
                return Err(ProvidersError::Load(
                    "delete the workspace owner before replacing its plugin".into(),
                ));
            }
        }
        let unchanged = current
            .as_ref()
            .filter(|current| current.stored.provider.as_ref() == Some(&provider));
        if unchanged.is_none() && current.as_ref().map(|current| current.stored.version) != expected
        {
            return Err(ProvidersError::PreconditionFailed);
        }
        let plugin = plugin.map_err(ProvidersError::Load)?;
        state
            .plugins
            .requirements(&provider.plugin, &plugin, &provider.config)
            .await
            .map_err(ProvidersError::Load)?;
        if unchanged.is_some_and(|current| matches!(current.status, ProviderStatus::Loaded)) {
            return state
                .authentication
                .delete_unregistered(&name)
                .await
                .map_err(ProvidersError::Authentication);
        }
        if unchanged.is_none() {
            if current
                .as_ref()
                .is_some_and(|entry| !entry.uses(&provider.plugin))
                && self.hosts_workspaces(&name)
            {
                return Err(ProvidersError::Load(
                    "cannot replace the plugin of a workspace backend".into(),
                ));
            }
            self.approve(&name, &mut provider, &plugin).await?;
        }
        let loaded = self.load(&name, &provider, &plugin).await?;
        let version = match state
            .store
            .put(name.clone(), provider.clone(), expected)
            .await
        {
            Ok(version) => version,
            Err(error) => {
                loaded.discard().await;
                return Err(error);
            }
        };
        self.register(&name, loaded).await;
        let stored = StoredProvider {
            provider: Some(provider),
            version,
        };
        let status = ProviderStatus::Loaded;
        self.entries()
            .insert(name.clone(), ProviderEntry { stored, status });
        state
            .authentication
            .delete_unregistered(&name)
            .await
            .map_err(ProvidersError::Authentication)
    }

    async fn remove(&self, name: String, expected: u128) -> Result<(), ProvidersError> {
        let state = &*self.0;
        let write = state.writes.lock().await;
        let Some(mut entry) = self.entries().get(&name).cloned() else {
            return Err(ProvidersError::PreconditionFailed);
        };
        if entry.stored.version != expected {
            return Err(ProvidersError::PreconditionFailed);
        }
        let releases = self.releases(&name, &entry).await?;
        if !releases.is_empty() {
            let owner = entry.stored.provider.as_mut().expect("workspace owner");
            if !owner.homes.releasing {
                state.store.retire(name.clone(), expected).await?;
                owner.homes.releasing = true;
                entry.status =
                    ProviderStatus::Failed("workspace deletion pending; retry DELETE".into());
                self.entries().insert(name.clone(), entry.clone());
            }
        }
        let credentials = self.credentials().remove(&name);
        if let Some(credentials) = credentials {
            credentials.retire();
        }
        if let Some(provider) = state.registry.remove(&name) {
            provider.shutdown().await;
        }
        state.authentication.unregister(&name).await;
        let _write = if releases.is_empty() {
            write
        } else {
            drop(write);
            for release in &releases {
                release.run().await?;
            }
            state.writes.lock().await
        };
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

    async fn fetch(
        &self,
        url: String,
        name: Option<String>,
    ) -> Result<PluginPreview, ProvidersError> {
        let state = &*self.0;
        self.check_remote()?;
        let (sha256, plugin) = state
            .plugins
            .fetch(name.as_deref().unwrap_or(&url), &url)
            .await
            .map_err(ProvidersError::Load)?;
        let Some(name) = name else {
            return Ok(PluginPreview {
                sha256,
                plugin,
                providers: None,
            });
        };
        let mut providers = BTreeMap::new();
        for (provider, (entry, current)) in self.list() {
            let Some(stored) = entry.stored.provider.filter(|stored| stored.plugin == name) else {
                continue;
            };
            let config = &stored.config;
            let current = match &current {
                Some(current) => state
                    .plugins
                    .requirements(&name, current, config)
                    .await
                    .ok()
                    .flatten(),
                None => None,
            };
            let proposed = state
                .plugins
                .requirements(&name, &plugin, config)
                .await
                .map_err(|error| ErrorChain(&*error).to_string());
            providers.insert(provider, ProviderChange { current, proposed });
        }
        Ok(PluginPreview {
            sha256,
            plugin,
            providers: Some(providers),
        })
    }

    async fn install(
        &self,
        name: String,
        pinned: PinnedPlugin,
        replacements: BTreeMap<String, ProviderReplacement>,
        expected: Option<u128>,
    ) -> Result<(), ProvidersError> {
        let state = &*self.0;
        self.check_remote()?;
        if state.plugins.is_bundled(&name) {
            return Err(bundled(&name));
        }
        pinned
            .check()
            .map_err(|error| ProvidersError::Load(error.into()))?;
        let installed = || match state.plugins.installed_plugin(&name) {
            Some(PluginEntry {
                source: PluginSource::Installed(stored),
                plugin,
            }) => (Some(stored), plugin.ok()),
            _ => (None, None),
        };
        let fetched = match installed() {
            (Some(current), Some(plugin)) if current.plugin.as_ref() == Some(&pinned) => Ok(plugin),
            _ => state
                .plugins
                .load_pinned(&name, &pinned)
                .await
                .map(Arc::new),
        };
        let _write = state.writes.lock().await;
        let (current, loaded) = installed();
        let current_version = current.as_ref().map(|current| current.version);
        let pin_unchanged = current.is_some_and(|current| current.plugin.as_ref() == Some(&pinned));
        if !pin_unchanged && current_version != expected {
            return Err(ProvidersError::PreconditionFailed);
        }
        let was_loaded = loaded.is_some();
        let plugin = match loaded.filter(|_| pin_unchanged) {
            Some(plugin) => plugin,
            None => fetched.map_err(ProvidersError::Load)?,
        };
        let outdated = {
            let entries = self.entries();
            replacements
                .iter()
                .find(|(provider, replacement)| {
                    entries
                        .get(*provider)
                        .is_some_and(|entry| entry.stored.version != replacement.version)
                })
                .map(|(provider, _)| provider.clone())
        };
        let mut providers = self.replace_providers(&name, &plugin, replacements)?;
        let changed_providers = providers
            .values()
            .any(|(provider, entry)| entry.stored.provider.as_ref() != Some(provider));
        if pin_unchanged && !changed_providers {
            let loaded =
                |(_, entry): &(_, ProviderEntry)| matches!(entry.status, ProviderStatus::Loaded);
            if was_loaded && providers.values().all(loaded) {
                return self.delete_unregistered(providers.keys()).await;
            }
        } else if current_version != expected {
            return Err(ProvidersError::PreconditionFailed);
        } else if let Some(provider) = outdated {
            return Err(ProvidersError::ProviderChanged(provider));
        }

        let changed = self
            .provider_changes(&name, &plugin, &mut providers)
            .await?;
        let loaded = self.load_all(&name, &plugin, &providers).await?;
        let (version, versions) = match state
            .store
            .put_plugin(name.clone(), pinned.clone(), expected, changed)
            .await
        {
            Ok(versions) => versions,
            Err(error) => {
                for loaded in loaded {
                    loaded.discard().await;
                }
                return Err(error);
            }
        };
        for ((provider_name, _), loaded) in providers.iter().zip(loaded) {
            self.register(provider_name, loaded).await;
        }
        let names: Vec<_> = providers.keys().cloned().collect();
        let stored = StoredPlugin {
            plugin: Some(pinned),
            version,
        };
        self.publish(&name, stored, plugin, providers, &versions);
        self.delete_unregistered(&names).await
    }

    /// Shows an upgraded plugin and its providers' new records together.
    fn publish(
        &self,
        name: &str,
        stored: StoredPlugin,
        plugin: Arc<Plugin>,
        providers: BTreeMap<String, (ProviderConfig, ProviderEntry)>,
        versions: &BTreeMap<String, u128>,
    ) {
        let mut entries = self.entries();
        self.0.plugins.install(name, stored, plugin);
        for (provider_name, (provider, entry)) in providers {
            let version = versions
                .get(&provider_name)
                .copied()
                .unwrap_or(entry.stored.version);
            let stored = StoredProvider {
                provider: Some(provider),
                version,
            };
            let status = ProviderStatus::Loaded;
            entries.insert(provider_name, ProviderEntry { stored, status });
        }
    }

    /// Returns the stored providers of a plugin, each with its replacement applied if it has one.
    ///
    /// A replacement keeps the stored config or capabilities it omits, and write-only properties
    /// its config omits keep their stored values.
    fn replace_providers(
        &self,
        plugin_name: &str,
        plugin: &Plugin,
        mut replacements: BTreeMap<String, ProviderReplacement>,
    ) -> Result<BTreeMap<String, (ProviderConfig, ProviderEntry)>, ProvidersError> {
        let entries = self.entries();
        if let Some(provider) = replacements.keys().find(|provider| {
            entries
                .get(*provider)
                .is_none_or(|entry| !entry.uses(plugin_name))
        }) {
            let error = match entries.get(provider).map(|entry| &entry.stored.provider) {
                None => format!("unknown provider {provider}"),
                Some(None) => format!("provider {provider} cannot be read: {INVALID_RECORD}"),
                Some(Some(stored)) => format!("provider {provider} uses plugin {}", stored.plugin),
            };
            return Err(ProvidersError::Load(error.into()));
        }
        let mut providers = BTreeMap::new();
        for (name, entry, stored) in entries.iter().filter_map(|(name, entry)| {
            let stored = entry.stored.provider.as_ref()?;
            (stored.plugin == plugin_name).then_some((name, entry, stored))
        }) {
            if stored.homes.releasing {
                if replacements.contains_key(name) {
                    return Err(ProvidersError::Load(
                        "workspace deletion pending; retry DELETE".into(),
                    ));
                }
                continue;
            }
            let mut provider = stored.clone();
            if let Some(replacement) = replacements.remove(name) {
                if let Some(mut config) = replacement.config {
                    if let Some(schema) = plugin.schema() {
                        crate::plugins::keep_secrets(schema, &stored.config, &mut config);
                    }
                    provider.config = config;
                }
                if let Some(capabilities) = replacement.capabilities {
                    provider.capabilities = capabilities;
                }
            }
            providers.insert(name.clone(), (provider, entry.clone()));
        }
        Ok(providers)
    }

    /// Checks the grants of a plugin's replacements and collects the records to commit.
    async fn provider_changes(
        &self,
        name: &str,
        plugin: &Plugin,
        providers: &mut BTreeMap<String, (ProviderConfig, ProviderEntry)>,
    ) -> Result<BTreeMap<String, (ProviderConfig, u128)>, ProvidersError> {
        let mut changed = BTreeMap::new();
        for (owner, (provider, entry)) in providers {
            if entry.stored.provider.as_ref() != Some(provider) {
                if let Some(grant) = provider.capabilities.backend()
                    && self
                        .entries()
                        .get(&grant.provider)
                        .is_some_and(|entry| entry.uses(name))
                {
                    return Err(ProvidersError::Load(
                        "approve the workspace after publishing its backend".into(),
                    ));
                }
                self.approve(owner, provider, plugin).await?;
                changed.insert(owner.clone(), (provider.clone(), entry.stored.version));
            }
        }
        Ok(changed)
    }

    /// Loads providers from a plugin after checking their requirements, or none if any fails.
    async fn load_all(
        &self,
        plugin_name: &str,
        plugin: &Plugin,
        providers: &BTreeMap<String, (ProviderConfig, ProviderEntry)>,
    ) -> Result<Vec<Loaded>, ProvidersError> {
        let mut loaded = Vec::new();
        for (name, (provider, _)) in providers {
            let result = match self
                .0
                .plugins
                .requirements(plugin_name, plugin, &provider.config)
                .await
            {
                Ok(_) => self.load(name, provider, plugin).await,
                Err(error) => Err(ProvidersError::Load(error)),
            };
            let error = match result {
                Ok(provider) => {
                    loaded.push(provider);
                    continue;
                }
                Err(ProvidersError::Load(error)) => ProvidersError::Load(
                    format!(
                        "provider {name} could not be loaded: {}",
                        ErrorChain(error.as_ref())
                    )
                    .into(),
                ),
                Err(error) => error,
            };
            for provider in loaded {
                provider.discard().await;
            }
            return Err(error);
        }
        Ok(loaded)
    }

    async fn uninstall(&self, name: String, expected: u128) -> Result<(), ProvidersError> {
        let state = &*self.0;
        let _write = state.writes.lock().await;
        let Some(PluginEntry {
            source: PluginSource::Installed(current),
            ..
        }) = state.plugins.installed_plugin(&name)
        else {
            if state.plugins.is_bundled(&name) {
                return Err(bundled(&name));
            }
            return Err(ProvidersError::PreconditionFailed);
        };
        if current.version != expected {
            return Err(ProvidersError::PreconditionFailed);
        }
        if !state.plugins.is_bundled(&name) {
            let users: Vec<_> = self
                .entries()
                .iter()
                .filter(|(_, entry)| entry.uses(&name))
                .map(|(provider, _)| provider.clone())
                .collect();
            if !users.is_empty() {
                return Err(ProvidersError::Load(
                    format!("plugin {name} is used by providers {}", users.join(", ")).into(),
                ));
            }
        }
        state.store.delete_plugin(name.clone(), expected).await?;
        state.plugins.uninstall(&name);
        Ok(())
    }

    /// Rejects plugins from URLs in the sandbox.
    fn check_remote(&self) -> Result<(), ProvidersError> {
        if self.0.fleet.sandbox().is_some() {
            return Err(ProvidersError::Load(
                "plugins from a remote URL are not allowed in the sandbox".into(),
            ));
        }
        Ok(())
    }

    /// Builds a provider and describes its connections without changing anything.
    async fn load(
        &self,
        name: &str,
        provider: &ProviderConfig,
        plugin: &Plugin,
    ) -> Result<Loaded, ProvidersError> {
        let state = &*self.0;
        if provider.homes.releasing {
            return Err(ProvidersError::Load(
                "workspace deletion pending; retry DELETE".into(),
            ));
        }
        WasmRegistry::check_namespace(name).map_err(|error| ProvidersError::Load(error.into()))?;
        if state.fleet.sandbox().is_some()
            && let Some(access) = provider.outside_access()
        {
            return Err(ProvidersError::Load(
                format!("provider {name} uses {access}, which the sandbox does not allow").into(),
            ));
        }
        let credentials = state.authentication.scope(name);
        let capabilities = crate::plugins::capabilities_for(
            &state.plugins,
            &provider.capabilities,
            &state.registry,
            &state.nested_calls,
            &WeakProviders(Arc::downgrade(&self.0)),
            &state.fleet,
            name,
            &state.directory,
            &credentials,
        )
        .map_err(ProvidersError::Load)?;
        let origins = capabilities.http.clone();
        let config = provider;
        let provider = state
            .plugins
            .provider(plugin, &provider.config, capabilities)
            .map_err(|error| ProvidersError::Load(error.into()))?;
        let connections = tokio::time::timeout(
            crate::plugins::DESCRIBE_TIMEOUT,
            provider.connections(state.authentication.host_id()),
        )
        .await
        .map_err(|_| {
            ProvidersError::Load(
                "the provider did not describe its connections within 10 seconds".into(),
            )
        })
        .and_then(|connections| connections.map_err(|error| ProvidersError::Load(error.into())))
        .and_then(|connections| {
            state
                .authentication
                .prepare(name, &origins, connections)
                .map_err(|error| match error {
                    AuthenticationError::Invalid(_) => ProvidersError::Load(error.into()),
                    error => ProvidersError::Authentication(error),
                })
        });
        let connections = connections.and_then(|connections| {
            self.check_backend(name, config, &connections)?;
            Ok(connections)
        });
        let connections = match connections {
            Ok(connections) => connections,
            Err(error) => {
                provider.shutdown().await;
                return Err(error);
            }
        };
        Ok(Loaded {
            provider,
            credentials,
            connections,
        })
    }

    /// Puts a loaded provider and its connections in place of any it replaces.
    ///
    /// The replaced provider loses access to credentials and its workers stop.
    async fn register(&self, name: &str, loaded: Loaded) {
        let state = &*self.0;
        state.authentication.register(loaded.connections).await;
        let replaced = state
            .registry
            .insert(name, loaded.provider)
            .expect("provider names are valid");
        let credentials = self.credentials().insert(name.into(), loaded.credentials);
        if let Some(credentials) = credentials {
            credentials.retire();
        }
        if let Some(replaced) = replaced {
            replaced.shutdown().await;
        }
        state.authentication.probe();
    }

    /// Deletes the saved credentials of connections that providers no longer have.
    async fn delete_unregistered<'a>(
        &self,
        providers: impl IntoIterator<Item = &'a String>,
    ) -> Result<(), ProvidersError> {
        for name in providers {
            self.0
                .authentication
                .delete_unregistered(name)
                .await
                .map_err(ProvidersError::Authentication)?;
        }
        Ok(())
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

impl ProviderEntry {
    /// Returns whether the provider's record can be read and names a plugin.
    fn uses(&self, plugin: &str) -> bool {
        self.stored
            .provider
            .as_ref()
            .is_some_and(|provider| provider.plugin == plugin)
    }
}

impl WeakProviders {
    /// Returns the providers unless they were dropped.
    pub fn upgrade(&self) -> Option<Providers> {
        self.0.upgrade().map(Providers)
    }
}

impl Loaded {
    /// Stops a provider that will not be registered.
    async fn discard(self) {
        self.credentials.retire();
        self.provider.shutdown().await;
    }
}

fn bundled(name: &str) -> ProvidersError {
    ProvidersError::Load(
        format!("plugin {name} is bundled and cannot be changed through the API").into(),
    )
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
            Self::PreconditionFailed => f.write_str("version does not match"),
            Self::ProviderChanged(name) => write!(f, "version of provider {name} does not match"),
            Self::Load(_) => f.write_str("could not load provider"),
            Self::Release(_) => f.write_str("could not release provider workspace; retry DELETE"),
            Self::Store(context, _) => f.write_str(context),
            Self::Authentication(_) => f.write_str("could not update provider connections"),
        }
    }
}

impl Error for ProvidersError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Load(source) | Self::Release(source) | Self::Store(_, source) => {
                Some(source.as_ref())
            }
            Self::Authentication(source) => Some(source),
            Self::ShuttingDown | Self::PreconditionFailed | Self::ProviderChanged(_) => None,
        }
    }
}
