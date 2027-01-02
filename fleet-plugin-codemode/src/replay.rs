//! Private state of one invocation. Tool receipts stay in tool access until the driving call ends.
use crate::bindings::{
    exports::fleet::providers::tools::ToolsError,
    fleet::providers::{
        agents::{self, AgentsError, AgentsErrorKind, MessageId},
        call_state, tool_access,
        types::{
            AgentId, Attachment, BlobId, ContentBlock, Recovery, ToolAccessError,
            ToolAccessErrorKind, ToolKey, ToolOutput,
        },
    },
    wasi::clocks::{monotonic_clock, system_clock},
};
use core::time::Duration;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::collections::BTreeMap;

const VERSION: &[u8] = b"Code Mode\x02";

/// A script checkpoint followed by its VM snapshot.
#[derive(Default, Deserialize, Serialize)]
pub struct Replay {
    pub detach_at: Option<u64>,
    pub catalog: String,
    pub log: Vec<String>,
    pub attachments: BTreeMap<u64, Vec<Image>>,
    pub active: BTreeMap<u64, Ticket>,
    /// Elapsed wait shared with earlier deliveries, by still running request.
    pub waited_ns: BTreeMap<u64, u64>,
    pub tools: u64,
    pub checks: u32,
    pub searches: u32,
    #[serde(skip)]
    pub snapshot: Vec<u8>,
}

#[derive(Deserialize, Serialize)]
pub struct Image {
    high: u64,
    low: u64,
    media_type: String,
    name: Option<String>,
}

impl From<Attachment> for Image {
    fn from(a: Attachment) -> Self {
        Self {
            high: a.blob_id.high,
            low: a.blob_id.low,
            media_type: a.media_type,
            name: a.name,
        }
    }
}

impl From<Image> for Attachment {
    fn from(a: Image) -> Self {
        Self {
            blob_id: BlobId {
                high: a.high,
                low: a.low,
            },
            media_type: a.media_type,
            name: a.name,
        }
    }
}

/// Stable identities or deadlines for admitted operations, indexed by VM request ID.
#[derive(Clone, Copy, Deserialize, Serialize)]
pub enum Ticket {
    Tool(u64),
    Sleep(u64),
    Message,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Message {
    Send(String),
    Edit { id: String, text: String },
    Withdraw(String),
    Consumed(String),
}

pub enum Request {
    Tool(u64, ToolKey, String),
    Sleep { ms: u32, until: u64 },
    Message(Message),
}

pub enum Response {
    Tool(ToolOutput),
    Slept { ms: u32 },
    Reply(Reply),
}

pub enum Reply {
    Sent(String),
    Changed(bool),
    Rejected(String),
}

pub enum Error {
    Stopped(&'static str),
    Failed(ToolsError),
}

pub const CONFLICT: Error = Error::Stopped(
    "The run could not be resumed because its calls changed. Some calls may already \
     have taken effect.",
);

impl Error {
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

pub fn invalid(error: impl core::fmt::Display) -> ToolsError {
    ToolsError {
        recovery: Recovery::Never,
        message: format!("invalid script checkpoint: {error}"),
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
        Self::decode(&bytes)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, ToolsError> {
        let bytes = bytes.strip_prefix(VERSION).ok_or_else(|| {
            invalid("unsupported version. Drain old runs before upgrading Code Mode.")
        })?;
        let (digest, body) = bytes
            .split_at_checked(32)
            .ok_or_else(|| invalid("truncated"))?;
        if AsRef::<[u8]>::as_ref(&Sha256::digest(body)) != digest {
            return Err(invalid("checksum mismatch"));
        }
        let mut parts = body.splitn(2, |b| *b == b'\n');
        let metadata = parts.next().unwrap_or_default();
        let snapshot = parts.next().ok_or_else(|| invalid("missing header"))?;
        let mut checkpoint: Self = serde_json::from_slice(metadata).map_err(invalid)?;
        checkpoint.snapshot = snapshot.to_vec();
        Ok(checkpoint)
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut bytes = VERSION.to_vec();
        let start = bytes.len().saturating_add(32);
        bytes.resize(start, 0);
        serde_json::to_writer(&mut bytes, self).expect("script checkpoint serializes");
        bytes.push(b'\n');
        bytes.extend_from_slice(&self.snapshot);
        let (header, body) = bytes.split_at_mut(start);
        header
            .split_at_mut(VERSION.len())
            .1
            .copy_from_slice(&Sha256::digest(body));
        bytes
    }

    pub async fn save(&self) -> Result<(), Error> {
        call_state::checkpoint(self.encode())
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
}

impl Request {
    pub const fn changes_message(&self) -> bool {
        matches!(
            self,
            Self::Message(Message::Send(_) | Message::Edit { .. } | Message::Withdraw(_))
        )
    }

    pub async fn finish(self, agent: AgentId, id: u64) -> Result<Response, Error> {
        match self {
            Self::Tool(key, tool, input) => {
                match tool_access::call(key.to_string(), tool, input).await {
                    Ok(output) => Ok(Response::Tool(output)),
                    Err(error) if error.kind == ToolAccessErrorKind::ToolNotFound => {
                        Ok(Response::Reply(Reply::Rejected(error.message)))
                    }
                    Err(error) => Err(error.into()),
                }
            }
            Self::Sleep { ms, until } => {
                wait(until).await;
                Ok(Response::Slept { ms })
            }
            Self::Message(action) => message(agent, id, action).await.map(Response::Reply),
        }
    }
}

async fn message(agent: AgentId, position: u64, action: Message) -> Result<Reply, Error> {
    let key = format!("code {position}");
    let invalid = || Reply::Rejected("Invalid message ID.".into());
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
            return match agents::consumed(id).await {
                Ok(consumed) => Ok(Reply::Changed(consumed)),
                Err(error) if error.kind == AgentsErrorKind::ScopeClosed => {
                    Err(Error::Stopped("The script was interrupted."))
                }
                Err(error) if error.kind == AgentsErrorKind::Conflict => {
                    Ok(Reply::Rejected(error.message))
                }
                Err(error) => message_error(error, "wait for message consumption"),
            };
        }
    };
    match result {
        Ok(reply) => Ok(reply),
        Err(error) if error.kind == AgentsErrorKind::NotPending => Ok(Reply::Changed(false)),
        Err(error) => message_error(error, "change an agent message"),
    }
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

pub fn deadline(ms: u32) -> u64 {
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
