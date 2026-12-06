//! WebAssembly tools for loading, copying, writing and deleting skills.

mod bindings;
mod config;
mod load;
mod write;

pub(crate) use self::{
    bindings::{
        exports::fleet::providers::tools::{
            Guest, MaxAge, Recovery, ToolEvent, ToolList, Toolkit, ToolsError, ToolsErrorKind,
        },
        fleet::providers::{
            blobs::{self, BlobsError, BlobsErrorKind},
            skills::{self, SkillPrecondition, SkillVersion, SkillsError, SkillsErrorKind},
            types::{
                self, AgentId, BlobId, ContentBlock, Tool, ToolContext, ToolOutput,
                WorkspacesError, WorkspacesErrorKind,
            },
            workspace_access::{self, WorkspaceBinding},
        },
    },
    config::Config,
};
use serde::Serialize;
use serde_json::{Value, json};
use wit_bindgen::StreamReader;

/// The file every skill has.
const SKILL_FILE: &str = "SKILL.md";
/// The largest file a skill can have, in bytes.
const FILE_LIMIT: u64 = 10 * 1024 * 1024;

struct Skills;

enum Error {
    Input(String),
    Tools(ToolsError),
}

impl Guest for Skills {
    #[expect(clippy::unused_async_trait_impl, reason = "matches the WIT export")]
    async fn list_tools() -> Result<ToolList, ToolsError> {
        let tools = crate::load::metadata()
            .into_iter()
            .chain(crate::write::metadata())
            .collect::<Vec<_>>();
        Ok(ToolList {
            toolkits: vec![toolkit("default", &tools)],
            tools,
            max_age: MaxAge::UntilReplaced,
        })
    }

    #[expect(clippy::unused_async_trait_impl, reason = "matches the WIT export")]
    async fn execute(
        context: ToolContext,
        is_retry: bool,
        _resume: Option<String>,
        input: String,
    ) -> StreamReader<Result<ToolEvent, ToolsError>> {
        output_stream(async move {
            let config = Config::load(&context)?;
            let result = match context.tool.name.as_str() {
                "skill" => crate::load::skill(&context, &config, &input).await,
                "list_skills" => crate::load::list(&config, &input).await,
                "copy_skill" => crate::load::copy(&config, &input).await,
                "save_skill" => crate::write::save(&context, &config, is_retry, &input).await,
                "write_skill_file" => crate::write::write(&context, &config, &input).await,
                "edit_skill_file" => crate::write::edit(&context, &config, is_retry, &input).await,
                "delete_skill_file" => crate::write::delete_file(&context, &config, &input).await,
                "delete_skill" => crate::write::delete(&context, &config, &input).await,
                _ => return Ok(error_output("The tool is not available.")),
            };
            match result {
                Ok(output) => Ok(output),
                Err(Error::Input(message)) => Ok(error_output(message)),
                Err(Error::Tools(error)) => Err(error),
            }
        })
    }

    #[expect(clippy::unused_async_trait_impl, reason = "matches the WIT export")]
    async fn interrupted_output(
        context: ToolContext,
        _resume: Option<String>,
        _input: String,
    ) -> Result<ToolOutput, ToolsError> {
        Ok(error_output(match context.tool.name.as_str() {
            "copy_skill" => {
                "The tool call was interrupted. Some files may already have been copied."
            }
            "save_skill" | "write_skill_file" | "edit_skill_file" | "delete_skill_file"
            | "delete_skill" => {
                "The tool call was interrupted. The skill may already have been changed."
            }
            _ => "The tool call was interrupted.",
        }))
    }
}

/// Streams the output of an execution that does not detach.
fn output_stream(
    output: impl Future<Output = Result<ToolOutput, ToolsError>> + 'static,
) -> StreamReader<Result<ToolEvent, ToolsError>> {
    let (mut writer, reader) = bindings::wit_stream::new();
    drop(wit_bindgen::spawn_local(async move {
        drop(writer.write_one(output.await.map(ToolEvent::Output)).await);
    }));
    reader
}

/// Returns a skill the tool may use.
///
/// A missing skill and one the tool may not use return the same error.
async fn available(config: &Config, name: &str) -> Result<skills::Skill, Error> {
    if !config.allows(name) {
        return Err(unavailable(name));
    }
    skills::get(name.to_owned())
        .await
        .map_err(|error| service_error("failed to read skill", &error))?
        .ok_or_else(|| unavailable(name))
}

