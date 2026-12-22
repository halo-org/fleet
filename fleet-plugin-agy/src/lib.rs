//! Native agy tasks in a private provider workspace.

mod bindings;
mod child;
mod request;
mod response;
#[cfg(test)]
mod tests;
mod worker;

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
    allow_native_titles: bool,
    models: Vec<Entry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    name: String,
    context_window: u32,
    compaction_threshold: u32,
}

impl Config {
    fn load() -> Result<Self, ModelsError> {
        let config: Self =
            serde_json::from_str(&configuration::get()).map_err(|e| error(e.to_string()))?;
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
                || entry.compaction_threshold == 0
                || entry.compaction_threshold > entry.context_window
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
        if !self.allow_native_titles {
            return Err(stall(
                "agy ACP sends the first prompt and images to a separate title model; requires allow_native_titles",
            ));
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
                compaction_threshold: entry.compaction_threshold,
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
        mut input: Vec<ModelInput>,
        instructions: Option<String>,
    ) -> Result<ModelCompactionResponse, ModelsError> {
        let config = Config::load()?;
        let Some(previous) = continuation else {
            return Err(stall("agy cannot compact imported history"));
        };
        if previous.provenance.provider_id != format!("agy:{}", config.provider_id)
            || previous.provenance.model_id != context.model.name
        {
            return Err(invalid_continuation());
        }
        if instructions.is_some() {
            return Err(stall(
                "agy owns native compaction and cannot apply custom instructions",
            ));
        }
        let checkpoint = ModelCompaction {
            content: None,
            redacted_content: Some(previous.token),
            attestation: None,
        };
        input.insert(0, ModelInput::Compaction((previous.provenance, checkpoint)));
        Ok(ModelCompactionResponse {
            input,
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
