//! Test-only slice of provider registration. Only `Access::exec` crosses the guest boundary.

use fleet_core::{Configured, JsonObject};
use fleet_kit::{WorkspaceCommand, WorkspaceContext, WorkspaceId, WorkspaceOutput, Workspaces};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    sync::{Arc, Weak},
};
use tokio::sync::RwLock;

/// The admin's grant, not the plugin's configuration or setup requirement.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Grants {
    environment: Option<Target>,
}

/// One approved backend incarnation, not a late lookup by name.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Target {
    pub provider: String,
    pub version: String,
}

/// A trusted snapshot containing just this Sprites backend.
pub struct Sprites<W> {
    pub target: Target,
    /// Trusted resource namespace, or None if the backend does not support isolation.
    pub private_scope: Option<String>,
    pub workspaces: W,
}

/// Stored beside provider records. The guest never receives this data.
#[derive(Default, Serialize, Deserialize)]
pub struct Records {
    active: BTreeMap<String, Binding>,
    detached: BTreeMap<WorkspaceId, (String, Binding)>,
}

#[derive(Serialize, Deserialize)]
struct Binding {
    plugin: String,
    target: Target,
    scope: String,
    id: WorkspaceId,
    #[serde(skip)]
    instance: Arc<()>,
}

pub struct Host<W>(Arc<RwLock<Catalog<W>>>);

struct Catalog<W> {
    records: Records,
    backend: Option<Sprites<W>>,
}

pub struct Access<W> {
    host: Weak<RwLock<Catalog<W>>>,
    owner: String,
    instance: Weak<()>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Failure<E> {
    Denied,
    Busy,
    BackendChanged,
    Workspace(E),
}

impl<W: Workspaces<Error: Send> + Send + Sync> Host<W> {
    pub fn new(records: Records, backend: Sprites<W>) -> Self {
        Self(Arc::new(RwLock::new(Catalog {
            records,
            backend: Some(backend),
        })))
    }

    pub fn snapshot(&self) -> Vec<u8> {
        serde_json::to_vec(&self.0.try_read().unwrap().records).unwrap()
    }

    pub fn replace_backend(&self, backend: Option<Sprites<W>>) -> Result<(), Failure<W::Error>> {
        self.0.try_write().map_err(|_| Failure::Busy)?.backend = backend;
        Ok(())
    }

    /// Models registration of a new instance, not preview, validation or a no-op PUT.
    pub fn put(&self, owner: &str, plugin: &str, grants: Grants) -> Result<(), Failure<W::Error>> {
        let Some(target) = grants.environment else {
            return self.delete(owner);
        };
        if target.provider == owner {
            return Err(Failure::Denied);
        }
        let mut catalog = self.0.try_write().map_err(|_| Failure::Busy)?;
        let (scope, _) = catalog.approved(&target)?;
        let scope = scope.to_owned();
        let records = &mut catalog.records;
        if let Some(old) = records.active.get_mut(owner)
            && old.plugin == plugin
            && old.target.provider == target.provider
            && old.scope == scope
        {
            old.target = target;
            old.instance = Arc::new(());
            return Ok(());
        }
        let binding = Binding {
            plugin: plugin.into(),
            target,
            scope,
            id: private_id(),
            instance: Arc::new(()),
        };
        records.detach(owner);
        records.active.insert(owner.into(), binding);
        Ok(())
    }

    /// Injected by the host into a running provider, not looked up by guest-supplied name.
    pub fn access(&self, owner: &str) -> Result<Access<W>, Failure<W::Error>> {
        let catalog = self.0.try_read().map_err(|_| Failure::Busy)?;
        let binding = catalog.records.active.get(owner).ok_or(Failure::Denied)?;
        catalog.backend(binding, &binding.target)?;
        Ok(Access {
            host: Arc::downgrade(&self.0),
            owner: owner.into(),
            instance: Arc::downgrade(&binding.instance),
        })
    }

    /// Revocation does not delete external data.
    pub fn delete(&self, owner: &str) -> Result<(), Failure<W::Error>> {
        let mut catalog = self.0.try_write().map_err(|_| Failure::Busy)?;
        catalog.records.detach(owner);
        Ok(())
    }

