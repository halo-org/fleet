use crate::AuthenticationError;
use redb::{ReadableDatabase as _, TableDefinition};
use serde::{Serialize, de::DeserializeOwned};
use std::{collections::BTreeSet, fs, path::Path, sync::Arc};

const RECORDS: TableDefinition<&str, &[u8]> = TableDefinition::new("credentials");

pub struct CredentialStore(Arc<redb::Database>);

impl CredentialStore {
    pub fn open(directory: &Path) -> Result<Self, AuthenticationError> {
        fs::create_dir_all(directory).map_err(|error| {
            AuthenticationError::source("could not create credential directory", error)
        })?;
        let path = directory.join("credentials.db");
        let mut options = fs::OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
            fs::set_permissions(directory, fs::Permissions::from_mode(0o700)).map_err(|error| {
                AuthenticationError::source("could not protect credential directory", error)
            })?;
            options.mode(0o600);
        }
        options.open(&path).map_err(|error| {
            AuthenticationError::source("could not create credential database", error)
        })?;
        let database = redb::Database::create(path).map_err(|error| {
            AuthenticationError::source("could not open credential database", error)
        })?;
        Self::new(database)
    }

    pub fn memory() -> Result<Self, AuthenticationError> {
        let database = redb::Database::builder()
            .create_with_backend(redb::backends::InMemoryBackend::new())
            .map_err(|error| {
                AuthenticationError::source("could not create credential database", error)
            })?;
        Self::new(database)
    }

    fn new(database: redb::Database) -> Result<Self, AuthenticationError> {
        let transaction = database.begin_write().map_err(|error| {
            AuthenticationError::source("could not initialize credential database", error)
        })?;
        transaction.open_table(RECORDS).map_err(|error| {
            AuthenticationError::source("could not initialize credential database", error)
        })?;
        transaction.commit().map_err(|error| {
            AuthenticationError::source("could not initialize credential database", error)
        })?;
        Ok(Self(Arc::new(database)))
    }

    pub fn get<T: DeserializeOwned>(&self, key: &str) -> Result<Option<T>, AuthenticationError> {
        let transaction = self
            .0
            .begin_read()
            .map_err(|error| AuthenticationError::source("could not read credentials", error))?;
        let table = transaction
            .open_table(RECORDS)
            .map_err(|error| AuthenticationError::source("could not read credentials", error))?;
        table
            .get(key)
            .map_err(|error| AuthenticationError::source("could not read credentials", error))?
            .map(|record| serde_json::from_slice(record.value()))
            .transpose()
            .map_err(|_| AuthenticationError::Unreadable)
    }

    pub async fn put(
        &self,
        key: String,
        value: &(impl Serialize + Sync),
    ) -> Result<(), AuthenticationError> {
        let bytes = serde_json::to_vec(value)
            .map_err(|error| AuthenticationError::source("could not encode credentials", error))?;
        let database = self.0.clone();
        tokio::task::spawn_blocking(move || {
            let transaction = database.begin_write().map_err(|error| {
                AuthenticationError::source("could not save credentials", error)
            })?;
            transaction
                .open_table(RECORDS)
                .map_err(|error| AuthenticationError::source("could not save credentials", error))?
                .insert(key.as_str(), bytes.as_slice())
                .map_err(|error| {
                    AuthenticationError::source("could not save credentials", error)
                })?;
            transaction
                .commit()
                .map_err(|error| AuthenticationError::source("could not save credentials", error))
        })
        .await
        .expect("credential writer completes")
    }

    /// Deletes the records of a provider's connections, except those in `keep`.
    pub async fn delete_provider(
        &self,
        namespace: &str,
        keep: BTreeSet<String>,
    ) -> Result<(), AuthenticationError> {
        let (start, end) = (format!("{namespace}:"), format!("{namespace};"));
        let database = self.0.clone();
        tokio::task::spawn_blocking(move || {
            let transaction = database.begin_write().map_err(|error| {
                AuthenticationError::source("could not delete credentials", error)
            })?;
            transaction
                .open_table(RECORDS)
                .map_err(|error| {
                    AuthenticationError::source("could not delete credentials", error)
                })?
                .retain_in(start.as_str()..end.as_str(), |key, _| keep.contains(key))
                .map_err(|error| {
                    AuthenticationError::source("could not delete credentials", error)
                })?;
            transaction
                .commit()
                .map_err(|error| AuthenticationError::source("could not delete credentials", error))
        })
        .await
        .expect("credential writer completes")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ErrorChain;

    #[test]
    fn unreadable_records_are_not_quoted() {
        let store = CredentialStore::memory().unwrap();
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(store.put("record".into(), &"leaked-secret"))
            .unwrap();

        let error = store.get::<u64>("record").unwrap_err();

        assert_eq!(
            ErrorChain(&error).to_string(),
            "could not read saved credentials"
        );
    }
}
