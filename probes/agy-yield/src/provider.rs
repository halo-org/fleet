//! One Models client per runtime. The host outlives both the client and its generation streams.

use crate::native::Job;
use fleet_core::{
    ContentBlock, JsonObject, MessageOrigin, Model, ModelCompactionResponse, ModelContext,
    ModelContinuation, ModelInput, ModelName, ModelOutput, ModelProvenance, ModelResponse,
    ModelResponseChunk, ModelUsage, Models, ModelsErrorKind, Recovery, ToolCallId, ToolKey,
};
use futures_util::{Stream, stream};
use std::fmt;
use tokio::sync::{mpsc, oneshot};

pub const MODEL: &str = "agy";

pub struct Agy(pub mpsc::Sender<Generation>);

pub struct Generation {
    pub request: Request,
    reply: oneshot::Sender<Result<ModelResponse, Error>>,
}

#[derive(PartialEq, Eq)]
pub struct Request {
    context: ModelContext,
    pub continuation: Option<ModelContinuation>,
    pub input: Vec<ModelInput>,
}

#[derive(Debug)]
pub enum Error {
    InvalidContinuation,
    Unsupported(&'static str),
    Native(Box<dyn std::error::Error + Send + Sync>),
}

impl Models for Agy {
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
        stream::once(async move {
            let (reply, response) = oneshot::channel();
            self.0
                .send(Generation {
                    request: Request {
                        context: context.clone(),
                        continuation: continuation.cloned(),
                        input: input.to_vec(),
                    },
                    reply,
                })
                .await
                .map_err(|_| Error::Unsupported("host offline"))?;
            let value = response
                .await
                .map_err(|_| Error::Unsupported("lost reply"))??;
            Ok(ModelResponseChunk::ResponseEnd(value))
        })
    }

    async fn compact(
        &self,
        _: &ModelContext,
        _: Option<&ModelContinuation>,
        _: &[ModelInput],
        _: Option<&str>,
    ) -> Result<ModelCompactionResponse, Error> {
        Err(Error::Unsupported("no compaction"))
    }
}

#[derive(Default)]
pub struct Host {
    approved: Option<ToolCallId>,
    held: Option<Job>,
    last_resume: Option<(Request, ModelResponse)>,
}

impl Host {
    pub fn recover(call_id: ToolCallId) -> Self {
        Self {
            approved: Some(call_id),
            ..Self::default()
        }
    }

    pub fn held_pid(&self) -> u32 {
        self.held.as_ref().unwrap().pid()
    }

    pub fn serve(&mut self, Generation { request, reply }: Generation) {
        let result = if let Some((previous, response)) = &self.last_resume
            && *previous == request
        {
            println!("Replay identical resume from host cache, no MCP write");
            Ok(response.clone())
        } else {
            self.advance(&request).inspect(|response| {
                self.last_resume = request
                    .continuation
                    .is_some()
                    .then(|| (request, response.clone()));
            })
        };
        if let Err(error) = &result {
            eprintln!("host: {error:?}");
        }
        if reply.send(result).is_err() {
            eprintln!("generation dropped");
        }
    }

    fn advance(&mut self, request: &Request) -> Result<ModelResponse, Error> {
        let context = &request.context;
        let provenance = ModelProvenance {
            provider_id: "scratch.agy-yield".into(),
            model_id: MODEL.into(),
        };
        let [tool] = &context.tools[..] else {
            return Err(Error::Unsupported("expected one tool"));
        };
        if context.model.name.as_ref() != MODEL
            || !context.model.config.is_empty()
            || tool.is_async
            || tool.key != ToolKey::Tool("stock".into())
        {
            return Err(Error::Unsupported("unexpected model or tool"));
        }
        let mut job = if let Some(cursor) = &request.continuation {
            let [ModelInput::ToolResult(result), delta @ ..] = &request.input[..] else {
                return Err(Error::InvalidContinuation);
            };
            let (conversation, call_id) = cursor
                .token
                .split_once('/')
                .ok_or(Error::InvalidContinuation)?;
            if cursor.provenance != provenance || call_id != result.call_id.as_ref() {
                return Err(Error::InvalidContinuation);
            }
            let steer = delta.iter().map(user).collect::<Result<Vec<_>, _>>()?;
            let output = &result.output;
            let [ContentBlock::Text(text)] = &output.content[..] else {
                return Err(Error::Unsupported("expected text result"));
            };
            if output.structured_content.is_some() {
                return Err(Error::Unsupported("structured result"));
            }
            self.last_resume = None;
            if let Some(job) = &self.held {
                if job.token() != cursor.token || &job.context != context {
                    return Err(Error::InvalidContinuation);
                }
                let mut job = self.held.take().unwrap();
                job.resume(text, output.is_error, &steer)
                    .map_err(Error::Native)?;
                job
            } else if self.approved.as_ref() == Some(&result.call_id) && !output.is_error {
                self.approved = None;
                Job::recover(context, conversation, call_id, text, &steer).map_err(Error::Native)?
            } else {
                return Err(Error::Unsupported("interrupted job needs explicit resume"));
            }
        } else {
            let [item] = &request.input[..] else {
                return Err(Error::Unsupported("expected fresh prompt"));
            };
            if self.held.is_some() || self.approved.is_some() {
                return Err(Error::Unsupported("not a fresh job"));
            }
            Job::start(context, user(item)?).map_err(Error::Native)?
        };
        let block = job.next().map_err(Error::Native)?;
        let continuation_token = if matches!(block, ModelOutput::ToolCall(_)) {
            let token = job.token();
            self.held = Some(job);
            Some(token)
        } else {
            None
        };
        Ok(ModelResponse {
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
        })
    }
}

fn user(input: &ModelInput) -> Result<&str, Error> {
    if let ModelInput::User(MessageOrigin::Client, blocks) = input
        && let [ContentBlock::Text(text)] = &blocks[..]
    {
        return Ok(text);
    }
    Err(Error::Unsupported("expected client text"))
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidContinuation => "no matching held call",
            Self::Unsupported(reason) => reason,
            Self::Native(_) => "driving agy job",
        })
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Native(source) => Some(source.as_ref()),
            _ => None,
        }
    }
}

impl fleet_core::Error<ModelsErrorKind> for Error {
    fn kind(&self) -> ModelsErrorKind {
        match self {
            Self::InvalidContinuation => ModelsErrorKind::InvalidContinuation,
            _ => ModelsErrorKind::Other,
        }
    }

    fn recovery(&self) -> Recovery {
        Recovery::Never
    }
}
