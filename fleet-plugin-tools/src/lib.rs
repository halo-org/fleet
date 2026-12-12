//! Basic WebAssembly tools backed by workspace providers.

mod bash;
mod bindings;
mod config;
mod files;

pub(crate) use self::{
    bindings::{
        exports::fleet::providers::tools::{
            Guest, MaxAge, Recovery, ToolDetach, ToolEvent, ToolList, Toolkit, ToolsError,
            ToolsErrorKind,
        },
        fleet::providers::{
            blobs::{self, BlobsError, BlobsErrorKind},
            types::{
                self, AgentId, BlobId, ContentBlock, Tool, ToolContext, ToolOutput,
                WorkspacesError, WorkspacesErrorKind,
            },
            workspace_access::{self, WorkspaceBinding},
        },
    },
    config::Config,
};
use core::iter;
use wit_bindgen::StreamReader;

struct Tools;

#[derive(Debug)]
enum Error {
    Input(String),
    Workspace(WorkspacesError),
    Blobs(BlobsError),
    Tools(ToolsError),
    Interrupted,
}

impl Guest for Tools {
    #[expect(clippy::unused_async_trait_impl, reason = "matches the WIT export")]
    async fn list_tools() -> Result<ToolList, ToolsError> {
        let tools = iter::once(bash::metadata())
            .chain(files::metadata())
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
        resume: Option<String>,
        input: String,
    ) -> StreamReader<Result<ToolEvent, ToolsError>> {
        let (mut writer, reader) = bindings::wit_stream::new();
        drop(wit_bindgen::spawn_local(async move {
            let output = execute(&context, is_retry, resume, &input, &mut writer).await;
            drop(writer.write_one(output.map(ToolEvent::Output)).await);
        }));
        reader
    }

    #[expect(clippy::unused_async_trait_impl, reason = "matches the WIT export")]
    async fn interrupted_output(
        _context: ToolContext,
        resume: Option<String>,
        _input: String,
    ) -> Result<ToolOutput, ToolsError> {
        let mut message =
            String::from("The tool call was interrupted. Its effects may have already occurred.");
        if let Some(path) = resume {
            message.push_str("\nOutput: ");
            message.push_str(&path);
        }
        Ok(error_output(message))
    }
}

type Events = wit_bindgen::StreamWriter<Result<ToolEvent, ToolsError>>;

async fn execute(
    context: &ToolContext,
    is_retry: bool,
    resume: Option<String>,
    input: &str,
    writer: &mut Events,
) -> Result<ToolOutput, ToolsError> {
    if !matches!(
        context.tool.name.as_str(),
        "bash" | "read" | "write" | "edit"
    ) {
        return Ok(error_output("The tool is not available."));
    }
    let config = Config::load(context)?;
    let workspace = match workspace_access::open().await {
        Ok(workspace) => workspace,
        Err(error) => match error.kind {
            WorkspacesErrorKind::NotFound | WorkspacesErrorKind::InvalidConfiguration => {
                return Ok(error_output(format!(
                    "No workspace is available for this agent, so tools that require a workspace cannot run.\n\nDetails: {}",
                    error.message
                )));
            }
            _ => return Err(service_error(error)),
        },
    };
    let result = match context.tool.name.as_str() {
        "bash" => {
            bash::execute(
                context,
                &config,
                workspace,
                is_retry,
                resume.is_some(),
                input,
                writer,
            )
            .await
        }
        "read" => files::read(context, &config, workspace, input).await,
        "write" => files::write(workspace, is_retry, input).await,
        "edit" => files::edit(&config, workspace, is_retry, input).await,
        _ => return Ok(error_output("The tool is not available.")),
    };
    match result {
        Ok(output) => Ok(output),
        Err(Error::Input(message)) => Ok(error_output(message)),
        Err(Error::Workspace(error)) => match error.kind {
            WorkspacesErrorKind::UnsafeToRetry => Err(service_error(error)),
            _ => Ok(error_output(error.message)),
        },
        Err(Error::Blobs(error)) => Err(ToolsError {
            kind: ToolsErrorKind::Other,
            recovery: Recovery::Unknown,
            message: format!("failed to access blob: {}", error.message),
        }),
        Err(Error::Tools(error)) => Err(error),
        Err(Error::Interrupted) => Ok(error_output("The tool call was interrupted.")),
    }
}

impl From<serde_json::Error> for Error {
    fn from(error: serde_json::Error) -> Self {
        Self::Input(error.to_string())
    }
}

impl From<WorkspacesError> for Error {
    fn from(error: WorkspacesError) -> Self {
        Self::Workspace(error)
    }
}

impl From<BlobsError> for Error {
    fn from(error: BlobsError) -> Self {
        match error.kind {
            BlobsErrorKind::TooLarge => {
                Self::Input("The image is too large. Resize it with Bash before reading it.".into())
            }
            BlobsErrorKind::InvalidData => Self::Input("The image is invalid.".into()),
            _ => Self::Blobs(error),
        }
    }
}

fn service_error(error: WorkspacesError) -> ToolsError {
    ToolsError {
        kind: match error.kind {
            WorkspacesErrorKind::UnsafeToRetry => ToolsErrorKind::UnsafeToRetry,
            _ => ToolsErrorKind::Other,
        },
        recovery: Recovery::Unknown,
        message: error.message,
    }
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

fn metadata(name: &str, title: &str, description: &str, schema: &serde_json::Value) -> Tool {
    Tool {
        name: name.into(),
        description: Some(description.into()),
        is_async: false,
        input_schema: schema.to_string(),
        output_schema: None,
        extensions: serde_json::json!({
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
bindings::export!(Tools with_types_in bindings);
