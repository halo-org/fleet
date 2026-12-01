use crate::{
    WasmCapability, WasmState,
    bindings::{roles, types},
};
use core::fmt;
use fleet_core::{
    AgentId, Configured, Role, RoleCompaction, RoleName, RoleParameter, RoleParameterTarget,
};
use fleet_kit::{RoleStore, RoleStoreErrorKind, RoleVersion, StoredRole};
use futures_util::future::BoxFuture;
use std::{collections::BTreeMap, sync::Arc};
use wasmtime::component::{Accessor, HasSelf};

/// Roles available to WebAssembly tool calls.
///
/// Each tool call receives role access from the agent factory.
#[derive(Clone)]
pub struct WasmRoles(Arc<dyn Fn(AgentId) -> WasmAgentRoles + Send + Sync>);

/// Role access for a single agent's tool call.
#[derive(Clone)]
pub struct WasmAgentRoles {
    provider: Arc<dyn RolesObject>,
    writable: bool,
}

trait RolesObject: Send + Sync {
    fn list(&self) -> BoxFuture<'_, Result<Vec<roles::StoredRole>, roles::RolesError>>;
    fn get(
        &self,
        name: String,
    ) -> BoxFuture<'_, Result<Option<roles::StoredRole>, roles::RolesError>>;
    fn put(
        &self,
        idempotency_key: String,
        role: roles::Role,
        expected: Option<roles::RoleVersion>,
    ) -> BoxFuture<'_, Result<(), roles::RolesError>>;
    fn delete(
        &self,
        idempotency_key: String,
        name: String,
        expected: roles::RoleVersion,
    ) -> BoxFuture<'_, Result<(), roles::RolesError>>;
}

impl WasmRoles {
    /// Supplies a factory for agent-scoped role access.
    pub fn new<R: RoleStore + Send + Sync + 'static>(
        factory: impl Fn(AgentId) -> R + Send + Sync + 'static,
    ) -> Self {
        Self(Arc::new(move |id| WasmAgentRoles {
            provider: Arc::new(factory(id)),
            writable: true,
        }))
    }

    /// Restricts the capability to reading roles.
    #[must_use]
    pub fn read_only(self) -> Self {
        Self(Arc::new(move |id| {
            let mut roles = (self.0)(id);
            roles.writable = false;
            roles
        }))
    }

    pub(crate) fn for_agent(&self, id: AgentId) -> WasmAgentRoles {
        (self.0)(id)
    }
}

impl fmt::Debug for WasmRoles {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WasmRoles").finish_non_exhaustive()
    }
}

impl<R: RoleStore + Send + Sync> RolesObject for R {
    fn list(&self) -> BoxFuture<'_, Result<Vec<roles::StoredRole>, roles::RolesError>> {
        Box::pin(async move {
            RoleStore::roles(self)
                .await
                .map_err(|source| error(&source))?
                .into_iter()
                .map(TryInto::try_into)
                .collect()
        })
    }

    fn get(
        &self,
        name: String,
    ) -> BoxFuture<'_, Result<Option<roles::StoredRole>, roles::RolesError>> {
        Box::pin(async move {
            RoleStore::role(self, &name.into())
                .await
                .map_err(|source| error(&source))?
                .map(TryInto::try_into)
                .transpose()
        })
    }

    fn put(
        &self,
        idempotency_key: String,
        role: roles::Role,
        expected: Option<roles::RoleVersion>,
    ) -> BoxFuture<'_, Result<(), roles::RolesError>> {
        Box::pin(async move {
            let role = Role::try_from(role)?;
            RoleStore::put_role(self, &idempotency_key, &role, expected.map(Into::into))
                .await
                .map_err(|source| error(&source))
        })
    }

    fn delete(
        &self,
        idempotency_key: String,
        name: String,
        expected: roles::RoleVersion,
    ) -> BoxFuture<'_, Result<(), roles::RolesError>> {
        Box::pin(async move {
            RoleStore::delete_role(self, &idempotency_key, &name.into(), expected.into())
                .await
                .map_err(|source| error(&source))
        })
    }
}

impl roles::Host for WasmState {}

impl roles::HostWithStore<WasmState> for HasSelf<WasmState> {
    async fn list(
        store: &Accessor<WasmState, Self>,
    ) -> Result<Vec<roles::StoredRole>, roles::RolesError> {
        host(store)?.provider.list().await
    }

    async fn get(
        store: &Accessor<WasmState, Self>,
        name: String,
    ) -> Result<Option<roles::StoredRole>, roles::RolesError> {
        host(store)?.provider.get(name).await
    }

    async fn put(
        store: &Accessor<WasmState, Self>,
        idempotency_key: String,
        role: roles::Role,
        expected: Option<roles::RoleVersion>,
    ) -> Result<(), roles::RolesError> {
        writable(store)?
            .provider
            .put(idempotency_key, role, expected)
            .await
    }

