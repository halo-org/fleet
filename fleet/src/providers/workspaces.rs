use super::{ProviderEntry, ProviderStatus, Providers, ProvidersError, WeakProviders};
use crate::{
    AuthenticationError, Plugin, PreparedConnections, ProviderConfig, ProviderCredentials,
    plugins::Backend,
    workspace_locks::{LockingWorkspaces, ReleaseLock},
};
use fleet_kit::{
    Credential, Credentials, WorkspaceAccess, WorkspaceContext, WorkspaceId, WorkspaceName,
    WorkspaceResolvers, Workspaces,
};
use fleet_wasm::{WasmCapabilities, WasmCredentials, WasmRegistry, WasmWorkspaceAccess};
use fleet_workspaces::{Binding, ProviderWorkspace, WorkspaceError};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::collections::BTreeMap;

/// A provider keeps its homes when an administrator parks or switches its grant.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Homes {
    pub records: BTreeMap<String, Home>,
    pub releasing: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Home {
    id: WorkspaceId,
    plugin: String,
    connection: String,
    key: [u8; 32],
}

impl Home {
    async fn key(&self, credentials: &ProviderCredentials) -> Result<String, AuthenticationError> {
        let key = credentials.key(&self.connection).await?;
        if self.key != proof(self.id(), &key) {
            return Err(AuthenticationError::Invalid(
                "workspace backend key changed",
            ));
        }
        Ok(key)
    }

    pub const fn id(&self) -> WorkspaceId {
        self.id
    }
}

struct Access {
    providers: WeakProviders,
    owner: String,
    publication: ProviderCredentials,
}

struct HomeCredentials {
    credentials: ProviderCredentials,
    home: Home,
}

pub(super) struct Release {
    context: WorkspaceContext,
    registry: WasmRegistry,
    _lock: ReleaseLock,
}

impl WeakProviders {
    pub fn workspace(&self, owner: &str, publication: &ProviderCredentials) -> WasmWorkspaceAccess {
        WasmWorkspaceAccess::generation(Access {
            providers: self.clone(),
            owner: owner.into(),
            publication: publication.clone(),
        })
    }
}

impl Providers {
    /// Called under the provider write lock, before committing a changed grant.
    pub(super) async fn approve(
        &self,
        owner: &str,
        provider: &mut ProviderConfig,
        plugin: &Plugin,
    ) -> Result<(), ProvidersError> {
        let Some(grant) = provider.capabilities.backend() else {
            return Ok(());
        };
        if owner == grant.provider || self.0.fleet.sandbox().is_some() {
            return Err(denied("invalid workspace backend"));
        }
        let backend = self.backend(grant, plugin)?;
        let connection = self.connection(&grant.provider, &backend).await?;
        let credentials = self.backend_credentials(&grant.provider)?;
        let key = credentials
            .key(&connection)
            .await
            .map_err(ProvidersError::Authentication)?;
        let homes = &mut provider.homes.records;
        if let Some(home) = homes.get(&grant.provider) {
            if home.plugin != backend.plugin
                || home.connection != connection
                || home.key != proof(home.id, &key)
            {
                return Err(denied(
                    "workspace account changed; restore the original connection or use a different backend provider",
                ));
            }
        } else {
            let mut bytes = [0; 16];
            getrandom::fill(&mut bytes).map_err(|_| denied("could not allocate a workspace"))?;
            let id = u128::from_be_bytes(bytes).into();
            homes.insert(
                grant.provider.clone(),
                Home {
                    id,
                    plugin: backend.plugin,
                    connection,
                    key: proof(id, &key),
                },
            );
        }
        Ok(())
    }

    fn backend(
        &self,
        grant: &Backend,
        consumer: &Plugin,
    ) -> Result<ProviderConfig, ProvidersError> {
        let entry = self.loaded(&grant.provider)?;
        if entry.stored.version != grant.version {
            return Err(ProvidersError::ProviderChanged(grant.provider.clone()));
        }
        let backend = entry.stored.provider.expect("loaded provider");
        let component = self
            .0
            .plugins
            .get(&backend.plugin)
            .map_err(ProvidersError::Load)?;
        if grant.consumer_sha256 != consumer.sha256() || grant.sha256 != component.sha256() {
            return Err(denied("workspace component changed; review both plugins"));
        }
        if !leaf(&backend) {
            return Err(denied(
                "a workspace backend must be a leaf with credentials",
            ));
        }
        Ok(backend)
    }

