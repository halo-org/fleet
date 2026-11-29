use crate::{ProviderConfig, ProvidersError};
use redb::{ReadableDatabase as _, ReadableTable as _, TableDefinition};
use std::{collections::BTreeMap, fs, path::Path, sync::Arc};

const PROVIDERS: TableDefinition<&str, (u128, &[u8])> = TableDefinition::new("providers");
const VERSIONS: TableDefinition<&str, u128> = TableDefinition::new("versions");
const LATEST_VERSION: &str = "latest";

/// Stored providers.
///
/// Provider configs can contain secrets, so only the owner can access the database.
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
            let version = versions
                .get(LATEST_VERSION)
                .map_err(save)?
                .map_or(0, |version| version.value())
                .checked_add(1)
                .expect("provider versions do not overflow");
            versions.insert(LATEST_VERSION, version).map_err(save)?;
            let record = serde_json::to_vec(&provider)
                .map_err(|error| ProvidersError::store("could not encode provider", error))?;
            providers
                .insert(name.as_str(), (version, record.as_slice()))
                .map_err(save)?;
            drop((providers, versions));
            transaction.commit().map_err(save)?;
            Ok(version)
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
}

fn decode((version, provider): (u128, &[u8])) -> StoredProvider {
    let provider = serde_json::from_slice(provider).ok();
    StoredProvider { provider, version }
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
