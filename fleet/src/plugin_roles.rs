use crate::conventions::{ConventionError, Name};
use crate::roles::RoleRequest;
use crate::{Fleet, FleetError, RoleDefinition};
use core::{error::Error, fmt};
use fleet_core::{AgentId, Role, RoleName};
use fleet_kit::{RoleStore, RoleStoreErrorKind, RoleVersion, StoredRole};

/// Roles available to a plugin provider's tool calls for an agent.
///
/// Writes must be editable through the role API and follow its rules. Idempotency keys are scoped
/// to the provider and agent.
pub struct PluginRoles {
    fleet: Fleet,
    scope: String,
}

/// An error returned by [`PluginRoles`].
#[derive(Debug)]
pub enum PluginRolesError {
    /// The role name is invalid.
    InvalidName(ConventionError),
    /// The role breaks a rule of the role API.
    Invalid(serde_json::Error),
    /// The role cannot be edited through the role API.
    Unsupported(serde_json::Error),
    /// A fleet operation failed.
    Fleet(FleetError),
}

impl PluginRoles {
    /// Creates role access for a provider's tool calls on behalf of an agent.
    pub fn new(fleet: Fleet, provider: &str, agent: AgentId) -> Self {
        Self {
            fleet,
            scope: format!("plugin:{provider}:{agent}"),
        }
    }
}

impl RoleStore for PluginRoles {
    type Error = PluginRolesError;

    async fn roles(&self) -> Result<Vec<StoredRole>, PluginRolesError> {
        self.fleet.roles().await.map_err(PluginRolesError::Fleet)
    }

    async fn role(&self, name: &RoleName) -> Result<Option<StoredRole>, PluginRolesError> {
        self.fleet.role(name).await.map_err(PluginRolesError::Fleet)
    }

    async fn put_role(
        &self,
        idempotency_key: &str,
        role: &Role,
        expected: Option<RoleVersion>,
    ) -> Result<(), PluginRolesError> {
        role.name
            .as_ref()
            .parse::<Name>()
            .map_err(PluginRolesError::InvalidName)?;
        let definition =
            RoleDefinition::try_from(role.clone()).map_err(PluginRolesError::Unsupported)?;
        serde_json::to_value(definition)
            .and_then(serde_json::from_value::<RoleRequest>)
            .map_err(PluginRolesError::Invalid)?;
        self.fleet
            .put_role(
                format!("{}:{idempotency_key}", self.scope),
                role.clone(),
                expected,
            )
            .await
            .map_err(PluginRolesError::Fleet)
    }

    async fn delete_role(
        &self,
        idempotency_key: &str,
        name: &RoleName,
        expected: RoleVersion,
    ) -> Result<(), PluginRolesError> {
        self.fleet
            .delete_role(
                format!("{}:{idempotency_key}", self.scope),
                name.clone(),
                expected,
            )
            .await
            .map_err(PluginRolesError::Fleet)
    }
}

impl fmt::Display for PluginRolesError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidName(error) => write!(f, "{error}"),
            Self::Invalid(error) => write!(f, "{error}"),
            Self::Unsupported(_) => f.write_str("role cannot be edited through the role API"),
            Self::Fleet(_) => f.write_str("role operation failed"),
        }
    }
}

impl Error for PluginRolesError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::InvalidName(_) | Self::Invalid(_) => None,
            Self::Unsupported(source) => Some(source),
            Self::Fleet(source) => Some(source),
        }
    }
}