    async fn delete(
        store: &Accessor<WasmState, Self>,
        idempotency_key: String,
        name: String,
        expected: roles::RoleVersion,
    ) -> Result<(), roles::RolesError> {
        writable(store)?
            .provider
            .delete(idempotency_key, name, expected)
            .await
    }
}

fn host(
    store: &Accessor<WasmState, HasSelf<WasmState>>,
) -> Result<WasmAgentRoles, roles::RolesError> {
    store.with(|mut access| {
        let state = access.get();
        state.roles().ok_or_else(|| roles::RolesError {
            kind: roles::RolesErrorKind::Other,
            message: state.unavailable(WasmCapability::Roles, "roles are not available"),
        })
    })
}

fn writable(
    store: &Accessor<WasmState, HasSelf<WasmState>>,
) -> Result<WasmAgentRoles, roles::RolesError> {
    let host = host(store)?;
    if !host.writable {
        return Err(roles::RolesError {
            kind: roles::RolesErrorKind::Other,
            message: "role writes are not allowed".into(),
        });
    }
    Ok(host)
}

impl TryFrom<StoredRole> for roles::StoredRole {
    type Error = roles::RolesError;

    fn try_from(value: StoredRole) -> Result<Self, Self::Error> {
        Ok(Self {
            role: value.role.try_into()?,
            version: value.version.into(),
        })
    }
}

impl TryFrom<Role> for roles::Role {
    type Error = roles::RolesError;

    fn try_from(value: Role) -> Result<Self, Self::Error> {
        if !value.toolkits.is_empty() {
            return Err(toolkits(&value.name));
        }

        let parameters = value
            .parameters
            .into_iter()
            .map(|(name, parameter)| {
                Ok(roles::RoleParameter {
                    name: name.into(),
                    target: match parameter.target {
                        RoleParameterTarget::Model(path) => roles::RoleParameterTarget::Model(path),
                        RoleParameterTarget::Tool(alias, path) => {
                            roles::RoleParameterTarget::Tool((alias.into(), path))
                        }
                        RoleParameterTarget::Toolkit(..) => return Err(toolkits(&value.name)),
                        RoleParameterTarget::Extensions(path) => {
                            roles::RoleParameterTarget::Extensions(path)
                        }
                    },
                    extensions: crate::convert::json(&parameter.extensions),
                })
            })
            .collect::<Result<_, _>>()?;

        Ok(Self {
            name: value.name.into(),
            parameters,
            model: configured(value.model),
            tools: value
                .tools
                .into_iter()
                .map(|(alias, tool)| roles::RoleTool {
                    alias: alias.into(),
                    tool: configured(tool),
                })
                .collect(),
            system_prompt: value.system_prompt,
            compaction: value.compaction.map(|compaction| roles::RoleCompaction {
                threshold: compaction.threshold,
                instructions: compaction.instructions,
            }),
            extensions: crate::convert::json(&value.extensions),
        })
    }
}

impl TryFrom<roles::Role> for Role {
    type Error = roles::RolesError;

    fn try_from(value: roles::Role) -> Result<Self, Self::Error> {
        let mut parameters = BTreeMap::new();
        for parameter in value.parameters {
            let target = match parameter.target {
                roles::RoleParameterTarget::Model(path) => RoleParameterTarget::Model(path),
                roles::RoleParameterTarget::Tool((alias, path)) => {
                    RoleParameterTarget::Tool(alias.into(), path)
                }
                roles::RoleParameterTarget::Extensions(path) => {
                    RoleParameterTarget::Extensions(path)
                }
            };
            let extensions = object(&parameter.extensions)?;
            if parameters
                .insert(
                    parameter.name.clone().into(),
                    RoleParameter { target, extensions },
                )
                .is_some()
            {
                return Err(invalid(format!(
                    "duplicate parameter name {}",
                    parameter.name
                )));
            }
        }
        let mut tools = BTreeMap::new();
        for tool in value.tools {
            if tools
                .insert(tool.alias.clone().into(), configured_from(tool.tool)?)
                .is_some()
            {
                return Err(invalid(format!("duplicate tool alias {}", tool.alias)));
            }
        }
        Ok(Self {
            name: value.name.into(),
            parameters,
            model: configured_from(value.model)?,
            tools,
            toolkits: BTreeMap::new(),
            system_prompt: value.system_prompt,
            compaction: value.compaction.map(|compaction| RoleCompaction {
                threshold: compaction.threshold,
                instructions: compaction.instructions,
            }),
            extensions: object(&value.extensions)?,
        })
    }
}

impl From<RoleVersion> for roles::RoleVersion {
    fn from(version: RoleVersion) -> Self {
        let version = u128::from(version);
        Self {
            high: u64::try_from(version >> 64).expect("high bits fit in u64"),
            low: u64::try_from(version & u128::from(u64::MAX)).expect("low bits fit in u64"),
        }
    }
}

