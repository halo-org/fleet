//! A harness as a Fleet model, backed by a workspace-local supervisor.

mod binding;

pub use binding::Binding;
use core::fmt;
use fleet_core::{
    ContentBlock, JsonObject, MessageOrigin, Model, ModelCompactionResponse, ModelContext,
    ModelContinuation, ModelInput, ModelName, ModelOutput, ModelProvenance, ModelResponse,
    ModelResponseChunk, ModelUsage, Models, ModelsErrorKind, Recovery, ToolCall, ToolKey,
    ToolOutput,
};
use fleet_kit::{WorkspaceCommand, WorkspaceExit, WorkspaceOutput, WorkspaceWrite, Workspaces};
use fleet_models::{ToolNameRules, ToolNames};
use futures_util::Stream;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

const MODEL: &str = "fake-loop";
const LIMIT: u64 = 64 * 1024;

const RUNNER: &str = concat!(include_str!("../fake.py"), "\n", include_str!("../host.py"));
const LAUNCH: &str = r#"set -eu
umask 077
command -v sha256sum >/dev/null
if ! test -f "$1/runner.py" || ! printf '%s  %s\n' "$2" "$1/runner.py" | sha256sum --check --status; then
    cat >/dev/null
    echo install
    exit 78
fi
cd -- "$1"
exec python3 -I -S runner.py "$3"
"#;

pub struct Harness<W> {
    pub workspace: Binding<W>,
    pub mode: Mode,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Resident,
    OneShot,
}