impl fleet_core::Error<RoleStoreErrorKind> for PluginRolesError {
    fn kind(&self) -> RoleStoreErrorKind {
        match self {
            Self::InvalidName(_) | Self::Invalid(_) | Self::Unsupported(_) => {
                RoleStoreErrorKind::InvalidRole
            }
            Self::Fleet(FleetError::Store(source)) => {
                fleet_core::Error::<RoleStoreErrorKind>::kind(source)
            }
            Self::Fleet(_) => RoleStoreErrorKind::Other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::assert_matches;
    use fleet_core::{Configured, JsonObject, RoleTool, RoleToolkit};
    use fleet_store::Store;

    fn configured<N: From<&'static str>>(name: &'static str) -> Configured<N> {
        Configured {
            name: name.into(),
            config: JsonObject::new(),
        }
    }

    fn role(name: &str) -> Role {
        Role {
            name: name.into(),
            parameters: [].into(),
            model: Configured {
                name: "work:model".into(),
                config: JsonObject::new(),
            },
            tools: [].into(),
            toolkits: [].into(),
            system_prompt: "Be helpful.".into(),
            compaction: None,
            extensions: JsonObject::new(),
        }
    }

    #[test]
    fn writes_are_validated_and_scoped() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let fleet = Fleet::new(Store::memory().unwrap(), None);
        let first = PluginRoles::new(fleet.clone(), "roles", 1.into());
        let second = PluginRoles::new(fleet, "roles", 2.into());
        let mut unsupported = role("custom");
        unsupported.extensions.insert("custom".into(), true.into());
        let mut reserved_tool = role("reserved");
        reserved_tool.tools.insert(
            "linear__create".into(),
            RoleTool {
                tool: configured("work:tool"),
                is_hidden: false,
            },
        );
        let mut reserved_toolkit = role("reserved");
        reserved_toolkit.toolkits.insert(
            "mcp__linear".into(),
            RoleToolkit {
                toolkit: configured("work:linear"),
                is_hidden: false,
            },
        );
        let mut titled = role("titled");
        titled
            .extensions
            .insert(crate::roles::TITLE.into(), "Two\nlines".into());

        runtime.block_on(async {
            first
                .put_role("key", &role("assistant"), None)
                .await
                .unwrap();
            second
                .put_role("key", &role("reviewer"), None)
                .await
                .unwrap();
            let error = first
                .put_role("name", &role("bad name"), None)
                .await
                .unwrap_err();
            assert_matches!(error, PluginRolesError::InvalidName(_));
            let error = first
                .put_role("custom", &unsupported, None)
                .await
                .unwrap_err();
            assert_matches!(error, PluginRolesError::Unsupported(_));
            let tool_error = first
                .put_role("tool", &reserved_tool, None)
                .await
                .unwrap_err();
            let toolkit_error = first
                .put_role("toolkit", &reserved_toolkit, None)
                .await
                .unwrap_err();
            let title_error = first.put_role("title", &titled, None).await.unwrap_err();
            assert_eq!(
                tool_error.to_string(),
                "alias \"linear__create\" must have 1 to 64 ASCII letters, digits, - or _ and no __"
            );
            assert_eq!(
                toolkit_error.to_string(),
                "alias \"mcp__linear\" must have 1 to 64 ASCII letters, digits, - or _ and no __"
            );
            assert_matches!(title_error, PluginRolesError::Invalid(_));
            assert_eq!(
                fleet_core::Error::<RoleStoreErrorKind>::kind(&toolkit_error),
                RoleStoreErrorKind::InvalidRole
            );

            let roles = first.roles().await.unwrap();
            let names: Vec<_> = roles
                .iter()
                .map(|stored| stored.role.name.as_ref())
                .collect();
            assert_eq!(names, ["assistant", "reviewer"]);
        });
    }

    #[test]
    fn writes_store_the_role_as_given() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let roles = PluginRoles::new(
            Fleet::new(Store::memory().unwrap(), None),
            "roles",
            1.into(),
        );
        let shown = |name| {
            let mut role = role(name);
            role.extensions
                .insert(crate::roles::HIDDEN.into(), false.into());
            role
        };

        runtime.block_on(async {
            roles
                .put_role("key", &role("assistant"), None)
                .await
                .unwrap();
            let error = roles
                .put_role("key", &shown("assistant"), None)
                .await
                .unwrap_err();
            roles
                .put_role("shown", &shown("reviewer"), None)
                .await
                .unwrap();
            let stored = roles.role(&"reviewer".into()).await.unwrap().unwrap();

            assert_eq!(
                fleet_core::Error::<RoleStoreErrorKind>::kind(&error),
                RoleStoreErrorKind::IdempotencyConflict
            );
            assert_eq!(stored.role, shown("reviewer"));
        });
    }
}
