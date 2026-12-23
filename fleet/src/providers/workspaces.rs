use super::{
    ProviderEntry, ProviderStatus, Providers, ProvidersError, WeakProviders, WorkspaceCleanup,
};
use crate::{ProviderConfig, plugins::DESCRIBE_TIMEOUT};
use fleet_core::Configured;
use fleet_kit::{Workspace, WorkspaceContext, WorkspaceName, Workspaces};
use fleet_wasm::{WasmProvider, WasmRegistry, WasmWorkspaceAccess};
use fleet_workspaces::FixedWorkspace;
use std::{collections::BTreeMap, sync::Arc};

impl ProviderConfig {
    fn environment(&self) -> Result<Option<WorkspaceContext>, ProvidersError> {
        match (self.workspace(), self.workspace_id) {
            (None, None) => Ok(None),
            (Some(workspace), Some(id)) => {
                crate::conventions::QualifiedName::try_from(workspace.name.to_string())
                    .map_err(|error| ProvidersError::Load(error.into()))?;
                Ok(Some(WorkspaceContext {
                    workspace: Configured {
                        name: workspace.name.clone(),
                        config: workspace.config.clone(),
                    },
                    agent_id: u128::from(id).into(),
                    id,
                }))
            }
            _ => Err(ProvidersError::Load(
                "invalid stored workspace allocation".into(),
            )),
        }
    }

    pub(super) fn prepare_workspace(
        &mut self,
        current: Option<&Self>,
    ) -> Result<(), ProvidersError> {
        if let Some(stored) = current {
            stored.environment()?;
            if stored.workspace_id.is_some()
                && (stored.plugin != self.plugin || stored.workspace() != self.workspace())
            {
                return Err(ProvidersError::Load(
                    "delete the provider before changing its plugin or workspace".into(),
                ));
            }
        }
        self.allocate_workspace()
    }
}

impl Providers {
    pub async fn workspaces(&self) -> Vec<Workspace> {
        let names: Vec<_> = self.entries().keys().cloned().collect();
        let mut workspaces = Vec::new();
        for provider in names {
            let name = format!("{provider}:default").into();
            match lookup(self.registry(), &name).await {
                Ok(Some(workspace)) => workspaces.push(workspace),
                Ok(None) => {}
                Err(error) => eprintln!("Could not describe workspace {name}: {}", error.reason()),
            }
        }
        workspaces
    }

    pub(super) fn check_backend(
        &self,
        name: &str,
        replacement: Option<&ProviderConfig>,
    ) -> Result<(), ProvidersError> {
        let entries = self.entries();
        if let Some(new) = replacement
            && let Some(entry) = entries.get(name)
            && let Some(old) = config(entry)
            && (old.same_backend(new)
                || (old.plugin == new.plugin && matches!(entry.status, ProviderStatus::Failed(_))))
        {
            return Ok(());
        }
        if let Some((owner, _)) = entries
            .iter()
            .find(|(_, entry)| config(entry).and_then(ProviderConfig::backend) == Some(name))
        {
            return Err(ProvidersError::Load(
                format!("provider {name} supplies the workspace of {owner}; delete {owner} first")
                    .into(),
            ));
        }
        Ok(())
    }

    pub(super) async fn check_exports(
        &self,
        name: &str,
        provider: &WasmProvider,
    ) -> Result<(), ProvidersError> {
        let names: Vec<_> = self
            .entries()
            .values()
            .filter_map(config)
            .filter(|owner| owner.backend() == Some(name))
            .filter_map(|owner| owner.workspace().map(|workspace| workspace.name.clone()))
            .collect();
        if !names.is_empty() {
            let registry = WasmRegistry::new();
            registry
                .insert(name, provider.clone())
                .expect("valid namespace");
            for name in names {
                require(&registry, &name).await?;
            }
        }
        Ok(())
    }

