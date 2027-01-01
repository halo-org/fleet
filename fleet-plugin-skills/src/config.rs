use crate::{
    Recovery, Skills, ToolContext, ToolsError,
    bindings::{
        exports::fleet::providers::setup::{
            self, ProcessAccess, RegistryAccess, RequiredAccess, RoleAccess, SkillAccess,
        },
        fleet::providers::configuration,
    },
};
use serde::Deserialize;
use serde_json::{Value, json};

const DIRECTORY: &str = ".agents/skills";

/// The provider or tool config.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    skills: Option<Vec<String>>,
    directory: Option<String>,
}

impl Config {
    pub fn load(context: &ToolContext) -> Result<Self, ToolsError> {
        Self::parse(&configuration::get(), &context.tool.config)
    }

    fn parse(provider: &str, tool: &str) -> Result<Self, ToolsError> {
        let provider: Self = serde_json::from_str(provider).map_err(error)?;
        let tool: Self = serde_json::from_str(tool).map_err(error)?;
        let config = Self {
            skills: tool.skills.or(provider.skills),
            directory: tool.directory.or(provider.directory),
        };
        if config.directory.as_deref() == Some("") {
            return Err(error("directory must not be empty"));
        }
        Ok(config)
    }

    /// Returns whether the tool may use the skill.
    pub fn allows(&self, name: &str) -> bool {
        self.skills.as_ref().is_none_or(|patterns| {
            patterns.iter().any(|pattern| {
                pattern
                    .strip_suffix('*')
                    .map_or_else(|| pattern == name, |prefix| name.starts_with(prefix))
            })
        })
    }

    /// Returns the workspace directory a skill is copied into.
    pub fn directory(&self, name: &str) -> String {
        crate::join(self.directory.as_deref().unwrap_or(DIRECTORY), name)
    }
}

impl setup::Guest for Skills {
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
            "skills": {
                "type": ["array", "null"],
                "title": "Skills",
                "description": "Skill names the tools may use. A trailing * matches a prefix. Tool config overrides this list, and no list allows every skill.",
                "items": { "type": "string" },
            },
            "directory": {
                "type": ["string", "null"],
                "title": "Directory",
                "description": "The workspace directory copy_skill copies each skill into, in a directory named after the skill. Defaults to .agents/skills. Tool config overrides it.",
            },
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
        skills: SkillAccess::Write,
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
        message: format!("invalid config: {error}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_skills_override_provider_skills() {
        let config = Config::parse(r#"{ "skills": ["pdf", "team-*"] }"#, "{}").unwrap();

        assert!(config.allows("pdf"));
        assert!(config.allows("team-review"));
        assert!(!config.allows("pdf-forms"));
        assert!(!config.allows("team"));

        let config =
            Config::parse(r#"{ "skills": ["pdf"] }"#, r#"{ "skills": ["team-*"] }"#).unwrap();

        assert!(config.allows("team-review"));
        assert!(!config.allows("pdf"));
        assert!(Config::parse("{}", "{}").unwrap().allows("pdf"));
        assert!(
            !Config::parse("{}", r#"{ "skills": [] }"#)
                .unwrap()
                .allows("pdf")
        );
    }

    #[test]
    fn skills_are_copied_into_the_directory() {
        let config = |provider, tool| Config::parse(provider, tool).unwrap().directory("pdf");

        assert_eq!(config("{}", "{}"), ".agents/skills/pdf");
        assert_eq!(config(r#"{ "directory": "skills/" }"#, "{}"), "skills/pdf");
        assert_eq!(
            config(r#"{ "directory": "skills" }"#, r#"{ "directory": "/opt" }"#),
            "/opt/pdf"
        );
        let error = Config::parse(r#"{ "directory": "" }"#, "{}").unwrap_err();
        assert_eq!(error.message, "invalid config: directory must not be empty");
    }

    #[test]
    fn schema_describes_the_provider_config() {
        let schema = schema();

        assert_eq!(schema["type"], "object");
        assert_eq!(
            schema["properties"]["skills"]["type"],
            json!(["array", "null"])
        );
        assert_eq!(schema["properties"].as_object().unwrap().len(), 2);
    }

    #[test]
    fn requirements_name_skills_blobs_and_workspaces() {
        let access = requirements(r#"{ "skills": ["pdf"] }"#).unwrap();
        assert_eq!(access.skills, SkillAccess::Write);
        assert!(access.blobs && access.workspaces);
        assert!(!access.agents && access.http.is_empty());

        let error = requirements(r#"{ "skill": [] }"#).unwrap_err();
        assert!(
            error.starts_with("invalid config: unknown field `skill`"),
            "{error}"
        );
    }
}