#[derive(Debug)]
pub struct Error {
    kind: ModelsErrorKind,
    recovery: Recovery,
    message: String,
    source: Option<Box<dyn core::error::Error + Send + Sync>>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Reply {
    Call {
        id: String,
        name: String,
        arguments: JsonObject,
    },
    Final {
        text: String,
    },
    Preview {
        delta: String,
        next: String,
    },
    Expired,
    Rejected {
        reason: String,
    },
}

impl<W> Models for Harness<W>
where
    W: Workspaces + Sync,
    W::Error: Send + Sync,
{
    type Error = Error;

    async fn get(&self, name: &ModelName) -> Result<Option<Model>, Error> {
        Ok((name.as_ref() == MODEL).then(|| Model {
            name: name.clone(),
            context_window: u32::MAX,
            compaction_threshold: u32::MAX,
            extensions: JsonObject::new(),
        }))
    }

    fn generate(
        &self,
        context: &ModelContext,
        continuation: Option<&ModelContinuation>,
        input: &[ModelInput],
    ) -> impl Stream<Item = Result<ModelResponseChunk, Error>> + Send {
        async_stream::try_stream! {
            let provenance = ModelProvenance {
                provider_id: "scratch.harness.v1".into(),
                model_id: MODEL.into(),
            };
            if context.model.name.as_ref() != MODEL || !context.model.config.is_empty() {
                Err(Error::reject("unsupported harness configuration"))?;
            }
            if self.mode == Mode::OneShot && continuation.is_some() {
                Err(Error::expired())?;
            }
            let action = action(continuation, input, &provenance)?;
            let mut tools = context.tools.iter().filter(|tool| !tool.is_async);
            let names = ToolNames::new(
                ToolNameRules {
                    allowed: |c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'),
                    max_chars: 64,
                },
                tools.clone().map(|tool| &tool.key),
            )
            .map_err(|e| Error::reject(e.to_string()))?;
            let catalog: Vec<_> = tools
                .clone()
                .map(|tool| {
                    json!({
                        "key": key(&tool.key),
                        "definition": {
                            "name": names.name(&tool.key),
                            "description": tool.description,
                            "inputSchema": tool.input_schema,
                        }
                    })
                })
                .collect();
            let request = json!({
                "context": {
                    "agent": context.agent_id.to_string(),
                    "system": context.system_prompt,
                    "tools": catalog,
                },
                "action": action,
            });
            let workspace = self.workspace.open(context.agent_id).await?;
            let mut reply = workspace.exchange(self.mode, request).await?;
            let mut prefix = String::new();
            let mut previews = 0;
            while let Reply::Preview { delta, next } = reply {
                if previews == 0 {
                    yield ModelResponseChunk::TextStart(0);
                }
                previews += 1;
                if previews > 4 || prefix.len() + delta.len() > LIMIT as usize {
                    Err(Error::reject("too much preview data"))?;
                }
                prefix.push_str(&delta);
                yield ModelResponseChunk::TextDelta(0, delta);
                reply = workspace.exchange(self.mode, json!({"next": next})).await?;
            }
            let (block, continuation_token) = match reply {
                Reply::Preview { .. } => unreachable!(),
                Reply::Expired if continuation.is_some() => Err(Error::expired())?,
                Reply::Expired => Err(Error::lost("lost harness during generation"))?,
                Reply::Rejected { reason } => Err(Error::reject(reason))?,
                Reply::Final { text } => (ModelOutput::Text(text), None),
                Reply::Call {
                    id,
                    name,
                    arguments,
                } => {
                    let offered = tools
                        .find(|t| names.name(&t.key) == name)
                        .ok_or_else(|| Error::reject("tool not offered"))?;
                    let call = ToolCall {
                        id: id.clone().into(),
                        tool: offered.key.clone(),
                        is_async: false,
                        input: arguments,
                    };
                    (ModelOutput::ToolCall(call), (self.mode == Mode::Resident).then_some(id))
                }
            };
            if previews != 0 {
                if !matches!(&block, ModelOutput::Text(text) if *text == prefix) {
                    Err(Error::reject("preview and final text disagree"))?;
                }
                yield ModelResponseChunk::OutputEnd(0, block.clone());
            }
            yield ModelResponseChunk::ResponseEnd(ModelResponse {
                output: vec![block],
                continuation_token,
                provenance,
                usage: ModelUsage {
                    input: 0,
                    output: 0,
                    cache_read: 0,
                    cache_write: 0,
                    context: 0,
                },
            });
        }
    }

    async fn compact(
        &self,
        _: &ModelContext,
        _: Option<&ModelContinuation>,
        _: &[ModelInput],
        _: Option<&str>,
    ) -> Result<ModelCompactionResponse, Error> {
        Err(Error::reject("fake harness cannot compact"))
    }
}

impl<W> binding::Open<'_, W>
where
    W: Workspaces + Sync,
    W::Error: Send + Sync,
{
    async fn exchange(&self, mode: Mode, request: Value) -> Result<Reply, Error> {
        let stdin = serde_json::to_vec(&request).expect("JSON value");
        if stdin.len() as u64 > LIMIT {
            return Err(Error::reject("harness request exceeds 64 KiB"));
        }
        let digest = format!("{:x}", Sha256::digest(RUNNER));
        let directory = format!(".fleet/harness/{digest}");
        let operation = match mode {
            Mode::Resident => "relay",
            Mode::OneShot => "oneshot",
        };
        let mut command = WorkspaceCommand {
            id: command_id()?,
            program: "bash".into(),
            args: vec![
                "-c".into(),
                LAUNCH.into(),
                "bash".into(),
                directory.clone(),
                digest,
                operation.into(),
            ],
            cwd: None,
            env: Default::default(),
            stdin,
            output_limit: LIMIT,
            timeout_ms: 5_000,
        };
        let needs_install = |output: &WorkspaceOutput| {
            output.exit == WorkspaceExit::Code(78)
                && output.stdout.head == b"install\n"
                && output.stdout.omitted == 0
        };
        let mut response = self.exec(&command).await?;
        if needs_install(&response) {
            self.write(&WorkspaceWrite {
                path: format!("{directory}/runner.py"),
                content: RUNNER.as_bytes().to_vec(),
                expected: None,
                create_parents: true,
            })
            .await?;
            command.id = command_id()?;
            response = self.exec(&command).await?;
            if needs_install(&response) {
                return Err(Error::lost("runner missing or corrupt after installation"));
            }
        }
        if response.exit != WorkspaceExit::Code(0) {
            return Err(Error::lost(format!(
                "harness exchange ended: {:?}",
                response.exit
            )));
        }
        if response.stdout.omitted != 0 {
            return Err(Error::reject("truncated harness reply"));
        }
        serde_json::from_slice(&response.stdout.head)
            .map_err(|e| Error::failure("invalid harness reply", Recovery::Never, e))
    }
}

fn command_id() -> Result<String, Error> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(|e| Error::failure("command ID", Recovery::Unknown, e))?;
    Ok(format!("exchange-{:032x}", u128::from_le_bytes(bytes)))
}

