//! Native agy tasks in a private provider workspace.

mod bindings;
mod child;
mod history;
mod request;
mod response;
#[cfg(test)]
mod tests;
mod worker;

use self::bindings::exports::fleet::providers::setup::{
    self, ProcessAccess, RegistryAccess, RequiredAccess, RoleAccess, SkillAccess,
};
use self::bindings::{
    exports::fleet::providers::models::{Guest, ModelsError, ModelsErrorKind},
    fleet::providers::{
        configuration,
        types::{
            Model, ModelCompaction, ModelCompactionResponse, ModelContext, ModelContinuation,
            ModelInput, ModelResponseChunk, ModelUsage, Recovery,
        },
    },
};
use serde::Deserialize;
use wit_bindgen::{StreamReader, StreamWriter};

struct Agy;

#[cfg(target_arch = "wasm32")]
bindings::export!(Agy with_types_in bindings);

type Writer = StreamWriter<Result<ModelResponseChunk, ModelsError>>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    provider_id: String,
    #[serde(default)]
    native_callbacks: bool,
    models: Vec<Entry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    name: String,
    context_window: u32,
    #[serde(default, deserialize_with = "deserialize_threshold")]
    compaction_threshold: Option<u32>,
}

fn deserialize_threshold<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<u32>, D::Error> {
    u32::deserialize(deserializer).map(Some)
}

#[expect(clippy::unused_async_trait_impl, reason = "matches the WIT exports")]
impl setup::Guest for Agy {
    async fn schema() -> String {
        serde_json::json!({
            "type": "object",
            "properties": {
                "provider_id": {"type": "string", "title": "Stable provider ID", "minLength": 1},
                "native_callbacks": {
                    "type": "boolean",
                    "default": false,
                    "description": "Opt into private MCP configuration and verified callback forks on pinned agy 1.6.4. See provisioning requirements.",
                },
                "models": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "name": {"type": "string"},
                            "context_window": {"type": "integer", "minimum": 1},
                            "compaction_threshold": {
                                "type": "integer",
                                "minimum": 1,
                                "deprecated": true,
                                "description": "Deprecated. Has no effect. agy manages its own context.",
                            },
                        },
                        "required": ["name", "context_window"],
                        "additionalProperties": false,
                    },
                },
            },
            "required": ["provider_id", "models"],
            "additionalProperties": false,
        })
        .to_string()
    }

    async fn requirements() -> Result<RequiredAccess, String> {
        Config::load().map_err(|error| error.message)?;
        Ok(RequiredAccess {
            blobs: true,
            databases: false,
            http: Vec::new(),
            websockets: Vec::new(),
            filesystem: Vec::new(),
            process: ProcessAccess::None,
            workers: true,
            credentials: false,
            workspace: true,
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
}

impl Config {
    fn load() -> Result<Self, ModelsError> {
        Self::parse(&configuration::get())
    }

    fn parse(raw: &str) -> Result<Self, ModelsError> {
        let config: Self = serde_json::from_str(raw).map_err(|e| error(e.to_string()))?;
        let mut names = std::collections::BTreeSet::new();
        if config.provider_id.trim().is_empty() {
            return Err(error("missing agy provider ID"));
        }
        for entry in &config.models {
            if entry.name.is_empty()
                || !entry
                    .name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
                || !names.insert(&entry.name)
                || entry.context_window == 0
                || entry
                    .compaction_threshold
                    .is_some_and(|threshold| threshold == 0 || threshold > entry.context_window)
            {
                return Err(error("invalid agy model catalog"));
            }
        }
        Ok(config)
    }

    fn generation_provider(&self, name: &str) -> Result<String, ModelsError> {
        if !self.models.iter().any(|model| model.name == name) {
            return Err(error("agy model not configured"));
        }
        Ok(format!("agy:{}", self.provider_id))
    }
}

#[expect(clippy::unused_async_trait_impl, reason = "matches the WIT exports")]
impl Guest for Agy {
    async fn get(name: String) -> Result<Option<Model>, ModelsError> {
        Ok(Config::load()?
            .models
            .into_iter()
            .find(|entry| entry.name == name)
            .map(|entry| Model {
                name,
                context_window: entry.context_window,
                compaction_threshold: None,
                extensions: "{}".into(),
            }))
    }

    async fn generate(
        context: ModelContext,
        continuation: Option<ModelContinuation>,
        input: Vec<ModelInput>,
    ) -> StreamReader<Result<ModelResponseChunk, ModelsError>> {
        let (mut writer, reader) = bindings::wit_stream::new();
        drop(wit_bindgen::spawn_local(async move {
            let result = child::run(&context, continuation, &input, &mut writer).await;
            drop(writer.write_one(result).await);
        }));
        reader
    }

    async fn compact(
        context: ModelContext,
        continuation: Option<ModelContinuation>,
        input: Vec<ModelInput>,
        instructions: Option<String>,
    ) -> Result<ModelCompactionResponse, ModelsError> {
        let provider = Config::load()?.generation_provider(&context.model.name)?;
        if instructions.is_some() {
            return Err(stall(
                "agy owns native compaction and cannot apply custom instructions",
            ));
        }
        Ok(ModelCompactionResponse {
            input: history::compact(&provider, &context.model.name, continuation, input)?,
            usage: empty_usage(),
        })
    }
}

const fn empty_usage() -> ModelUsage {
    ModelUsage {
        input: 0,
        output: 0,
        cache_read: 0,
        cache_write: 0,
        context: 0,
    }
}

fn invalid_continuation() -> ModelsError {
    ModelsError {
        kind: ModelsErrorKind::InvalidContinuation,
        ..error("incompatible agy continuation")
    }
}

fn stall(message: impl Into<String>) -> ModelsError {
    ModelsError {
        recovery: Recovery::Never,
        ..error(message)
    }
}

fn error(message: impl Into<String>) -> ModelsError {
    ModelsError {
        kind: ModelsErrorKind::Other,
        recovery: Recovery::Unknown,
        message: message.into(),
    }
}