    fn loaded(&self, name: &str) -> Result<ProviderEntry, ProvidersError> {
        self.entries()
            .get(name)
            .filter(|entry| matches!(entry.status, ProviderStatus::Loaded))
            .cloned()
            .ok_or_else(|| denied("workspace provider is not loaded"))
    }

    fn backend_credentials(&self, name: &str) -> Result<ProviderCredentials, ProvidersError> {
        self.credentials()
            .get(name)
            .cloned()
            .ok_or_else(|| denied("workspace provider is unavailable"))
    }

    async fn connection(
        &self,
        name: &str,
        backend: &ProviderConfig,
    ) -> Result<String, ProvidersError> {
        let registry = self.snapshot(name, backend, WasmCapabilities::default())?;
        tokio::time::timeout(
            crate::plugins::DESCRIBE_TIMEOUT,
            private_connection(&registry, &workspace(name)),
        )
        .await
        .map_err(|_| denied("workspace lookup timed out"))?
    }

    /// A fresh one-provider registry. Never follow the live namespace after admission.
    fn snapshot(
        &self,
        name: &str,
        provider: &ProviderConfig,
        capabilities: WasmCapabilities,
    ) -> Result<WasmRegistry, ProvidersError> {
        let registry = WasmRegistry::new();
        let component = self
            .0
            .plugins
            .get(&provider.plugin)
            .map_err(ProvidersError::Load)?;
        let provider = self
            .0
            .plugins
            .provider(&component, &provider.config, capabilities)
            .map_err(load)?;
        registry.insert(name, provider).map_err(load)?;
        Ok(registry)
    }

    fn destination(
        &self,
        name: &str,
        backend: &ProviderConfig,
        home: &Home,
    ) -> Result<WasmRegistry, ProvidersError> {
        if backend.plugin != home.plugin || !leaf(backend) {
            return Err(denied("workspace backend changed"));
        }
        let credentials = HomeCredentials {
            credentials: self.backend_credentials(name)?,
            home: home.clone(),
        };
        self.snapshot(
            name,
            backend,
            WasmCapabilities {
                credentials: Some(WasmCredentials::new(credentials)),
                http: backend.capabilities.origins().map_err(load)?,
                ..WasmCapabilities::default()
            },
        )
    }

    /// A referenced backend must retain the connection needed to recover or release homes.
    pub(super) fn check_backend(
        &self,
        name: &str,
        provider: &ProviderConfig,
        connections: &PreparedConnections,
    ) -> Result<(), ProvidersError> {
        for entry in self.entries().values() {
            if let Some(home) = entry
                .stored
                .provider
                .as_ref()
                .and_then(|p| p.homes.records.get(name))
                && (home.plugin != provider.plugin
                    || !leaf(provider)
                    || !connections.has_key(&home.connection))
            {
                return Err(denied(
                    "provider is required by a workspace; keep its plugin and connection",
                ));
            }
        }
        Ok(())
    }

    pub(super) fn hosts_workspaces(&self, name: &str) -> bool {
        self.entries().values().any(|entry| {
            entry
                .stored
                .provider
                .as_ref()
                .is_some_and(|p| p.homes.records.contains_key(name))
        })
    }

    pub(super) async fn releases(
        &self,
        name: &str,
        entry: &ProviderEntry,
    ) -> Result<Vec<Release>, ProvidersError> {
        if self.hosts_workspaces(name) {
            return Err(denied(
                "provider still hosts workspaces; delete their owners first",
            ));
        }
        let Some(owner) = &entry.stored.provider else {
            return Ok(Vec::new());
        };
        let mut releases = Vec::new();
        for (backend, home) in &owner.homes.records {
            let provider = self
                .loaded(backend)?
                .stored
                .provider
                .expect("loaded provider");
            let context = WorkspaceContext::private(workspace(backend), home.id, name.into());
            let lock = self
                .0
                .fleet
                .workspace_locks()
                .try_release(&context)
                .ok_or_else(|| denied("workspace is in use"))?;
            let registry = self.destination(backend, &provider, home)?;
            let connection = self.connection(backend, &provider).await?;
            if connection != home.connection {
                return Err(denied("workspace connection changed"));
            }
            let credentials = self.backend_credentials(backend)?;
            home.key(&credentials).await.map_err(|_| {
                denied("restore the original workspace backend key before deletion")
            })?;
            releases.push(Release {
                context,
                registry,
                _lock: lock,
            });
        }
        Ok(releases)
    }
}

