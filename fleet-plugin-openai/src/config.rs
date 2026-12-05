use crate::{
    HostCredentials, OpenAi, WasiHttp,
    bindings::{
        exports::fleet::providers::setup::{
            self, ProcessAccess, RegistryAccess, RequiredAccess, RoleAccess, SkillAccess,
        },
        fleet::providers::configuration,
    },
};
use fleet_core::{JsonObject, Model};
use fleet_models::{OpenAiConfig, OpenAiModels};
use http::Uri;
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    base_url: String,
    provider_id: String,
    models: Vec<ModelConfig>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelConfig {
    name: String,
    context_window: u32,
    compaction_threshold: u32,
    #[serde(default)]
    extensions: JsonObject,
}

impl From<Config> for OpenAiConfig {
    fn from(config: Config) -> Self {
        Self {
            base_url: config.base_url,
            provider_id: config.provider_id,
            models: config.models.into_iter().map(Into::into).collect(),
            store: false,
        }
    }
}

impl From<ModelConfig> for Model {
    fn from(config: ModelConfig) -> Self {
        Self {
            name: config.name.into(),
            context_window: config.context_window,
            compaction_threshold: config.compaction_threshold,
            extensions: config.extensions,
        }
    }
}

impl setup::Guest for OpenAi {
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
    let tokens = |title: &str| json!({ "type": "integer", "minimum": 0, "maximum": u32::MAX, "title": title });
    json!({
        "type": "object",
        "properties": {
            "base_url": {
                "type": "string",
                "title": "Base URL",
                "description": "The Responses API base URL, such as https://api.openai.com/v1. It must match an approved HTTP origin and receives the connection's bearer credentials.",
            },
            "provider_id": {
                "type": "string",
                "title": "Provider ID",
                "description": "Keep it stable for compatible saved state, and use a distinct value for endpoints or accounts whose state cannot be shared.",
            },
            "models": {
                "type": "array",
                "title": "Models",
                "items": {
                    "type": "object",
                    "properties": {
                        "name": { "type": "string", "title": "Name" },
                        "context_window": tokens("Context window"),
                        "compaction_threshold": tokens("Compaction threshold"),
                        "extensions": { "type": "object", "title": "Extensions" },
                    },
                    "required": ["name", "context_window", "compaction_threshold"],
                    "additionalProperties": false,
                },
            },
        },
        "required": ["base_url", "provider_id", "models"],
        "additionalProperties": false,
    })
}

fn requirements(config: &str) -> Result<RequiredAccess, String> {
    let config: Config =
        serde_json::from_str(config).map_err(|error| crate::error_chain(&error))?;
    let base_url = config.base_url.clone();
    OpenAiModels::new(WasiHttp, HostCredentials, config.into())
        .map_err(|error| crate::error_chain(&error))?;
    let base = base_url
        .parse::<Uri>()
        .map_err(|error| crate::error_chain(&error))?;
    if base.host().is_some_and(|host| host.contains('*')) {
        return Err("OpenAI base URL must not use a wildcard host".into());
    }
    Ok(RequiredAccess {
        blobs: true,
        http: base
            .scheme_str()
            .zip(base.authority())
            .map(|(scheme, authority)| format!("{scheme}://{authority}"))
            .into_iter()
            .collect(),
        filesystem: Vec::new(),
        process: ProcessAccess::None,
        workers: false,
        credentials: true,
        workspaces: false,
        roles: RoleAccess::None,
        skills: SkillAccess::None,
        agents: false,
        tool_calls: false,
        tool_access: false,
        registry: RegistryAccess::None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(base_url: &str) -> String {
        json!({
            "base_url": base_url,
            "provider_id": "openai",
            "models": [
                {
                    "name": "gpt-6.1-sol",
                    "context_window": 1_050_000,
                    "compaction_threshold": 400_000,
                },
            ],
        })
        .to_string()
    }

    #[test]
    fn schema_describes_the_provider_config() {
        let schema = schema();

        assert_eq!(schema["type"], "object");
        assert_eq!(
            schema["required"],
            json!(["base_url", "provider_id", "models"])
        );
        let model = &schema["properties"]["models"]["items"];
        assert_eq!(model["properties"].as_object().unwrap().len(), 4);
    }

    #[test]
    fn requirements_name_the_base_url_origin() {
        for (base_url, origin) in [
            ("https://api.openai.com/v1", "https://api.openai.com"),
            ("http://127.0.0.1:8080/v1/", "http://127.0.0.1:8080"),
        ] {
            let access = requirements(&config(base_url)).unwrap();
            assert_eq!(access.http, [origin]);
            assert!(access.credentials && access.blobs);
        }

        let error = requirements(&config("https://user@api.openai.com/v1")).unwrap_err();
        assert_eq!(
            error,
            "OpenAI base URL must be an HTTP URL without credentials or a query"
        );
        let error = requirements(&config("https://*.openai.com/v1")).unwrap_err();
        assert_eq!(error, "OpenAI base URL must not use a wildcard host");
        let error = requirements(r#"{ "base_url": "https://api.openai.com/v1" }"#).unwrap_err();
        assert!(error.starts_with("missing field `provider_id`"), "{error}");
    }
}
