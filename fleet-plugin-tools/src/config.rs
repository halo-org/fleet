use crate::{
    Recovery, ToolContext, Tools, ToolsError,
    bindings::{
        exports::fleet::providers::setup::{
            self, ProcessAccess, RegistryAccess, RequiredAccess, RoleAccess, SkillAccess,
        },
        fleet::providers::configuration,
    },
};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub shell: Option<String>,
    pub timeout_ms: Option<u64>,
    pub output_limit: Option<u64>,
    pub read_limit: Option<u64>,
}

impl Config {
    pub fn load(context: &ToolContext) -> Result<Self, ToolsError> {
        Self::parse(&configuration::get(), &context.tool.config)
    }

    fn parse(provider: &str, tool: &str) -> Result<Self, ToolsError> {
        let provider: Self = serde_json::from_str(provider).map_err(error)?;
        let tool: Self = serde_json::from_str(tool).map_err(error)?;
        Ok(Self {
            shell: tool.shell.or(provider.shell),
            timeout_ms: tool.timeout_ms.or(provider.timeout_ms),
            output_limit: tool.output_limit.or(provider.output_limit),
            read_limit: tool.read_limit.or(provider.read_limit),
        })
    }
}

impl setup::Guest for Tools {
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
    let limit = |title: &str, description: &str| {
        json!({
            "type": ["integer", "null"],
            "minimum": 0,
            "title": title,
            "description": description,
            "default": 65536,
        })
    };
    json!({
        "type": "object",
        "properties": {
            "shell": {
                "type": ["string", "null"],
                "title": "Shell",
                "description": "The shell that runs bash commands.",
                "default": "bash",
            },
            "timeout_ms": {
                "type": ["integer", "null"],
                "minimum": 0,
                "title": "Timeout",
                "description": "How long a bash command may run, in milliseconds. Bash input may select a shorter timeout.",
                "default": 3_600_000,
            },
            "output_limit": limit("Output limit", "The bytes of bash output kept, around a note of the omitted bytes."),
            "read_limit": limit("Read limit", "The largest UTF-8 file read or edited, in bytes. It does not apply to media."),
        },
        "additionalProperties": false,
    })
}

fn requirements(config: &str) -> Result<RequiredAccess, String> {
    Config::parse(config, "{}").map_err(|error| error.message)?;
    Ok(RequiredAccess {
        blobs: true,
        databases: false,
        http: Vec::new(),
        websockets: Vec::new(),
        filesystem: Vec::new(),
        process: ProcessAccess::None,
        workers: false,
        credentials: false,
        workspace: false,
        workspaces: true,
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

fn error(error: impl core::fmt::Display) -> ToolsError {
    ToolsError {
        recovery: Recovery::Unknown,
        message: error.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_preserves_settings_without_overrides() {
        let provider = json!({
            "shell": "/bin/bash",
            "timeout_ms": 1000,
            "output_limit": 512,
        })
        .to_string();
        let tool = json!({
            "timeout_ms": 2000,
        })
        .to_string();

        let config = Config::parse(&provider, &tool).unwrap();

        assert_eq!(config.shell.as_deref(), Some("/bin/bash"));
        assert_eq!(config.timeout_ms, Some(2000));
        assert_eq!(config.output_limit, Some(512));
    }

    #[test]
    fn schema_describes_the_provider_config() {
        let schema = schema();

        assert_eq!(schema["type"], "object");
        let properties: Vec<_> = schema["properties"].as_object().unwrap().keys().collect();
        assert_eq!(
            properties,
            ["output_limit", "read_limit", "shell", "timeout_ms"]
        );
    }

    #[test]
    fn requirements_name_blobs_and_workspaces() {
        let access = requirements(r#"{ "shell": "/bin/bash" }"#).unwrap();
        assert!(access.blobs && access.workspaces);
        assert!(!access.credentials && matches!(access.process, ProcessAccess::None));

        let error = requirements(r#"{ "timeout_ms": "long" }"#).unwrap_err();
        assert!(
            error.starts_with("invalid type: string \"long\""),
            "{error}"
        );
    }
}
