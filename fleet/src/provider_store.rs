use crate::{PinnedPlugin, ProviderConfig, ProvidersError};
use redb::{ReadableDatabase as _, ReadableTable as _, Table, TableDefinition};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fs, path::Path, sync::Arc};

const PROVIDERS: TableDefinition<&str, (u128, &[u8])> = TableDefinition::new("providers");
const PLUGINS: TableDefinition<&str, (u128, &[u8])> = TableDefinition::new("plugins");
const VERSIONS: TableDefinition<&str, u128> = TableDefinition::new("versions");
const LATEST_VERSION: &str = "latest";

/// Stored providers and installed plugins.
///
/// Provider configs can contain secrets, so only the owner can access the database.
/// Versions are unique across providers and plugins.
#[derive(Clone)]
pub struct ProviderStore(Arc<redb::Database>);

/// A stored provider and its version.
#[derive(Clone)]
pub struct StoredProvider {
    /// The provider, or `None` if this version of Fleet cannot read its record.
    pub provider: Option<ProviderConfig>,
    /// The version, used by edits' preconditions.
    pub version: u128,
}

/// A stored installed plugin and its version.
#[derive(Clone)]
pub struct StoredPlugin {
    /// The plugin's pinned component, or `None` if this version of Fleet cannot read its record.
    pub plugin: Option<PinnedPlugin>,
    /// The version, used by edits' preconditions.
    pub version: u128,
}