impl Release {
    pub(super) async fn run(&self) -> Result<(), ProvidersError> {
        self.registry
            .release(&self.context)
            .await
            .map_err(|source| ProvidersError::Release(Box::new(source)))
    }
}

impl Access {
    async fn admit(
        &self,
    ) -> Result<ProviderWorkspace<LockingWorkspaces<WasmRegistry>>, ProvidersError> {
        let providers = self
            .providers
            .upgrade()
            .ok_or(ProvidersError::ShuttingDown)?;
        let _write = providers.0.writes.lock().await;
        if !providers
            .backend_credentials(&self.owner)?
            .same_publication(&self.publication)
        {
            return Err(denied("workspace grant is no longer current"));
        }
        let owner = providers
            .loaded(&self.owner)?
            .stored
            .provider
            .expect("loaded provider");
        let Some(grant) = owner.capabilities.backend() else {
            return Err(denied("workspace not granted"));
        };
        let plugin = providers
            .0
            .plugins
            .get(&owner.plugin)
            .map_err(ProvidersError::Load)?;
        let backend = providers.backend(grant, &plugin)?;
        let home = owner
            .homes
            .records
            .get(&grant.provider)
            .ok_or_else(|| denied("workspace not allocated"))?;
        let registry = providers.destination(&grant.provider, &backend, home)?;
        let workspaces = providers.0.fleet.workspace_locks().wrap(registry);
        let name = workspace(&grant.provider);
        workspaces
            .use_environment(&WorkspaceContext::private(
                name.clone(),
                home.id,
                self.owner.clone(),
            ))
            .await;
        Ok(ProviderWorkspace::new(
            workspaces,
            name,
            home.id,
            self.owner.clone(),
        ))
    }
}

impl WorkspaceAccess for Access {
    type Error = WorkspaceError;
    type Binding = Binding<LockingWorkspaces<WasmRegistry>>;

    async fn open(&self) -> Result<Self::Binding, WorkspaceError> {
        self.admit()
            .await
            .map_err(WorkspaceError::authorization)?
            .open()
            .await
    }
}

impl Credentials for HomeCredentials {
    type Error = AuthenticationError;

    async fn get(&self, name: &str) -> Result<Option<Credential>, AuthenticationError> {
        if name != self.home.connection {
            return Err(AuthenticationError::NotFound);
        }
        let key = self.home.key(&self.credentials).await?;
        Ok(Some(Credential::ApiKey(key)))
    }

    fn reject(
        &self,
        _: &str,
        _: Option<&str>,
        _: Option<&str>,
    ) -> impl Future<Output = Result<bool, AuthenticationError>> + Send {
        core::future::ready(Ok(false))
    }
}

fn proof(id: WorkspaceId, key: &str) -> [u8; 32] {
    Sha256::new()
        .chain_update(u128::from(id).to_be_bytes())
        .chain_update(key)
        .finalize()
        .into()
}

fn leaf(provider: &ProviderConfig) -> bool {
    provider.homes.records.is_empty() && provider.capabilities.can_host()
}

fn workspace(provider: &str) -> WorkspaceName {
    format!("{provider}:default").into()
}

async fn private_connection(
    registry: &WasmRegistry,
    name: &WorkspaceName,
) -> Result<String, ProvidersError> {
    if WorkspaceResolvers::get(registry, name)
        .await
        .map_err(load)?
        .is_some()
    {
        return Err(denied("a resolver cannot host a provider workspace"));
    }
    Workspaces::get(registry, name)
        .await
        .map_err(load)?
        .filter(|metadata| metadata.name == *name)
        .and_then(|metadata| {
            metadata
                .extensions
                .get("fleet.private-connection")?
                .as_str()
                .map(String::from)
        })
        .ok_or_else(|| denied("workspace backend does not isolate provider workspaces"))
}

fn denied(message: &'static str) -> ProvidersError {
    ProvidersError::Load(message.into())
}

fn load(error: fleet_wasm::WasmError) -> ProvidersError {
    ProvidersError::Load(error.into())
}
