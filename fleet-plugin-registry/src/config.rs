use crate::{
    Registry,
    bindings::{
        exports::fleet::providers::setup::{
            self, ProcessAccess, RegistryAccess, RequiredAccess, RoleAccess, SkillAccess,
        },
        fleet::providers::configuration,
    },
};
use serde::Deserialize;
use serde_json::{Value, json};

/// The provider config, which has no properties.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
#[expect(
    clippy::empty_structs_with_brackets,
    reason = "the config is an empty object"
)]
struct Config {}

impl setup::Guest for Registry {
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
        "properties": {},
        "additionalProperties": false,
    })
}

fn requirements(config: &str) -> Result<RequiredAccess, String> {
    let Config {} = serde_json::from_str(config)
        .map_err(|error| format!("invalid provider config: {error}"))?;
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
        roles: RoleAccess::None,
        skills: SkillAccess::None,
        agents: false,
        agent_tasks: false,
        inspection: false,
        tool_calls: false,
        tool_access: false,
        registry: RegistryAccess::Write,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_describes_an_empty_config() {
        assert_eq!(
            schema(),
            json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false,
            })
        );
    }

    #[test]
    fn requirements_need_registry_writes() {
        let access = requirements("{}").unwrap();
        assert_eq!(access.registry, RegistryAccess::Write);
        assert_eq!(access.roles, RoleAccess::None);
        assert!(!access.blobs && !access.agents && !access.tool_calls);

        let error = requirements(r#"{ "write": [] }"#).unwrap_err();
        assert!(
            error.starts_with("invalid provider config: unknown field `write`"),
            "{error}"
        );
    }
}
