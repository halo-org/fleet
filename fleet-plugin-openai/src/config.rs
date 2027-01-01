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
use fleet_models::{OpenAiConfig, OpenAiError, OpenAiModels};
use http::Uri;
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    service: Service,
    base_url: Option<String>,
    provider_id: String,
    models: Vec<ModelConfig>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Service {
    #[serde(rename = "chatgpt")]
    ChatGpt,
    Codex,
    Api,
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

impl Config {
    pub fn load() -> Result<Self, serde_json::Error> {
        Self::parse(&configuration::get())
    }

    fn parse(config: &str) -> Result<Self, serde_json::Error> {
        let config: Self = serde_json::from_str(config)?;
        if config.base_url.is_some() {
            match config.service {
                Service::ChatGpt => {
                    return Err(serde::de::Error::custom(
                        "ChatGPT uses a fixed endpoint. Omit base_url",
                    ));
                }
                Service::Codex => {
                    return Err(serde::de::Error::custom(
                        "Codex uses a fixed endpoint. Omit base_url",
                    ));
                }
                Service::Api => {}
            }
        }
        Ok(config)
    }

    pub const fn service(&self) -> Service {
        self.service
    }

    pub fn provider(self) -> Result<OpenAiModels<WasiHttp, HostCredentials>, OpenAiError> {
        let credentials = HostCredentials(self.service);
        let models = self.models.into_iter().map(Into::into).collect();
        match self.service {
            Service::ChatGpt => {
                OpenAiModels::chatgpt(WasiHttp, credentials, &self.provider_id, models)
            }
            Service::Codex => OpenAiModels::codex(WasiHttp, credentials, &self.provider_id, models),
            Service::Api => OpenAiModels::new(
                WasiHttp,
                credentials,
                OpenAiConfig {
                    base_url: self
                        .base_url
                        .unwrap_or_else(|| OpenAiConfig::default().base_url),
                    provider_id: format!("api:{}", self.provider_id),
                    models,
                    store: false,
                },
            ),
        }
    }
}

impl From<ModelConfig> for Model {
    fn from(config: ModelConfig) -> Self {
        Self {
            name: config.name.into(),
            context_window: config.context_window,
            compaction_threshold: Some(config.compaction_threshold),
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
            "service": {
                "type": "string",
                "title": "Service",
                "enum": ["codex", "api", "chatgpt"],
                "description": "Use your ChatGPT plan, Codex allowance or an OpenAI API key.",
            },
            "base_url": {
                "type": "string",
                "title": "Base URL",
                "description": "API only. Defaults to https://api.openai.com/v1. This endpoint receives the API key.",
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
        "required": ["service", "provider_id", "models"],
        "if": { "properties": { "service": { "enum": ["codex", "chatgpt"] } } },
        "then": { "not": { "required": ["base_url"] } },
        "additionalProperties": false,
    })
}

fn requirements(config: &str) -> Result<RequiredAccess, String> {
    let provider = Config::parse(config)
        .map_err(|error| crate::error_chain(&error))?
        .provider()
        .map_err(|error| crate::error_chain(&error))?;
    let base = provider
        .base_url()
        .parse::<Uri>()
        .map_err(|error| crate::error_chain(&error))?;
    if base.host().is_some_and(|host| host.contains('*')) {
        return Err("OpenAI base URL must not use a wildcard host".into());
    }
    Ok(RequiredAccess {
        blobs: true,
        databases: false,
        http: base
            .scheme_str()
            .zip(base.authority())
            .map(|(scheme, authority)| format!("{scheme}://{authority}"))
            .into_iter()
            .collect(),
        websockets: Vec::new(),
        filesystem: Vec::new(),
        process: ProcessAccess::None,
        workers: false,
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

    fn config(base_url: &str) -> String {
        json!({
            "service": "api",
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
            json!(["service", "provider_id", "models"])
        );
        assert_eq!(
            schema["properties"]["service"]["enum"],
            json!(["codex", "api", "chatgpt"])
        );
        let model = &schema["properties"]["models"]["items"];
        assert_eq!(model["properties"].as_object().unwrap().len(), 4);
    }

    #[test]
    fn services_choose_their_own_origins() {
        let mut config = json!({
            "service": "codex",
            "provider_id": "work",
            "models": [],
        });
        let access = requirements(&config.to_string()).unwrap();
        assert_eq!(access.http, ["https://chatgpt.com"]);
        assert!(access.credentials && access.blobs);

        config["service"] = json!("api");
        let access = requirements(&config.to_string()).unwrap();
        assert_eq!(access.http, ["https://api.openai.com"]);

        config["service"] = json!("chatgpt");
        let access = requirements(&config.to_string()).unwrap();
        assert_eq!(access.http, ["https://api.openai.com"]);
        assert!(access.credentials && access.blobs && access.websockets.is_empty());
        let provider = Config::parse(&config.to_string())
            .unwrap()
            .provider()
            .unwrap();
        assert_eq!(provider.base_url(), "https://api.openai.com/v1");

        config["base_url"] = json!("https://example.com");
        let error = requirements(&config.to_string()).unwrap_err();
        assert_eq!(error, "ChatGPT uses a fixed endpoint. Omit base_url");
        config["service"] = json!("codex");
        let error = requirements(&config.to_string()).unwrap_err();
        assert_eq!(error, "Codex uses a fixed endpoint. Omit base_url");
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
        let legacy = json!({
            "base_url": "https://api.openai.com/v1",
            "provider_id": "openai",
            "models": [],
        });
        let error = requirements(&legacy.to_string()).unwrap_err();
        assert!(error.starts_with("missing field `service`"), "{error}");
    }
}