    pub(super) async fn workspace_access(
        &self,
        owner: &str,
        provider: &ProviderConfig,
    ) -> Result<Option<WasmWorkspaceAccess>, ProvidersError> {
        let Some(context) = provider.environment()? else {
            return Ok(None);
        };
        check_dependencies(&self.entries(), owner, provider)?;
        require(self.registry(), &context.workspace.name).await?;
        let backend = provider.backend().expect("valid namespace").to_owned();
        let providers = WeakProviders(Arc::downgrade(&self.0));
        let owner = owner.to_owned();
        Ok(Some(WasmWorkspaceAccess::provider(move || {
            let providers = providers.upgrade()?;
            let registry = WasmRegistry::new();
            registry
                .insert(&backend, providers.registry().get(&backend)?)
                .expect("valid namespace");
            let workspaces = providers
                .0
                .fleet
                .workspace_locks()
                .try_wrap(registry, &context)?;
            let entries = providers.entries();
            if config(entries.get(&owner)?)?.workspace_id != Some(context.id)
                || providers.registry().get(&owner).is_none()
            {
                return None;
            }
            Some(FixedWorkspace::new(context.clone(), workspaces))
        })))
    }

    pub(super) async fn release_workspace(
        &self,
        entry: &ProviderEntry,
        cleanup: WorkspaceCleanup,
    ) -> Result<(), ProvidersError> {
        if let Some(provider) = config(entry)
            && let Some(context) = provider.environment()?
        {
            let _lock = self
                .0
                .fleet
                .workspace_locks()
                .try_release(&context)
                .ok_or_else(|| {
                    ProvidersError::Load(
                        "provider workspace is still in use; retry deletion when calls finish"
                            .into(),
                    )
                })?;
            if cleanup == WorkspaceCleanup::Abandon {
                eprintln!(
                    "Abandoned workspace {} (ID {}). Release it by hand.",
                    context.workspace.name,
                    u128::from(context.id)
                );
                return Ok(());
            }
            require(self.registry(), &context.workspace.name).await?;
            self.registry()
                .release(&context)
                .await
                .map_err(ProvidersError::Release)?;
        }
        Ok(())
    }
}

const fn config(entry: &ProviderEntry) -> Option<&ProviderConfig> {
    entry.stored.provider.as_ref()
}

fn check_dependencies(
    entries: &BTreeMap<String, ProviderEntry>,
    owner: &str,
    provider: &ProviderConfig,
) -> Result<(), ProvidersError> {
    let mut next = provider.backend();
    for _ in 0..=entries.len() {
        let Some(name) = next else { return Ok(()) };
        if name == owner {
            break;
        }
        next = entries
            .get(name)
            .and_then(config)
            .and_then(ProviderConfig::backend);
    }
    Err(ProvidersError::Load(
        "provider workspace references contain a cycle".into(),
    ))
}

async fn require(registry: &WasmRegistry, name: &WorkspaceName) -> Result<(), ProvidersError> {
    lookup(registry, name)
        .await?
        .ok_or_else(|| ProvidersError::Load(format!("unknown concrete workspace {name}").into()))?;
    Ok(())
}

async fn lookup(
    registry: &WasmRegistry,
    name: &WorkspaceName,
) -> Result<Option<Workspace>, ProvidersError> {
    let workspace = tokio::time::timeout(DESCRIBE_TIMEOUT, Workspaces::get(registry, name))
        .await
        .map_err(|_| ProvidersError::Load(format!("workspace {name} lookup timed out").into()))?
        .map_err(|error| ProvidersError::Load(error.into()))?;
    if workspace
        .as_ref()
        .is_some_and(|workspace| workspace.name != *name)
    {
        return Err(ProvidersError::Load(
            format!("workspace {name} returned another name").into(),
        ));
    }
    Ok(workspace)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn workspace_allocations_are_not_supplied_or_repaired_by_clients() {
        let mut request = json!({
            "plugin": "model",
            "capabilities": { "workspace": { "name": "backend:default" } }
        });
        let stored: ProviderConfig = serde_json::from_value(request.clone()).unwrap();
        stored.clone().prepare_workspace(Some(&stored)).unwrap_err();
        request["workspace_id"] = json!("00000000000000000000000000000001");
        serde_json::from_value::<ProviderConfig>(request).unwrap_err();
    }
}