impl ProviderStore {
    /// Opens the store in a directory.
    pub fn open(directory: &Path) -> Result<Self, ProvidersError> {
        fs::create_dir_all(directory)
            .map_err(|error| ProvidersError::store("could not create provider directory", error))?;
        let path = directory.join("providers.db");
        let mut options = fs::OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
            fs::set_permissions(directory, fs::Permissions::from_mode(0o700)).map_err(|error| {
                ProvidersError::store("could not protect provider directory", error)
            })?;
            options.mode(0o600);
        }
        options
            .open(&path)
            .map_err(|error| ProvidersError::store("could not create provider database", error))?;
        let database = redb::Database::create(path)
            .map_err(|error| ProvidersError::store("could not open provider database", error))?;
        Self::new(database)
    }

    /// Opens an empty store in memory.
    pub fn memory() -> Result<Self, ProvidersError> {
        let database = redb::Database::builder()
            .create_with_backend(redb::backends::InMemoryBackend::new())
            .map_err(|error| ProvidersError::store("could not create provider database", error))?;
        Self::new(database)
    }

    fn new(database: redb::Database) -> Result<Self, ProvidersError> {
        let transaction = database.begin_write().map_err(initialize)?;
        transaction.open_table(PROVIDERS).map_err(initialize)?;
        transaction.open_table(PLUGINS).map_err(initialize)?;
        transaction.open_table(VERSIONS).map_err(initialize)?;
        transaction.commit().map_err(initialize)?;
        Ok(Self(Arc::new(database)))
    }

    /// Lists the stored providers, including those whose records cannot be read.
    pub fn list(&self) -> Result<BTreeMap<String, StoredProvider>, ProvidersError> {
        let transaction = self.0.begin_read().map_err(read)?;
        let table = transaction.open_table(PROVIDERS).map_err(read)?;
        let mut providers = BTreeMap::new();
        for entry in table.iter().map_err(read)? {
            let (name, record) = entry.map_err(read)?;
            providers.insert(name.value().to_owned(), decode(record.value()));
        }
        Ok(providers)
    }

    /// Lists the installed plugins, including those whose records cannot be read.
    pub fn plugins(&self) -> Result<BTreeMap<String, StoredPlugin>, ProvidersError> {
        let transaction = self.0.begin_read().map_err(read_plugins)?;
        let table = transaction.open_table(PLUGINS).map_err(read_plugins)?;
        let mut plugins = BTreeMap::new();
        for entry in table.iter().map_err(read_plugins)? {
            let (name, record) = entry.map_err(read_plugins)?;
            plugins.insert(name.value().to_owned(), decode_plugin(record.value()));
        }
        Ok(plugins)
    }

    /// Creates or replaces a provider if its version matches, returning the stored version.
    ///
    /// An `expected` version of `None` creates the provider only if it does not exist.
    /// Writing the stored provider again succeeds regardless and keeps its version.
    pub async fn put(
        &self,
        name: String,
        provider: ProviderConfig,
        expected: Option<u128>,
    ) -> Result<u128, ProvidersError> {
        let database = self.0.clone();
        tokio::task::spawn_blocking(move || {
            let transaction = database.begin_write().map_err(save)?;
            let mut providers = transaction.open_table(PROVIDERS).map_err(save)?;
            let current = providers
                .get(name.as_str())
                .map_err(save)?
                .map(|record| decode(record.value()));
            if let Some(current) = &current
                && current.provider.as_ref() == Some(&provider)
            {
                return Ok(current.version);
            }
            if current.map(|current| current.version) != expected {
                return Err(ProvidersError::PreconditionFailed);
            }
            let mut versions = transaction.open_table(VERSIONS).map_err(save)?;
            let version = next_version(&mut versions).map_err(save)?;
            insert_provider(&mut providers, &name, &provider, version)?;
            drop((providers, versions));
            transaction.commit().map_err(save)?;
            Ok(version)
        })
        .await
        .expect("provider writer completes")
    }

    /// Records an irreversible deletion before the first remote release. Keep the same
    /// precondition so the original DELETE can resume after a crash.
    pub async fn retire(&self, name: String, expected: u128) -> Result<(), ProvidersError> {
        let database = self.0.clone();
        tokio::task::spawn_blocking(move || {
            let transaction = database.begin_write().map_err(save)?;
            let mut providers = transaction.open_table(PROVIDERS).map_err(save)?;
            let mut provider = providers
                .get(name.as_str())
                .map_err(save)?
                .map(|record| decode(record.value()))
                .filter(|current| current.version == expected)
                .and_then(|current| current.provider)
                .ok_or(ProvidersError::PreconditionFailed)?;
            provider.homes.releasing = true;
            insert_provider(&mut providers, &name, &provider, expected)?;
            drop(providers);
            transaction.commit().map_err(save)
        })
        .await
        .expect("provider writer completes")
    }

    /// Deletes a provider if its version matches.
    pub async fn delete(&self, name: String, expected: u128) -> Result<(), ProvidersError> {
        let database = self.0.clone();
        tokio::task::spawn_blocking(move || {
            let transaction = database.begin_write().map_err(delete)?;
            let mut providers = transaction.open_table(PROVIDERS).map_err(delete)?;
            let version = providers
                .get(name.as_str())
                .map_err(delete)?
                .map(|record| record.value().0);
            if version != Some(expected) {
                return Err(ProvidersError::PreconditionFailed);
            }
            providers.remove(name.as_str()).map_err(delete)?;
            drop(providers);
            transaction.commit().map_err(delete)
        })
        .await
        .expect("provider writer completes")
    }

    /// Creates or replaces an installed plugin and replaces providers in one transaction.
    ///
    /// An `expected` version of `None` creates the plugin only if it does not exist. Each
    /// provider is given with the version it replaces. Writing the stored plugin again without
    /// providers succeeds regardless and keeps its version. Returns the stored versions of the
    /// plugin and the providers.
    pub async fn put_plugin(
        &self,
        name: String,
        plugin: PinnedPlugin,
        expected: Option<u128>,
        providers: BTreeMap<String, (ProviderConfig, u128)>,
    ) -> Result<(u128, BTreeMap<String, u128>), ProvidersError> {
        let database = self.0.clone();
        tokio::task::spawn_blocking(move || {
            let transaction = database.begin_write().map_err(save_plugin)?;
            let mut plugins = transaction.open_table(PLUGINS).map_err(save_plugin)?;
            let current = plugins
                .get(name.as_str())
                .map_err(save_plugin)?
                .map(|record| decode_plugin(record.value()));
            if let Some(current) = &current
                && current.plugin.as_ref() == Some(&plugin)
                && providers.is_empty()
            {
                return Ok((current.version, BTreeMap::new()));
            }
            if current.map(|current| current.version) != expected {
                return Err(ProvidersError::PreconditionFailed);
            }
            let mut versions = transaction.open_table(VERSIONS).map_err(save_plugin)?;
            let mut stored = transaction.open_table(PROVIDERS).map_err(save_plugin)?;
            let mut provider_versions = BTreeMap::new();
            for (provider_name, (provider, expected)) in providers {
                let version = stored
                    .get(provider_name.as_str())
                    .map_err(save_plugin)?
                    .map(|record| record.value().0);
                if version != Some(expected) {
                    return Err(ProvidersError::PreconditionFailed);
                }
                let version = next_version(&mut versions).map_err(save_plugin)?;
                insert_provider(&mut stored, &provider_name, &provider, version)?;
                provider_versions.insert(provider_name, version);
            }
            let version = next_version(&mut versions).map_err(save_plugin)?;
            let record = serde_json::to_vec(&plugin)
                .map_err(|error| ProvidersError::store("could not encode plugin", error))?;
            plugins
                .insert(name.as_str(), (version, record.as_slice()))
                .map_err(save_plugin)?;
            drop((plugins, versions, stored));
            transaction.commit().map_err(save_plugin)?;
            Ok((version, provider_versions))
        })
        .await
        .expect("plugin writer completes")
    }

    /// Deletes an installed plugin if its version matches.
    pub async fn delete_plugin(&self, name: String, expected: u128) -> Result<(), ProvidersError> {
        let database = self.0.clone();
        tokio::task::spawn_blocking(move || {
            let transaction = database.begin_write().map_err(delete_plugin)?;
            let mut plugins = transaction.open_table(PLUGINS).map_err(delete_plugin)?;
            let version = plugins
                .get(name.as_str())
                .map_err(delete_plugin)?
                .map(|record| record.value().0);
            if version != Some(expected) {
                return Err(ProvidersError::PreconditionFailed);
            }
            plugins.remove(name.as_str()).map_err(delete_plugin)?;
            drop(plugins);
            transaction.commit().map_err(delete_plugin)
        })
        .await
        .expect("plugin writer completes")
    }
}

