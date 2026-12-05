use crate::{
    Agents, Recovery, ToolContext, ToolsError, ToolsErrorKind,
    bindings::{
        exports::fleet::providers::setup::{
            self, ProcessAccess, RegistryAccess, RequiredAccess, RoleAccess, SkillAccess,
        },
        fleet::providers::configuration,
    },
};
use serde::Deserialize;
use serde_json::{Value, json};

/// The provider or tool config.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    roles: Option<Vec<String>>,
}

impl Config {
    pub fn load(context: &ToolContext) -> Result<Self, ToolsError> {
        Self::parse(&configuration::get(), &context.tool.config)
    }

    fn parse(provider: &str, tool: &str) -> Result<Self, ToolsError> {
        let provider: Self = serde_json::from_str(provider).map_err(error)?;
        let tool: Self = serde_json::from_str(tool).map_err(error)?;
        Ok(Self {
            roles: tool.roles.or(provider.roles),
        })
    }

    /// Returns whether agents may be created with the role.
    pub fn allows(&self, name: &str) -> bool {
        self.roles.as_ref().is_none_or(|patterns| {
            patterns.iter().any(|pattern| {
                pattern
                    .strip_suffix('*')
                    .map_or_else(|| pattern == name, |prefix| name.starts_with(prefix))
            })
        })
    }
}

impl setup::Guest for Agents {
    #[expect(clippy::unused_async_trait_impl, reason = "matches the WIT export")]
    async fn schema() -> String {
        schema().to_string()
    }

    #[expect(clippy::unused_async_trait_impl, reason = "matches the WIT export")]
    async fn requirements() -> Result<RequiredAccess, String> {
        requirements(&configuration::get())
    }
}

fn schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "roles": {
                "type": ["array", "null"],
                "title": "Roles",
                "description": "Role names agents may be created with. A trailing * matches a prefix. Tool config overrides this list, and no list allows every role.",
                "items": { "type": "string" },
            },
        },
        "additionalProperties": false,
    })
}

fn requirements(config: &str) -> Result<RequiredAccess, String> {
    Config::parse(config, "{}").map_err(|error| error.message)?;
    Ok(RequiredAccess {
        blobs: true,
        http: Vec::new(),
        filesystem: Vec::new(),
        process: ProcessAccess::None,
        workers: false,
        credentials: false,
        workspaces: false,
        roles: RoleAccess::Read,
        skills: SkillAccess::None,
        agents: true,
        tool_calls: true,
        tool_access: false,
        registry: RegistryAccess::None,
    })
}

fn error(error: impl core::fmt::Display) -> ToolsError {
    ToolsError {
        kind: ToolsErrorKind::Other,
        recovery: Recovery::Unknown,
        message: format!("invalid config: {error}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_roles_override_provider_roles() {
        let config = Config::parse(r#"{ "roles": ["reviewer"] }"#, "{}").unwrap();

        assert!(config.allows("reviewer"));
        assert!(!config.allows("assistant"));

        let config =
            Config::parse(r#"{ "roles": ["reviewer"] }"#, r#"{ "roles": ["work-*"] }"#).unwrap();

        assert!(config.allows("work-review"));
        assert!(!config.allows("reviewer"));
        assert!(Config::parse("{}", "{}").unwrap().allows("assistant"));
    }

    #[test]
    fn schema_describes_the_provider_config() {
        let schema = schema();

        assert_eq!(schema["type"], "object");
        assert_eq!(
            schema["properties"]["roles"]["type"],
            json!(["array", "null"])
        );
        assert_eq!(schema["properties"].as_object().unwrap().len(), 1);
    }

    #[test]
    fn requirements_name_agents_blobs_tool_calls_and_role_reads() {
        let access = requirements(r#"{ "roles": ["reviewer"] }"#).unwrap();
        assert!(access.agents && access.blobs && access.tool_calls);
        assert_eq!(access.roles, RoleAccess::Read);
        assert!(!access.workspaces && access.http.is_empty());

        let error = requirements(r#"{ "role": [] }"#).unwrap_err();
        assert!(
            error.starts_with("invalid config: unknown field `role`"),
            "{error}"
        );
    }
}