    /// Explicit admin cleanup. Keep the record on failure, including a missing backend.
    pub async fn purge(
        &self,
        id: WorkspaceId,
        confirmed: &Target,
    ) -> Result<(), Failure<W::Error>> {
        let mut catalog = self.0.try_write().map_err(|_| Failure::Busy)?;
        let (_, binding) = catalog.records.detached.get(&id).ok_or(Failure::Denied)?;
        catalog
            .backend(binding, confirmed)?
            .release(&binding.context())
            .await
            .map_err(Failure::Workspace)?;
        catalog.records.detached.remove(&id);
        Ok(())
    }
}

impl Records {
    fn detach(&mut self, owner: &str) {
        if let Some(binding) = self.active.remove(owner) {
            self.detached.insert(binding.id, (owner.into(), binding));
        }
    }
}

impl<W: Workspaces> Catalog<W> {
    fn approved(&self, target: &Target) -> Result<(&str, &W), Failure<W::Error>> {
        let backend = self
            .backend
            .as_ref()
            .filter(|backend| backend.target == *target)
            .ok_or(Failure::BackendChanged)?;
        let scope = backend.private_scope.as_deref().ok_or(Failure::Denied)?;
        Ok((scope, &backend.workspaces))
    }

    fn backend(&self, binding: &Binding, target: &Target) -> Result<&W, Failure<W::Error>> {
        let (scope, workspaces) = self.approved(target)?;
        if target.provider != binding.target.provider || scope != binding.scope {
            return Err(Failure::BackendChanged);
        }
        Ok(workspaces)
    }
}

impl<W: Workspaces + Send + Sync> Access<W> {
    pub async fn exec(
        &self,
        is_retry: bool,
        command: &WorkspaceCommand,
    ) -> Result<WorkspaceOutput, Failure<W::Error>> {
        let host = self.host.upgrade().ok_or(Failure::Denied)?;
        let catalog = host.read().await;
        let binding = catalog
            .records
            .active
            .get(&self.owner)
            .filter(|binding| self.instance.ptr_eq(&Arc::downgrade(&binding.instance)))
            .ok_or(Failure::Denied)?;
        let workspaces = catalog.backend(binding, &binding.target)?;
        let context = binding.context();
        workspaces
            .open(&context)
            .await
            .map_err(Failure::Workspace)?;
        workspaces
            .exec(&context, is_retry, command)
            .await
            .map_err(Failure::Workspace)
    }
}

impl Binding {
    fn context(&self) -> WorkspaceContext {
        WorkspaceContext {
            workspace: Configured {
                name: format!("{}:default", self.target.provider).into(),
                config: JsonObject::new(),
            },
            id: self.id,
            // Required by today's ABI but ignored by Sprites. Never used for authorization.
            agent_id: 0.into(),
        }
    }
}

// Scratch compatibility adapter for today's fleet-<hex> names, not a kit ID convention.
const PREFIX: u32 = 0xf1ee_7000;

fn private_id() -> WorkspaceId {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).unwrap();
    bytes[..4].copy_from_slice(&PREFIX.to_be_bytes());
    u128::from_be_bytes(bytes).into()
}

impl<W: Workspaces + Sync> Sprites<W> {
    /// Representative agent dispatch, separate from the consumer capability.
    pub async fn agent_exec(
        &self,
        context: &WorkspaceContext,
        command: &WorkspaceCommand,
    ) -> Result<WorkspaceOutput, Failure<W::Error>> {
        if reserved(context) {
            return Err(Failure::Denied);
        }
        self.workspaces
            .exec(context, false, command)
            .await
            .map_err(Failure::Workspace)
    }
}

/// This guard would be needed for every agent operation, including cancel and release.
fn reserved(context: &WorkspaceContext) -> bool {
    u128::from(context.id) >> 96 == u128::from(PREFIX)
        || context
            .workspace
            .config
            .get("sprite")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|name| name.starts_with(&format!("fleet-{PREFIX:08x}")))
}
