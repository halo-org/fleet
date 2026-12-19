use crate::bindings::{
    exports::fleet::providers::tools::ToolsError,
    fleet::providers::{
        agents::{self, AgentsError, AgentsErrorKind, MessageId},
        call_state, tool_access,
        types::{
            AgentId, ContentBlock, Recovery, ToolAccessError, ToolAccessErrorKind, ToolKey,
            ToolOutput,
        },
    },
    wasi::clocks::{monotonic_clock, system_clock},
};
use core::time::Duration;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

/// An operation on the calling agent's queue requested by the prelude.
#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Message {
    Send(String),
    Edit { id: String, text: String },
    Withdraw(String),
    Consumed(String),
}

/// A script operation, before assigning its position in the run.
pub enum Request {
    Tool(ToolKey, String),
    Sleep(u32),
    Message { action: Message, digest: String },
}

impl Request {
    pub fn message(input: &str) -> serde_json::Result<Self> {
        Ok(Self::Message {
            action: serde_json::from_str(input)?,
            digest: format!("{:x}", Sha256::digest(input)),
        })
    }
}

/// A run's private checkpoint. Tool access keeps the tool inputs and outputs.
#[derive(Default, Deserialize, Serialize)]
pub struct Replay {
    detach_at: Option<u64>,
    steps: Vec<Step>,
    #[serde(skip)]
    position: usize,
    #[serde(skip)]
    tools: u64,
}

/// An operation up to and including the last checkpoint.
#[derive(Deserialize, Serialize)]
enum Step {
    Tool,
    Sleep {
        ms: u32,
        until: u64,
    },
    Message {
        digest: String,
        result: Option<Reply>,
    },
}

/// A promise result that can be replayed without calling the host.
#[derive(Clone, Deserialize, Serialize)]
pub enum Reply {
    Sent(String),
    Changed(bool),
    Consumed(bool),
    Rejected(String),
}

/// An operation ready to run concurrently with others.
pub enum Started {
    Tool(String, ToolKey, String),
    Sleep { ms: u32, until: u64 },
    Message(Reply),
    Wait { position: usize, id: MessageId },
}

/// The result to deliver when an operation reaches the front of the queue.
pub enum Response {
    Tool(ToolOutput),
    Slept { ms: u32, until: u64 },
    Reply(Reply),
    Wait { position: usize, reply: Reply },
}

/// An error the script cannot catch.
pub enum Error {
    Stopped(&'static str),
    Failed(ToolsError),
}

const CONFLICT: Error = Error::Stopped(
    "The run could not be resumed because its calls changed. Some calls may already \
     have taken effect.",
);

impl Error {
    /// Returns a message for the model or propagates the failure to Fleet for recovery.
    pub fn stopped(self) -> Result<&'static str, ToolsError> {
        match self {
            Self::Stopped(text) => Ok(text),
            Self::Failed(error) => Err(error),
        }
    }
}

impl From<ToolAccessError> for Error {
    fn from(error: ToolAccessError) -> Self {
        match error.kind {
            ToolAccessErrorKind::BudgetExceeded => Self::Stopped(
                "The script's tool calls returned more data than a single run may keep. Split the \
                 work into smaller runs.",
            ),
            ToolAccessErrorKind::Conflict => CONFLICT,
            ToolAccessErrorKind::ToolNotFound
            | ToolAccessErrorKind::ScopeClosed
            | ToolAccessErrorKind::Other => Self::Failed(ToolsError {
                recovery: error.recovery,
                message: error.message,
            }),
        }
    }
}

impl Replay {
    pub async fn load() -> Result<Self, ToolsError> {
        let Some(bytes) = call_state::get().await.map_err(|error| ToolsError {
            recovery: error.recovery,
            message: format!("failed to read script checkpoint: {}", error.message),
        })?
        else {
            return Ok(Self::default());
        };
        serde_json::from_slice(&bytes).map_err(|error| ToolsError {
            recovery: Recovery::Never,
            message: format!("invalid script checkpoint: {error}"),
        })
    }

    async fn save(&self) -> Result<(), Error> {
        call_state::checkpoint(serde_json::to_vec(self).expect("script checkpoint serializes"))
            .await
            .map_err(|error| match error.kind {
                ToolAccessErrorKind::BudgetExceeded => Error::Stopped(
                    "The script needs more checkpoint space than a single run may keep. Split the \
                     work into smaller runs.",
                ),
                _ => error.into(),
            })
    }

    pub async fn detach_at(&mut self, delay: u32) -> Result<u64, Error> {
        if delay == 0 {
            return Ok(0);
        }
        if let Some(deadline) = self.detach_at {
            return Ok(deadline);
        }
        let deadline = deadline(delay);
        self.detach_at = Some(deadline);
        self.save().await?;
        Ok(deadline)
    }

    /// Starts operations in script order so message changes and checkpoints never race.
    pub async fn start(&mut self, agent: AgentId, request: Request) -> Result<Started, Error> {
        let position = self.position;
        self.position = position.saturating_add(1);
        let saved = self.steps.get(position);
        match (request, saved) {
            (Request::Tool(tool, input), None | Some(Step::Tool)) => {
                let key = self.tools.to_string();
                self.tools = self.tools.saturating_add(1);
                Ok(Started::Tool(key, tool, input))
            }
            (
                Request::Sleep(ms),
                Some(Step::Sleep {
                    ms: previous,
                    until,
                }),
            ) if ms == *previous => Ok(Started::Sleep { ms, until: *until }),
            (Request::Sleep(ms), None) => {
                let until = if ms == 0 { 0 } else { deadline(ms) };
                self.steps.resize_with(position, || Step::Tool);
                self.steps.push(Step::Sleep { ms, until });
                if ms != 0 {
                    self.save().await?;
                }
                Ok(Started::Sleep { ms, until })
            }
            (
                Request::Message { digest, .. },
                Some(Step::Message {
                    digest: previous,
                    result: Some(result),
                }),
            ) if digest == *previous => Ok(Started::Message(result.clone())),
            (
                Request::Message {
                    action: Message::Consumed(text),
                    digest,
                },
                Some(Step::Message {
                    digest: previous,
                    result: None,
                }),
            ) if digest == *previous => {
                let id = message_id(&text).ok_or(CONFLICT)?;
                Ok(Started::Wait { position, id })
            }
            (Request::Message { action, digest }, None) => {
                let (started, result) = message(agent, position, action).await?;
                self.steps.resize_with(position, || Step::Tool);
                self.steps.push(Step::Message { digest, result });
                self.save().await?;
                Ok(started)
            }
            _ => Err(CONFLICT),
        }
    }

