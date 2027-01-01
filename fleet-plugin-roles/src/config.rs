use crate::{
    Recovery, Roles, ToolsError,
    bindings::{
        exports::fleet::providers::setup::{
            self, ProcessAccess, RegistryAccess, RequiredAccess, RoleAccess, SkillAccess,
        },
        fleet::providers::configuration,
    },
};
use serde::Deserialize;
use serde_json::{Value, json};

/// The provider config.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    write: Option<Vec<String>>,
}

impl Config {
    pub fn load() -> Result<Self, ToolsError> {
        Self::parse(&configuration::get())
    }

    fn parse(config: &str) -> Result<Self, ToolsError> {
        serde_json::from_str(config).map_err(|error| ToolsError {
            recovery: Recovery::Unknown,
            message: format!("invalid provider config: {error}"),
        })
    }

    /// Returns whether the provider may write the role.
    pub fn writable(&self, name: &str) -> bool {
        self.write.as_ref().is_none_or(|patterns| {
            patterns.iter().any(|pattern| {
                pattern
                    .strip_suffix('*')
                    .map_or_else(|| pattern == name, |prefix| name.starts_with(prefix))
            })
        })
    }
}

impl setup::Guest for Roles {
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
            "write": {
                "type": ["array", "null"],
                "title": "Writable roles",
                "description": "Roles the provider may write and delete, by exact name or by a prefix ending in *. Without a list every role is writable, and an empty list makes the provider read-only.",
                "items": { "type": "string" },
            },
        },
        "additionalProperties": false,
    })
}

fn requirements(config: &str) -> Result<RequiredAccess, String> {
    let config = Config::parse(config).map_err(|error| error.message)?;
    Ok(RequiredAccess {
        blobs: false,
        databases: false,
        http: Vec::new(),
        websockets: Vec::new(),
        filesystem: Vec::new(),
        process: ProcessAccess::None,
        workers: false,
        credentials: false,
        workspace: false,
        workspaces: false,
        roles: if config.write.as_ref().is_some_and(Vec::is_empty) {
            RoleAccess::Read
        } else {
            RoleAccess::Write
        },
        skills: SkillAccess::None,
        agents: false,
        agent_tasks: false,
        inspection: false,
        tool_calls: false,
        tool_access: false,
        registry: RegistryAccess::None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_patterns_match_names_and_prefixes() {
        let config = Config::parse(r#"{ "write": ["assistant", "drafts-*"] }"#).unwrap();

        assert!(config.writable("assistant"));
        assert!(config.writable("drafts-review"));
        assert!(!config.writable("assistant-2"));
        assert!(!config.writable("drafts"));
    }

    #[test]
    fn write_defaults_to_every_role() {
        assert!(Config::parse("{}").unwrap().writable("assistant"));
        assert!(
            !Config::parse(r#"{ "write": [] }"#)
                .unwrap()
                .writable("assistant")
        );
    }

    #[test]
    fn schema_describes_the_provider_config() {
        let schema = schema();

        assert_eq!(schema["type"], "object");
        assert_eq!(
            schema["properties"]["write"]["type"],
            json!(["array", "null"])
        );
        assert_eq!(schema["properties"].as_object().unwrap().len(), 1);
    }

    #[test]
    fn requirements_need_writes_unless_no_role_is_writable() {
        for (config, roles) in [
            ("{}", RoleAccess::Write),
            (r#"{ "write": ["drafts-*"] }"#, RoleAccess::Write),
            (r#"{ "write": [] }"#, RoleAccess::Read),
        ] {
            let access = requirements(config).unwrap();
            assert_eq!(access.roles, roles, "{config}");
            assert!(!access.blobs && access.http.is_empty());
        }

        let error = requirements(r#"{ "writes": [] }"#).unwrap_err();
        assert!(
            error.starts_with("invalid provider config: unknown field `writes`"),
            "{error}"
        );
    }
}
