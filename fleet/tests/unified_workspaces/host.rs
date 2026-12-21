//! Test-only application policy. The only thing the component gets is an opener.

use core::{error::Error, fmt};
use fleet_kit::{
    BoundWorkspace, WorkspaceAccess, WorkspaceCommand, WorkspaceContext, WorkspaceId,
    WorkspaceName, WorkspaceOutput, WorkspaceWrite, Workspaces, WorkspacesErrorKind,
};
use fleet_workspaces::{Binding, ProviderWorkspace, WorkspaceError};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    sync::{Arc, Weak},
};
use tokio::sync::{OwnedRwLockReadGuard, RwLock};

/// An admin selects a backend publication. No role, config, names of VMs or IDs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Approval {
    pub provider: String,
    pub version: String,
}

/// A trusted concrete snapshot and a verified installation/account namespace.
pub struct Backend<W> {
    pub publication: Approval,
    pub scope: String,
    pub workspaces: W,
}

#[derive(Default, Serialize, Deserialize)]
pub struct Records {
    active: BTreeMap<String, Slot>,
    detached: BTreeMap<WorkspaceId, Slot>,
}

#[derive(Serialize, Deserialize)]
struct Slot {
    owner: String,
    plugin: String,
    approval: Approval,
    scope: String,
    id: WorkspaceId,
    #[serde(skip)]
    generation: Arc<()>,
}

impl Slot {
    fn name(&self) -> WorkspaceName {
        format!("{}:default", self.approval.provider).into()
    }
}

pub struct Host<W>(Arc<RwLock<Catalog<W>>>);

struct Catalog<W> {
    records: Records,
    backend: Backend<W>,
}

pub struct Access<W> {
    host: Weak<RwLock<Catalog<W>>>,
    owner: String,
    generation: Weak<()>,
}

pub struct Lease<W> {
    view: Binding<W>,
    _guard: OwnedRwLockReadGuard<Catalog<W>>,
}

#[derive(Debug)]
pub enum Failure {
    Denied,
    Busy,
    BackendChanged,
    Workspace(WorkspaceError),
    Release(Box<dyn Error + Send>),
}

impl<W> Host<W> {
    pub fn new(records: Records, backend: Backend<W>) -> Self {
        Self(Arc::new(RwLock::new(Catalog { records, backend })))
    }

    pub fn snapshot(&self) -> Vec<u8> {
        serde_json::to_vec(&self.0.try_read().unwrap().records).unwrap()
    }

    pub fn replace_backend(&self, backend: Backend<W>) -> Result<(), Failure> {
        self.0.try_write().map_err(|_| Failure::Busy)?.backend = backend;
        Ok(())
    }

    /// Models publication after approval, not validation, preview or an idempotent PUT.
    pub fn publish(
        &self,
        owner: &str,
        plugin: &str,
        approval: Approval,
    ) -> Result<WorkspaceId, Failure> {
        let mut catalog = self.0.try_write().map_err(|_| Failure::Busy)?;
        if owner == approval.provider || catalog.backend.scope.is_empty() {
            return Err(Failure::Denied);
        }
        if approval != catalog.backend.publication {
            return Err(Failure::BackendChanged);
        }
        let scope = catalog.backend.scope.clone();
        let records = &mut catalog.records;
        if let Some(old) = records.active.get_mut(owner)
            && old.plugin == plugin
            && old.approval.provider == approval.provider
            && old.scope == scope
        {
            old.approval = approval;
            old.generation = Arc::new(());
            return Ok(old.id);
        }
        let id = loop {
            let mut bytes = [0; 16];
            getrandom::fill(&mut bytes).unwrap();
            let id = u128::from_be_bytes(bytes).into();
            if !records.detached.contains_key(&id)
                && !records.active.values().any(|slot| slot.id == id)
            {
                break id;
            }
        };
        records.detach(owner);
        records.active.insert(
            owner.into(),
            Slot {
                owner: owner.into(),
                plugin: plugin.into(),
                approval,
                scope,
                id,
                generation: Arc::new(()),
            },
        );
        Ok(id)
    }

    /// Called by the host for a published consumer. No name lookup in guest code.
    pub fn access(&self, owner: &str) -> Result<Access<W>, Failure> {
        let catalog = self.0.try_read().map_err(|_| Failure::Busy)?;
        let slot = catalog.records.active.get(owner).ok_or(Failure::Denied)?;
        Ok(Access {
            host: Arc::downgrade(&self.0),
            owner: owner.into(),
            generation: Arc::downgrade(&slot.generation),
        })
    }