fn next_version(versions: &mut Table<&str, u128>) -> Result<u128, redb::StorageError> {
    let version = versions
        .get(LATEST_VERSION)?
        .map_or(0, |version| version.value())
        .checked_add(1)
        .expect("versions do not overflow");
    versions.insert(LATEST_VERSION, version)?;
    Ok(version)
}

/// Keep host allocations out of the API type's wire format. Providers without
/// allocations continue to use the original record format.
#[derive(Deserialize, Serialize)]
struct WithHomes {
    provider: ProviderConfig,
    homes: crate::providers::Homes,
}

fn insert_provider(
    providers: &mut Table<&str, (u128, &[u8])>,
    name: &str,
    provider: &ProviderConfig,
    version: u128,
) -> Result<(), ProvidersError> {
    let record = if provider.homes.records.is_empty() {
        serde_json::to_vec(provider)
    } else {
        serde_json::to_vec(&WithHomes {
            provider: provider.clone(),
            homes: provider.homes.clone(),
        })
    }
    .map_err(|error| ProvidersError::store("could not encode provider", error))?;
    providers
        .insert(name, (version, record.as_slice()))
        .map_err(save)?;
    Ok(())
}

fn decode((version, provider): (u128, &[u8])) -> StoredProvider {
    let provider = serde_json::from_slice(provider).ok().or_else(|| {
        let WithHomes {
            mut provider,
            homes,
        } = serde_json::from_slice(provider).ok()?;
        provider.homes = homes;
        Some(provider)
    });
    StoredProvider { provider, version }
}

fn decode_plugin((version, plugin): (u128, &[u8])) -> StoredPlugin {
    let plugin = serde_json::from_slice(plugin).ok();
    StoredPlugin { plugin, version }
}

fn initialize(error: impl Into<redb::Error>) -> ProvidersError {
    ProvidersError::store("could not initialize provider database", error.into())
}

fn read(error: impl Into<redb::Error>) -> ProvidersError {
    ProvidersError::store("could not read providers", error.into())
}