impl From<roles::RoleVersion> for RoleVersion {
    fn from(version: roles::RoleVersion) -> Self {
        ((u128::from(version.high) << 64) | u128::from(version.low)).into()
    }
}

fn configured<N: Into<String>>(value: Configured<N>) -> types::Configured {
    types::Configured {
        name: value.name.into(),
        config: crate::convert::json(&value.config),
    }
}

fn configured_from<N: From<String>>(
    value: types::Configured,
) -> Result<Configured<N>, roles::RolesError> {
    Ok(Configured {
        name: value.name.into(),
        config: object(&value.config)?,
    })
}

fn object(value: &str) -> Result<fleet_core::JsonObject, roles::RolesError> {
    serde_json::from_str(value).map_err(|source| invalid(source.to_string()))
}

fn toolkits(role: &RoleName) -> roles::RolesError {
    invalid(format!(
        "role {role} has toolkits, which cannot be passed to WebAssembly plugins"
    ))
}

const fn invalid(message: String) -> roles::RolesError {
    roles::RolesError {
        kind: roles::RolesErrorKind::InvalidRole,
        message,
    }
}

fn error(error: &impl fleet_core::Error<RoleStoreErrorKind>) -> roles::RolesError {
    let mut message = error.to_string();
    let mut source = error.source();
    while let Some(error) = source {
        message.push_str(": ");
        message.push_str(&error.to_string());
        source = error.source();
    }
    roles::RolesError {
        kind: match error.kind() {
            RoleStoreErrorKind::PreconditionFailed => roles::RolesErrorKind::PreconditionFailed,
            RoleStoreErrorKind::IdempotencyConflict => roles::RolesErrorKind::IdempotencyConflict,
            RoleStoreErrorKind::InvalidRole => roles::RolesErrorKind::InvalidRole,
            RoleStoreErrorKind::Other => roles::RolesErrorKind::Other,
        },
        message,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::WasmEnvironment;
    use core::assert_matches;
    use fleet_core::JsonObject;
    use serde_json::json;
    use wasmtime::{Config, Engine, Store};

    fn role() -> Role {
        let json = |value: serde_json::Value| value.as_object().unwrap().clone();
        Role {
            name: "reviewer".into(),
            parameters: BTreeMap::from([(
                "effort".into(),
                RoleParameter {
                    target: RoleParameterTarget::Tool("shell".into(), vec!["timeout".into()]),
                    extensions: json(json!({ "fleet.title": "Effort" })),
                },
            )]),
            model: Configured {
                name: "openai:gpt".into(),
                config: json(json!({ "effort": "high" })),
            },
            tools: BTreeMap::from([(
                "shell".into(),
                Configured {
                    name: "tools:shell".into(),
                    config: JsonObject::new(),
                },
            )]),
            toolkits: BTreeMap::new(),
            system_prompt: "Review code.".into(),
            compaction: Some(RoleCompaction {
                threshold: Some(1000),
                instructions: None,
            }),
            extensions: json(json!({ "fleet.title": "Reviewer" })),
        }
    }

    #[test]
    fn host_writes_and_reads_roles() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let roles = Arc::new(fleet_store::Store::memory().unwrap());
                let mut state = WasmState::new(WasmEnvironment::default(), None);
                state.set_roles(Some(
                    WasmRoles::new(move |_| roles.clone()).for_agent(1.into()),
                ));
                let mut config = Config::new();
                config.wasm_component_model_async(true);
                let mut store = Store::new(&Engine::new(&config).unwrap(), state);

                store
                    .run_concurrent(async |accessor| {
                        <HasSelf<WasmState> as roles::HostWithStore<WasmState>>::put(
                            accessor,
                            "key".into(),
                            role().try_into().unwrap(),
                            None,
                        )
                        .await
                        .unwrap();
                        let stored = <HasSelf<WasmState> as roles::HostWithStore<WasmState>>::get(
                            accessor,
                            "reviewer".into(),
                        )
                        .await
                        .unwrap()
                        .unwrap();
                        assert_eq!(Role::try_from(stored.role.clone()).unwrap(), role());

                        <HasSelf<WasmState> as roles::HostWithStore<WasmState>>::put(
                            accessor,
                            "again".into(),
                            stored.role,
                            Some(stored.version),
                        )
                        .await
                        .unwrap();
                        let again = <HasSelf<WasmState> as roles::HostWithStore<WasmState>>::get(
                            accessor,
                            "reviewer".into(),
                        )
                        .await
                        .unwrap()
                        .unwrap();
                        assert_eq!(
                            RoleVersion::from(again.version),
                            RoleVersion::from(stored.version)
                        );

                        let error = <HasSelf<WasmState> as roles::HostWithStore<WasmState>>::put(
                            accessor,
                            "other".into(),
                            role().try_into().unwrap(),
                            None,
                        )
                        .await
                        .unwrap_err();
                        assert_matches!(error.kind, roles::RolesErrorKind::PreconditionFailed);
                    })
                    .await
                    .unwrap();
            });
    }

    #[test]
    fn host_deletes_roles_once() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let roles = Arc::new(fleet_store::Store::memory().unwrap());
                roles.put_role("seed", &role(), None).await.unwrap();
                let version = roles
                    .role(&"reviewer".into())
                    .await
                    .unwrap()
                    .unwrap()
                    .version;
                let mut state = WasmState::new(WasmEnvironment::default(), None);
                state.set_roles(Some(
                    WasmRoles::new(move |_| roles.clone()).for_agent(1.into()),
                ));
                let mut config = Config::new();
                config.wasm_component_model_async(true);
                let mut store = Store::new(&Engine::new(&config).unwrap(), state);

                store
                    .run_concurrent(async |accessor| {
                        let delete = async |key: &str, version: RoleVersion| {
                            <HasSelf<WasmState> as roles::HostWithStore<WasmState>>::delete(
                                accessor,
                                key.into(),
                                "reviewer".into(),
                                version.into(),
                            )
                            .await
                        };
                        let error = delete("stale", (u128::from(version) + 1).into())
                            .await
                            .unwrap_err();
                        assert_matches!(error.kind, roles::RolesErrorKind::PreconditionFailed);

                        delete("delete", version).await.unwrap();
                        delete("delete", version).await.unwrap();
                        let error = delete("again", version).await.unwrap_err();
                        assert_matches!(error.kind, roles::RolesErrorKind::PreconditionFailed);
                        let stored = <HasSelf<WasmState> as roles::HostWithStore<WasmState>>::get(
                            accessor,
                            "reviewer".into(),
                        )
                        .await
                        .unwrap();
                        assert!(stored.is_none());
                    })
                    .await
                    .unwrap();
            });
    }

    #[test]
    fn read_only_access_rejects_writes() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let roles = Arc::new(fleet_store::Store::memory().unwrap());
                roles.put_role("seed", &role(), None).await.unwrap();
                let mut state = WasmState::new(WasmEnvironment::default(), None);
                state.set_roles(Some(
                    WasmRoles::new(move |_| roles.clone())
                        .read_only()
                        .for_agent(1.into()),
                ));
                let mut config = Config::new();
                config.wasm_component_model_async(true);
                let mut store = Store::new(&Engine::new(&config).unwrap(), state);
                store
                    .run_concurrent(async |accessor| {
                        let stored = <HasSelf<WasmState> as roles::HostWithStore<WasmState>>::get(
                            accessor,
                            "reviewer".into(),
                        )
                        .await
                        .unwrap()
                        .unwrap();
                        let error = <HasSelf<WasmState> as roles::HostWithStore<WasmState>>::put(
                            accessor,
                            "write".into(),
                            stored.role,
                            Some(stored.version),
                        )
                        .await
                        .unwrap_err();
                        assert_eq!(error.message, "role writes are not allowed");
                        let error =
                            <HasSelf<WasmState> as roles::HostWithStore<WasmState>>::delete(
                                accessor,
                                "delete".into(),
                                "reviewer".into(),
                                stored.version,
                            )
                            .await
                            .unwrap_err();
                        assert_eq!(error.message, "role writes are not allowed");
                    })
                    .await
                    .unwrap();
            });
    }

    #[test]
    fn duplicate_tool_aliases_are_invalid() {
        let mut role = roles::Role::try_from(role()).unwrap();
        role.tools.push(role.tools[0].clone());

        let error = Role::try_from(role).unwrap_err();

        assert_matches!(error.kind, roles::RolesErrorKind::InvalidRole);
        assert_eq!(error.message, "duplicate tool alias shell");
    }

    #[test]
    fn roles_with_toolkits_cannot_be_passed_to_plugins() {
        let mut with_toolkit = role();
        with_toolkit.toolkits.insert(
            "linear".into(),
            Configured {
                name: "mcp:linear".into(),
                config: JsonObject::new(),
            },
        );
        let mut with_parameter = role();
        with_parameter
            .parameters
            .get_mut(&"effort".into())
            .unwrap()
            .target = RoleParameterTarget::Toolkit("linear".into(), vec!["team".into()]);

        for role in [with_toolkit, with_parameter] {
            let error = roles::Role::try_from(role).unwrap_err();

            assert_matches!(error.kind, roles::RolesErrorKind::InvalidRole);
            assert_eq!(
                error.message,
                "role reviewer has toolkits, which cannot be passed to WebAssembly plugins",
            );
        }
    }
}