    /// Checkpoints consumption waits in delivery order, before the script can act on them.
    pub async fn complete(&mut self, response: Result<Response, Error>) -> Result<Response, Error> {
        let response = response?;
        if let Response::Wait { position, reply } = &response {
            let Some(Step::Message { result, .. }) = self.steps.get_mut(*position) else {
                return Err(CONFLICT);
            };
            *result = Some(reply.clone());
            self.save().await?;
        }
        Ok(response)
    }
}

impl Started {
    pub async fn finish(self) -> Result<Response, Error> {
        match self {
            Self::Tool(key, tool, input) => match tool_access::call(key, tool, input).await {
                Ok(output) => Ok(Response::Tool(output)),
                Err(error) if error.kind == ToolAccessErrorKind::ToolNotFound => {
                    Ok(Response::Reply(Reply::Rejected(error.message)))
                }
                Err(error) => Err(error.into()),
            },
            Self::Sleep { ms, until } => {
                wait(until).await;
                Ok(Response::Slept { ms, until })
            }
            Self::Message(result) => Ok(Response::Reply(result)),
            Self::Wait { position, id } => {
                let reply = match agents::consumed(id).await {
                    Ok(consumed) => Reply::Consumed(consumed),
                    Err(error) if error.kind == AgentsErrorKind::ScopeClosed => {
                        return Err(Error::Stopped("The script was interrupted."));
                    }
                    Err(error) if error.kind == AgentsErrorKind::Conflict => {
                        Reply::Rejected(error.message)
                    }
                    Err(error) => message_error(error, "wait for message consumption")?,
                };
                Ok(Response::Wait { position, reply })
            }
        }
    }
}

/// Starts a message operation and returns its checkpoint result, absent for a pending wait.
async fn message(
    agent: AgentId,
    position: usize,
    action: Message,
) -> Result<(Started, Option<Reply>), Error> {
    let key = format!("code {position}");
    let ready = |reply: Reply| (Started::Message(reply.clone()), Some(reply));
    let invalid = || ready(Reply::Rejected("Invalid message ID.".into()));
    let content = |text| vec![ContentBlock::Text(text)];
    let result = match action {
        Message::Send(text) => agents::send(key, agent, content(text)).await.map(|id| {
            let value = (u128::from(id.high) << 64) | u128::from(id.low);
            Reply::Sent(value.to_string())
        }),
        Message::Edit { id, text } => {
            let Some(id) = message_id(&id) else {
                return Ok(invalid());
            };
            agents::edit(key, id, content(text))
                .await
                .map(|()| Reply::Changed(true))
        }
        Message::Withdraw(id) => {
            let Some(id) = message_id(&id) else {
                return Ok(invalid());
            };
            agents::withdraw(key, id)
                .await
                .map(|()| Reply::Changed(true))
        }
        Message::Consumed(text) => {
            let Some(id) = message_id(&text) else {
                return Ok(invalid());
            };
            return Ok((Started::Wait { position, id }, None));
        }
    };
    let reply = match result {
        Ok(reply) => reply,
        Err(error) if error.kind == AgentsErrorKind::NotPending => Reply::Changed(false),
        Err(error) => message_error(error, "change an agent message")?,
    };
    Ok(ready(reply))
}

fn message_error(error: AgentsError, operation: &str) -> Result<Reply, Error> {
    match error.kind {
        AgentsErrorKind::AccessDenied
        | AgentsErrorKind::AgentNotFound
        | AgentsErrorKind::MessageNotFound => Ok(Reply::Rejected(error.message)),
        AgentsErrorKind::Conflict => Err(CONFLICT),
        AgentsErrorKind::NotPending | AgentsErrorKind::ScopeClosed | AgentsErrorKind::Other => {
            Err(Error::Failed(ToolsError {
                recovery: Recovery::Unknown,
                message: format!("failed to {operation}: {}", error.message),
            }))
        }
    }
}

fn message_id(text: &str) -> Option<MessageId> {
    let id = text.parse::<u128>().ok()?;
    (id.to_string() == text).then(|| MessageId {
        high: u64::try_from(id >> 64).expect("high half fits"),
        low: u64::try_from(id & u128::from(u64::MAX)).expect("low half fits"),
    })
}

fn now() -> u64 {
    let time = system_clock::now();
    let elapsed = Duration::new(
        time.seconds.try_into().unwrap_or_default(),
        time.nanoseconds,
    );
    u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX)
}

fn deadline(ms: u32) -> u64 {
    now().saturating_add(u64::from(ms).saturating_mul(1_000_000))
}

/// Waits out the remaining time to a deadline in Unix nanoseconds.
pub async fn wait(until: u64) {
    if until == 0 {
        return;
    }
    let remaining = until.saturating_sub(now());
    if remaining > 0 {
        monotonic_clock::wait_for(remaining).await;
    }
}