fn save(error: impl Into<redb::Error>) -> ProvidersError {
    ProvidersError::store("could not save provider", error.into())
}

fn delete(error: impl Into<redb::Error>) -> ProvidersError {
    ProvidersError::store("could not delete provider", error.into())
}

fn read_plugins(error: impl Into<redb::Error>) -> ProvidersError {
    ProvidersError::store("could not read plugins", error.into())
}

fn save_plugin(error: impl Into<redb::Error>) -> ProvidersError {
    ProvidersError::store("could not save plugin", error.into())
}

fn delete_plugin(error: impl Into<redb::Error>) -> ProvidersError {
    ProvidersError::store("could not delete plugin", error.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::assert_matches;

    fn provider(plugin: &str) -> ProviderConfig {
        let provider = format!(
            r#"{{ "plugin": "{plugin}", "config": {{ "ratio": 0.13889468037959326866 }} }}"#
        );
        serde_json::from_str(&provider).unwrap()
    }

    #[test]
    fn writes_check_versions_and_persist() {
        let directory = std::env::temp_dir().join(format!(
            "fleet-providers-{}",
            crate::oauth::random_value().unwrap()
        ));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();

        runtime.block_on(async {
            let store = ProviderStore::open(&directory).unwrap();
            let name = || "example".to_owned();
            let created = store.put(name(), provider("first"), None).await.unwrap();
            let error = store.put(name(), provider("second"), None).await;
            assert_matches!(error, Err(ProvidersError::PreconditionFailed));
            let error = store.put(name(), provider("second"), Some(0)).await;
            assert_matches!(error, Err(ProvidersError::PreconditionFailed));
            let unchanged = store.put(name(), provider("first"), None).await.unwrap();
            assert_eq!(unchanged, created);
            let replaced = store
                .put(name(), provider("second"), Some(created))
                .await
                .unwrap();
            assert!(replaced > created);
            drop(store);

            let store = ProviderStore::open(&directory).unwrap();
            let stored = store.list().unwrap().remove("example").unwrap();
            assert_eq!(stored.provider, Some(provider("second")));
            assert_eq!(stored.version, replaced);
            let unchanged = store.put(name(), provider("second"), None).await.unwrap();
            assert_eq!(unchanged, replaced);
            let error = store.delete(name(), created).await;
            assert_matches!(error, Err(ProvidersError::PreconditionFailed));
            store.delete(name(), replaced).await.unwrap();
            assert!(store.list().unwrap().is_empty());
            let recreated = store.put(name(), provider("first"), None).await.unwrap();
            assert!(recreated > replaced);
        });

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&directory), 0o700);
            assert_eq!(mode(&directory.join("providers.db")), 0o600);
        }
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn plugins_and_their_providers_are_written_together() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();

        runtime.block_on(async {
            let store = ProviderStore::memory().unwrap();
            let name = || "custom".to_owned();
            let pinned = |digit: &str| PinnedPlugin {
                url: "https://example.com/plugin.wasm".into(),
                sha256: digit.repeat(64),
            };
            let replaced =
                |version| BTreeMap::from([("work".into(), (provider("other"), version))]);
            let created = store
                .put("work".into(), provider("custom"), None)
                .await
                .unwrap();
            let (installed, versions) = store
                .put_plugin(name(), pinned("a"), None, BTreeMap::new())
                .await
                .unwrap();
            assert!(installed > created);
            assert!(versions.is_empty());
            let (unchanged, _) = store
                .put_plugin(name(), pinned("a"), Some(0), BTreeMap::new())
                .await
                .unwrap();
            assert_eq!(unchanged, installed);

            for (expected, provider) in [(None, created), (Some(installed), installed)] {
                let error = store
                    .put_plugin(name(), pinned("b"), expected, replaced(provider))
                    .await;
                assert_matches!(error, Err(ProvidersError::PreconditionFailed));
            }
            let stored = store.plugins().unwrap().remove("custom").unwrap();
            assert_eq!(stored.plugin, Some(pinned("a")));
            assert_eq!(stored.version, installed);
            let work = store.list().unwrap().remove("work").unwrap();
            assert_eq!(work.provider, Some(provider("custom")));
            assert_eq!(work.version, created);

            let (upgraded, versions) = store
                .put_plugin(name(), pinned("b"), Some(installed), replaced(created))
                .await
                .unwrap();
            assert!(upgraded > installed);
            let work = store.list().unwrap().remove("work").unwrap();
            assert_eq!(work.provider, Some(provider("other")));
            assert_eq!(versions, BTreeMap::from([("work".into(), work.version)]));
            assert_ne!(work.version, upgraded);
            let stored = store.plugins().unwrap().remove("custom").unwrap();
            assert_eq!(stored.plugin, Some(pinned("b")));
            assert_eq!(stored.version, upgraded);

            let (edited, versions) = store
                .put_plugin(name(), pinned("b"), Some(upgraded), replaced(work.version))
                .await
                .unwrap();
            assert!(edited > upgraded);
            assert_eq!(versions.len(), 1);
            let error = store
                .put_plugin(
                    name(),
                    pinned("b"),
                    Some(upgraded),
                    replaced(versions["work"]),
                )
                .await;
            assert_matches!(error, Err(ProvidersError::PreconditionFailed));

            let error = store.delete_plugin(name(), upgraded).await;
            assert_matches!(error, Err(ProvidersError::PreconditionFailed));
            store.delete_plugin(name(), edited).await.unwrap();
            assert!(store.plugins().unwrap().is_empty());
            assert_eq!(store.list().unwrap().len(), 1);
        });
    }

    #[test]
    fn unreadable_records_can_be_replaced_and_deleted() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();

        runtime.block_on(async {
            let store = ProviderStore::memory().unwrap();
            let name = || "example".to_owned();
            let created = store.put(name(), provider("first"), None).await.unwrap();
            invalidate(&store, PROVIDERS, "example");
            let stored = store.list().unwrap().remove("example").unwrap();
            assert_eq!(stored.provider, None);
            assert_eq!(stored.version, created);
            let error = store.put(name(), provider("first"), None).await;
            assert_matches!(error, Err(ProvidersError::PreconditionFailed));
            let replaced = store
                .put(name(), provider("first"), Some(created))
                .await
                .unwrap();
            let stored = store.list().unwrap().remove("example").unwrap();
            assert_eq!(stored.provider, Some(provider("first")));
            assert_eq!(stored.version, replaced);
            invalidate(&store, PROVIDERS, "example");
            store.delete(name(), replaced).await.unwrap();
            assert!(store.list().unwrap().is_empty());

            let pinned = PinnedPlugin {
                url: "https://example.com/plugin.wasm".into(),
                sha256: "a".repeat(64),
            };
            let (installed, _) = store
                .put_plugin(name(), pinned.clone(), None, BTreeMap::new())
                .await
                .unwrap();
            invalidate(&store, PLUGINS, "example");
            let stored = store.plugins().unwrap().remove("example").unwrap();
            assert_eq!(stored.plugin, None);
            assert_eq!(stored.version, installed);
            let error = store
                .put_plugin(name(), pinned.clone(), None, BTreeMap::new())
                .await;
            assert_matches!(error, Err(ProvidersError::PreconditionFailed));
            let (replaced, _) = store
                .put_plugin(name(), pinned.clone(), Some(installed), BTreeMap::new())
                .await
                .unwrap();
            let stored = store.plugins().unwrap().remove("example").unwrap();
            assert_eq!(stored.plugin, Some(pinned));
            invalidate(&store, PLUGINS, "example");
            store.delete_plugin(name(), replaced).await.unwrap();
            assert!(store.plugins().unwrap().is_empty());
        });
    }

    /// Replaces a record with one this version of Fleet cannot read, keeping its version.
    fn invalidate(store: &ProviderStore, table: TableDefinition<&str, (u128, &[u8])>, name: &str) {
        let transaction = store.0.begin_write().unwrap();
        let mut records = transaction.open_table(table).unwrap();
        let version = records.get(name).unwrap().unwrap().value().0;
        records
            .insert(name, (version, br#"{ "removed": true }"#.as_slice()))
            .unwrap();
        drop(records);
        transaction.commit().unwrap();
    }
}