    pub fn revoke(&self, owner: &str) -> Result<(), Failure> {
        self.0
            .try_write()
            .map_err(|_| Failure::Busy)?
            .records
            .detach(owner);
        Ok(())
    }

    /// Explicit admin cleanup. Do not open first, follow a reused name or forget failed deletes.
    pub async fn purge(&self, id: WorkspaceId, confirmed: &Approval) -> Result<(), Failure>
    where
        W: Workspaces<Error: Send> + Send + Sync,
    {
        let mut catalog = self.0.try_write().map_err(|_| Failure::Busy)?;
        let slot = catalog.records.detached.get(&id).ok_or(Failure::Denied)?;
        let context = WorkspaceContext::private(slot.name(), id, slot.owner.clone());
        catalog
            .checked(slot, confirmed)?
            .release(&context)
            .await
            .map_err(|e| Failure::Release(Box::new(e)))?;
        catalog.records.detached.remove(&id);
        Ok(())
    }
}

impl Records {
    fn detach(&mut self, owner: &str) {
        if let Some(slot) = self.active.remove(owner) {
            self.detached.insert(slot.id, slot);
        }
    }
}

impl<W> Catalog<W> {
    fn checked(&self, slot: &Slot, approval: &Approval) -> Result<&W, Failure> {
        if *approval != self.backend.publication
            || approval.provider != slot.approval.provider
            || slot.scope != self.backend.scope
        {
            return Err(Failure::BackendChanged);
        }
        Ok(&self.backend.workspaces)
    }
}

impl<W: Workspaces<Error: Send> + Clone + Send + Sync> WorkspaceAccess for Access<W> {
    type Error = Failure;
    type Binding = Lease<W>;

    async fn open(&self) -> Result<Self::Binding, Failure> {
        let catalog = self
            .host
            .upgrade()
            .ok_or(Failure::Denied)?
            .read_owned()
            .await;
        let slot = catalog
            .records
            .active
            .get(&self.owner)
            .filter(|slot| self.generation.ptr_eq(&Arc::downgrade(&slot.generation)))
            .ok_or(Failure::Denied)?;
        let backend = catalog.checked(slot, &slot.approval)?;
        let private =
            ProviderWorkspace::new(backend.clone(), slot.name(), slot.id, slot.owner.clone());
        let view = private.open().await.map_err(Failure::Workspace)?;
        Ok(Lease {
            view,
            _guard: catalog,
        })
    }
}

impl<W: Workspaces<Error: Send> + Send + Sync> BoundWorkspace for Lease<W> {
    type Error = Failure;

    async fn read(&self, path: &str, limit: u64) -> Result<Vec<u8>, Failure> {
        self.view
            .read(path, limit)
            .await
            .map_err(Failure::Workspace)
    }
    async fn write(&self, file: WorkspaceWrite) -> Result<(), Failure> {
        self.view.write(file).await.map_err(Failure::Workspace)
    }
    async fn exec(
        &self,
        retry: bool,
        command: WorkspaceCommand,
    ) -> Result<WorkspaceOutput, Failure> {
        self.view
            .exec(retry, command)
            .await
            .map_err(Failure::Workspace)
    }
    async fn cancel(&self, id: &str) -> Result<(), Failure> {
        self.view.cancel(id).await.map_err(Failure::Workspace)
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Denied => "environment grant is not active",
            Self::Busy => "environment in use",
            Self::BackendChanged => "environment backend changed",
            Self::Workspace(_) => "private environment operation failed",
            Self::Release(_) => "private environment cleanup failed",
        })
    }
}

impl Error for Failure {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Workspace(source) => Some(source),
            Self::Release(source) => Some(source.as_ref()),
            _ => None,
        }
    }
}

impl fleet_core::Error<WorkspacesErrorKind> for Failure {
    fn kind(&self) -> WorkspacesErrorKind {
        match self {
            Self::Workspace(source) => source.kind(),
            Self::Denied | Self::BackendChanged => WorkspacesErrorKind::InvalidConfiguration,
            _ => WorkspacesErrorKind::Other,
        }
    }
}