fn unavailable(name: &str) -> Error {
    Error::Input(format!("Skill {name} is not available."))
}

/// Opens the agent's workspace.
async fn workspace() -> Result<WorkspaceBinding, Error> {
    workspace_access::open()
        .await
        .map_err(|error| match error.kind {
            WorkspacesErrorKind::NotFound | WorkspacesErrorKind::InvalidConfiguration => {
                Error::Input(format!(
                    "No workspace is available for this agent, so skills cannot be copied to or \
                     saved from it.\n\nDetails: {}",
                    error.message
                ))
            }
            _ => Error::Tools(ToolsError {
                kind: ToolsErrorKind::Other,
                recovery: Recovery::Unknown,
                message: format!("failed to open workspace: {}", error.message),
            }),
        })
}

/// Joins a workspace directory and a relative path.
fn join(directory: &str, path: &str) -> String {
    if directory.is_empty() || directory.ends_with('/') {
        format!("{directory}{path}")
    } else {
        format!("{directory}/{path}")
    }
}

fn version(version: SkillVersion) -> u128 {
    (u128::from(version.high) << 64) | u128::from(version.low)
}

fn parse_version(version: &str) -> Result<SkillVersion, Error> {
    let version = version
        .parse::<u128>()
        .map_err(|_| Error::Input("The version must come from list_skills.".into()))?;
    Ok(SkillVersion {
        high: u64::try_from(version >> 64).expect("high bits fit in u64"),
        low: u64::try_from(version & u128::from(u64::MAX)).expect("low bits fit in u64"),
    })
}

impl From<serde_json::Error> for Error {
    fn from(error: serde_json::Error) -> Self {
        Self::Input(error.to_string())
    }
}

impl From<WorkspacesError> for Error {
    fn from(error: WorkspacesError) -> Self {
        match error.kind {
            WorkspacesErrorKind::UnsafeToRetry => Self::Tools(ToolsError {
                kind: ToolsErrorKind::UnsafeToRetry,
                recovery: Recovery::Unknown,
                message: error.message,
            }),
            _ => Self::Input(error.message),
        }
    }
}

impl From<BlobsError> for Error {
    fn from(error: BlobsError) -> Self {
        match error.kind {
            BlobsErrorKind::TooLarge => Self::Input("The image is too large to read.".into()),
            BlobsErrorKind::InvalidData => Self::Input("The image is invalid.".into()),
            _ => Self::Tools(ToolsError {
                kind: ToolsErrorKind::Other,
                recovery: Recovery::Unknown,
                message: format!("failed to store image: {}", error.message),
            }),
        }
    }
}

fn service_error(context: &str, error: &SkillsError) -> Error {
    Error::Tools(ToolsError {
        kind: ToolsErrorKind::Other,
        recovery: Recovery::Unknown,
        message: format!("{context}: {}", error.message),
    })
}

fn json_output(value: &impl Serialize) -> ToolOutput {
    success_output(serde_json::to_string_pretty(value).expect("outputs can be serialized"))
}

fn success_output(text: impl Into<String>) -> ToolOutput {
    ToolOutput {
        content: vec![ContentBlock::Text(text.into())],
        structured_content: None,
        is_error: false,
    }
}

fn error_output(text: impl Into<String>) -> ToolOutput {
    ToolOutput {
        is_error: true,
        ..success_output(text)
    }
}

fn metadata(name: &str, title: &str, description: &str, schema: &Value) -> Tool {
    Tool {
        name: name.into(),
        description: Some(description.into()),
        is_async: false,
        input_schema: schema.to_string(),
        output_schema: None,
        extensions: json!({
            "fleet.title": title,
        })
        .to_string(),
    }
}

/// Returns a toolkit of tools, each aliased by its own name.
fn toolkit<'a>(name: &str, tools: impl IntoIterator<Item = &'a Tool>) -> Toolkit {
    Toolkit {
        name: name.into(),
        tools: tools
            .into_iter()
            .map(|tool| (tool.name.clone(), tool.name.clone()))
            .collect(),
    }
}

#[cfg(target_arch = "wasm32")]
bindings::export!(Skills with_types_in bindings);
