use crate::{
    Sandbox,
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
    /// The base URL of an OAuth provider offered for sign-in.
    pub oauth: Option<String>,
}

impl Config {
    pub fn load() -> Result<Self, String> {
        Self::parse(&configuration::get())
    }

    fn parse(config: &str) -> Result<Self, String> {
        serde_json::from_str(config).map_err(|error| format!("invalid config: {error}"))
    }
}

impl setup::Guest for Sandbox {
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
            "oauth": {
                "type": ["string", "null"],
                "title": "OAuth base URL",
                "description": "An OAuth provider offered for sign-in through its authorize and token endpoints, and a protected resource at resource below it.",
            },
        },
        "additionalProperties": false,
    })
}

fn requirements(config: &str) -> Result<RequiredAccess, String> {
    Config::parse(config)?;
    Ok(RequiredAccess {
        blobs: false,
        databases: false,
        http: Vec::new(),
        websockets: Vec::new(),
        filesystem: Vec::new(),
        process: ProcessAccess::None,
        workers: true,
        credentials: true,
        workspace: false,
        workspaces: false,
        roles: RoleAccess::None,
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
    fn parse_accepts_an_optional_oauth_provider() {
        assert_eq!(Config::parse("{}").unwrap().oauth, None);
        assert_eq!(
            Config::parse(r#"{ "oauth": "http://127.0.0.1:1337/sandbox/oauth" }"#)
                .unwrap()
                .oauth
                .as_deref(),
            Some("http://127.0.0.1:1337/sandbox/oauth")
        );
        assert!(Config::parse(r#"{ "oath": "" }"#).is_err());
    }

    #[test]
    fn schema_describes_the_provider_config() {
        let schema = schema();

        assert_eq!(schema["type"], "object");
        assert_eq!(
            schema["properties"]["oauth"]["type"],
            json!(["string", "null"])
        );
        assert_eq!(schema["properties"].as_object().unwrap().len(), 1);
    }

    #[test]
    fn requirements_name_credentials_and_workers() {
        let access = requirements(r#"{ "oauth": "http://127.0.0.1:1337/sandbox/oauth" }"#).unwrap();
        assert!(access.credentials && access.workers);
        assert!(access.http.is_empty() && !access.blobs);

        let error = requirements(r#"{ "oath": "" }"#).unwrap_err();
        assert!(
            error.starts_with("invalid config: unknown field `oath`"),
            "{error}"
        );
    }
}
