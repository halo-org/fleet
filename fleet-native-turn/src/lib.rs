//! Scratch driver for a trusted local harness. See the experiment notes before use.

mod mcp;
mod replay;

use core::{error::Error, fmt, time::Duration};
use fleet_core::{
    AgentId, Configured, Event, EventCursor, EventPayload, ModelContext, ModelName, ModelOutput,
    ModelProvenance, ModelResponse, ModelUsage, ModelsErrorKind, Recovery, ToolCall, ToolCallId,
    TurnDriver, TurnStep,
};
use fleet_kit::{WorkspaceAccess, WorkspaceBinding};
use serde_json::{Value, json};
use std::{io, path::PathBuf};

/// Operator-selected program and approved host workspace. Not a sandbox.
pub struct Native<F> {
    /// Absolute executable path.
    pub program: PathBuf,
    /// Fixed arguments, never supplied by the role or model.
    pub args: Vec<String>,
    /// Exact host directory mounted at the same path by `host:default`.
    pub cwd: PathBuf,
    /// The same per-agent workspace factory granted to the tools.
    pub workspaces: F,
}

/// A harness blocked on an MCP reply.
pub struct Session {
    process: mcp::Process,
    context: ModelContext,
    binding: WorkspaceBinding,
    before: EventCursor,
    call: ToolCall,
    request: Value,
}

/// An attempt that needs inspection before replay.
#[derive(Debug)]
pub struct Failure(Box<dyn Error + Send>);

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("native harness attempt failed")
    }
}

impl Error for Failure {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(self.0.as_ref())
    }
}

impl fleet_core::Error<ModelsErrorKind> for Failure {
    fn kind(&self) -> ModelsErrorKind {
        ModelsErrorKind::Other
    }

    fn recovery(&self) -> Recovery {
        Recovery::Never
    }
}

impl<F, W> TurnDriver for Native<F>
where
    F: Fn(AgentId) -> W + Sync,
    W: WorkspaceAccess<Error: Send> + Send + Sync,
{
    type Session = Session;
    type Error = Failure;

    fn handles(&self, model: &Configured<ModelName>) -> bool {
        model.name.as_ref() == "native:sim"
    }

    async fn step(
        &self,
        context: &ModelContext,
        history: &[Event],
        session: Option<Session>,
    ) -> Result<TurnStep<Session>, Failure> {
        let binding = (self.workspaces)(context.agent_id)
            .open()
            .await
            .map_err(|source| Failure(Box::new(source)))?;
        let workspace = &binding.context.workspace;
        if workspace.name.as_ref() != "host:default"
            || binding.context.agent_id != context.agent_id
            || binding.directory.is_some()
            || !self.cwd.is_absolute()
            || !self.program.is_absolute()
            || workspace.config.get("cwd").and_then(Value::as_str) != self.cwd.to_str()
            || self.cwd.to_str().is_none()
        {
            return Err(Failure(Box::new(io::Error::other(
                "not the approved host workspace or program",
            ))));
        }
        tokio::time::timeout(
            Duration::from_secs(30),
            self.advance(context, history, session, binding),
        )
        .await
        .map_err(|source| Failure(Box::new(source)))?
        .map_err(|source| Failure(Box::new(source)))
    }
}

impl<F: Sync> Native<F> {
    async fn advance(
        &self,
        context: &ModelContext,
        history: &[Event],
        session: Option<Session>,
        binding: WorkspaceBinding,
    ) -> io::Result<TurnStep<Session>> {
        let before = history
            .first()
            .ok_or_else(|| io::Error::other("missing turn input"))?
            .cursor;
        let mut process = if let Some(mut prior) = session
            && prior.context == *context
            && prior.binding == binding
            && let Some(result) = prior.reply(history)
        {
            prior.process.reply(&prior.request, result).await?;
            prior.process
        } else {
            mcp::Process::start(self, context, history).await?
        };

        let mut output = Vec::new();
        let step = process.next(&context.tools, &mut output).await?;
        let response = |output| ModelResponse {
            output,
            provenance: ModelProvenance {
                provider_id: "native".into(),
                model_id: "sim".into(),
            },
            usage: ModelUsage {
                input: 0,
                output: 0,
                cache_read: 0,
                cache_write: 0,
                context: 0,
            },
            continuation_token: None,
        };
        match step {
            mcp::Step::Call(request, tool, input) => {
                let call = ToolCall {
                    id: call_id(before, history),
                    tool: tool.key.clone(),
                    is_async: tool.is_async,
                    input,
                };
                output.push(ModelOutput::ToolCall(call.clone()));
                Ok(TurnStep::Yield(
                    response(output),
                    Session {
                        process,
                        context: context.clone(),
                        binding,
                        before,
                        call,
                        request,
                    },
                ))
            }
            mcp::Step::Complete => Ok(TurnStep::Complete(response(output))),
        }
    }
}

fn call_id(before: EventCursor, history: &[Event]) -> ToolCallId {
    let mut id = format!("native-{before}");
    let calls = history
        .iter()
        .filter_map(|event| match &event.payload {
            EventPayload::ModelResponse(response) => Some(&response.output),
            _ => None,
        })
        .flatten();
    while calls
        .clone()
        .any(|item| matches!(item, ModelOutput::ToolCall(call) if call.id.as_ref() == id))
    {
        id.push('-');
    }
    id.into()
}

impl Session {
    fn reply(&self, history: &[Event]) -> Option<Value> {
        let (updates, previous) = history.split_first()?;
        let (reply, previous) = match &updates.payload {
            EventPayload::ToolResult(result) if result.call_id == self.call.id => {
                (crate::replay::result(&result.output), previous)
            }
            EventPayload::ToolCallDetached(id, output) if *id == self.call.id => {
                (crate::replay::result(output), previous)
            }
            EventPayload::ModelResponse(_) if self.call.is_async => (
                json!({"content": [{"type": "text", "text": format!("Started {}", self.call.id)}]}),
                history,
            ),
            _ => return None,
        };
        let (response, older) = previous.split_first()?;
        if older.first()?.cursor == self.before
            && let EventPayload::ModelResponse(response) = &response.payload
            && matches!(response.output.last(), Some(ModelOutput::ToolCall(call)) if *call == self.call)
        {
            Some(reply)
        } else {
            None
        }
    }
}
