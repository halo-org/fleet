//! Claude Code models in a private provider workspace.

mod bindings;
mod input;
mod request;
mod response;
#[cfg(test)]
mod tests;
#[cfg(target_arch = "wasm32")]
mod worker;

use self::bindings::exports::fleet::providers::setup::{
    self, ProcessAccess, RegistryAccess, RequiredAccess, RoleAccess, SkillAccess,
};
use self::bindings::{
    exports::fleet::providers::models::{Guest, ModelsError, ModelsErrorKind},
    fleet::providers::{
        configuration,
        types::{
            MessageOrigin, Model, ModelCompaction, ModelCompactionResponse, ModelContext,
            ModelContinuation, ModelInput, ModelOutput, ModelResponseChunk, Recovery, TurnEnd,
        },
    },
};
use serde::Deserialize;
use wit_bindgen::{StreamReader, StreamWriter};

struct ClaudeCode;

#[cfg(target_arch = "wasm32")]
bindings::export!(ClaudeCode with_types_in bindings);

type Writer = StreamWriter<Result<ModelResponseChunk, ModelsError>>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    provider_id: String,
    models: Vec<Entry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    name: String,
    context_window: u32,
    compaction_threshold: u32,
    #[serde(default)]
    extensions: serde_json::Map<String, serde_json::Value>,
}

#[expect(clippy::unused_async_trait_impl, reason = "matches the WIT exports")]
impl setup::Guest for ClaudeCode {
    async fn schema() -> String {
        serde_json::json!({
            "type": "object",
            "properties": {
                "provider_id": {"type": "string", "title": "Stable provider ID", "minLength": 1},
                "models": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "name": {"type": "string"},
                            "context_window": {"type": "integer", "minimum": 1},
                            "compaction_threshold": {"type": "integer", "minimum": 1},
                            "extensions": {"type": "object"},
                        },
                        "required": ["name", "context_window", "compaction_threshold"],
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
        Config::load(&configuration::get()).map_err(|error| error.message)?;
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
    fn load(raw: &str) -> Result<Self, ModelsError> {
        let config: Self = serde_json::from_str(raw).map_err(|e| error(e.to_string()))?;
        if config.provider_id.is_empty() {
            return Err(error("missing Claude provider ID"));
        }
        let mut names = std::collections::BTreeSet::new();
        for entry in &config.models {
            if !entry.name.starts_with("claude-")
                || !names.insert(&entry.name)
                || entry.compaction_threshold == 0
                || entry.compaction_threshold > entry.context_window
            {
                return Err(error("invalid Claude model catalog"));
            }
        }
        Ok(config)
    }
}

impl Guest for ClaudeCode {
    #[expect(clippy::unused_async_trait_impl, reason = "matches the WIT export")]
    async fn get(name: String) -> Result<Option<Model>, ModelsError> {
        Ok(Config::load(&configuration::get())?
            .models
            .into_iter()
            .find(|entry| entry.name == name)
            .map(|entry| Model {
                name,
                context_window: entry.context_window,
                compaction_threshold: Some(entry.compaction_threshold),
                extensions: serde_json::Value::Object(entry.extensions).to_string(),
            }))
    }

    #[expect(clippy::unused_async_trait_impl, reason = "matches the WIT export")]
    async fn generate(
        context: ModelContext,
        continuation: Option<ModelContinuation>,
        input: Vec<ModelInput>,
    ) -> StreamReader<Result<ModelResponseChunk, ModelsError>> {
        let (mut writer, reader) = bindings::wit_stream::new();
        drop(wit_bindgen::spawn_local(async move {
            let result =
                request::run(&context, continuation, &input, None, Some(&mut writer)).await;
            drop(
                writer
                    .write_one(result.map(ModelResponseChunk::ResponseEnd))
                    .await,
            );
        }));
        reader
    }

    async fn compact(
        mut context: ModelContext,
        continuation: Option<ModelContinuation>,
        mut input: Vec<ModelInput>,
        instructions: Option<String>,
    ) -> Result<ModelCompactionResponse, ModelsError> {
        if continuation.is_some() {
            return Err(invalid_continuation());
        }
        context.tools.clear();
        let instructions = instructions.as_deref().unwrap_or(
            "Summarize the conversation for another assistant to continue. Preserve the user's goals, constraints, decisions, progress, tool results, pending calls and next steps.",
        );
        input.retain(|item| {
            !matches!(
                item,
                ModelInput::TurnEnd(
                    TurnEnd::Completed | TurnEnd::ToolRequested | TurnEnd::Interrupted
                )
            )
        });
        let latest = if input
            .iter()
            .any(|item| matches!(item, ModelInput::Assistant(_)))
            && matches!(
                input.last(),
                Some(ModelInput::User((MessageOrigin::Client, _)))
            ) {
            input.pop()
        } else {
            None
        };
        let response = request::run(&context, None, &input, Some(instructions), None).await?;
        let summary = response
            .output
            .into_iter()
            .filter_map(|output| match output {
                ModelOutput::Text(text) => Some(text),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        if summary.trim().is_empty() {
            return Err(error("Claude returned an empty summary"));
        }
        let checkpoint = ModelCompaction {
            content: Some(summary),
            redacted_content: None,
            attestation: None,
        };
        let mut input = vec![ModelInput::Compaction((response.provenance, checkpoint))];
        input.extend(latest);
        Ok(ModelCompactionResponse {
            input,
            usage: response.usage,
        })
    }
}

fn invalid_continuation() -> ModelsError {
    ModelsError {
        kind: ModelsErrorKind::InvalidContinuation,
        ..error("Claude needs the conversation history")
    }
}

fn error(message: impl Into<String>) -> ModelsError {
    ModelsError {
        kind: ModelsErrorKind::Other,
        recovery: Recovery::Unknown,
        message: message.into(),
    }
}