fn key(tool: &ToolKey) -> Value {
    match tool {
        ToolKey::Tool(alias) => json!([alias.as_ref()]),
        ToolKey::Toolkit(kit, alias) => json!([kit.as_ref(), alias.as_ref()]),
    }
}

fn content(blocks: &[ContentBlock]) -> Result<Vec<Value>, Error> {
    blocks
        .iter()
        .map(|block| match block {
            ContentBlock::Text(text) => Ok(json!({"type": "text", "text": text})),
            ContentBlock::Attachment(_) => Err(Error::reject("text only")),
        })
        .collect()
}

fn output(output: &ToolOutput) -> Result<Value, Error> {
    let mut result = json!({"content": content(&output.content)?, "isError": output.is_error});
    if let Some(data) = &output.structured_content {
        result["structuredContent"] = data.clone();
    }
    Ok(result)
}

fn action(
    continuation: Option<&ModelContinuation>,
    input: &[ModelInput],
    provenance: &ModelProvenance,
) -> Result<Value, Error> {
    let Some(continuation) = continuation else {
        return Ok(json!({"history": history(input, provenance)?}));
    };
    let [ModelInput::ToolResult(result)] = input else {
        return Err(Error::expired());
    };
    if &continuation.provenance != provenance || continuation.token != result.call_id.as_ref() {
        return Err(Error::expired());
    }
    Ok(json!({"resume": continuation.token, "result": output(&result.output)?}))
}

fn history(input: &[ModelInput], provenance: &ModelProvenance) -> Result<Vec<Value>, Error> {
    let mut history = Vec::new();
    for item in input {
        match item {
            ModelInput::User(origin, blocks) => {
                let sender = match origin {
                    MessageOrigin::Client => None,
                    MessageOrigin::ToolCall(id) => Some(id.as_ref()),
                };
                history.push(json!({"user": content(blocks)?, "sender": sender}));
            }
            ModelInput::Assistant(provider, blocks) => {
                for block in blocks {
                    match block {
                        ModelOutput::Text(text) => history.push(json!({"assistant": text})),
                        ModelOutput::ToolCall(call) => history.push(json!({
                            "call": call.id.as_ref(), "key": key(&call.tool),
                            "arguments": call.input, "local": provider == provenance,
                        })),
                        ModelOutput::ProviderToolCall(_) | ModelOutput::Reasoning(_) => {}
                    }
                }
            }
            ModelInput::ToolResult(result) => history.push(json!({
                "reply": result.call_id.as_ref(), "result": output(&result.output)?,
            })),
            ModelInput::ToolCallDetached(_) => return Err(Error::reject("detached tool")),
            ModelInput::Compaction(..) => {
                return Err(Error {
                    kind: ModelsErrorKind::InvalidCompaction,
                    ..Error::reject("opaque compaction")
                });
            }
        }
    }
    Ok(history)
}

impl Error {
    fn lost(message: impl Into<String>) -> Self {
        Self {
            recovery: Recovery::Unknown,
            ..Self::reject(message)
        }
    }

    fn expired() -> Self {
        Self {
            kind: ModelsErrorKind::InvalidContinuation,
            ..Self::reject("cannot resume harness")
        }
    }

    fn reject(message: impl Into<String>) -> Self {
        Self {
            kind: ModelsErrorKind::Other,
            recovery: Recovery::Never,
            message: message.into(),
            source: None,
        }
    }

    fn failure(
        message: &str,
        recovery: Recovery,
        source: impl core::error::Error + Send + Sync + 'static,
    ) -> Self {
        Self {
            recovery,
            source: Some(Box::new(source)),
            ..Self::reject(message)
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl core::error::Error for Error {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        self.source.as_deref().map(|e| e as _)
    }
}

impl fleet_core::Error<ModelsErrorKind> for Error {
    fn kind(&self) -> ModelsErrorKind {
        self.kind
    }

    fn recovery(&self) -> Recovery {
        self.recovery
    }
}
