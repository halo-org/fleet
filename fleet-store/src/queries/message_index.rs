use super::ReadRecords;
use crate::{MessageAuthor, Store, StoreError, message_index, records};
use core::{num::NonZeroUsize, ops::ControlFlow};
use fleet_core::{AgentId, EventCursor};
use fleet_kit::QueryResponse;

/// Which messages to count, page and search.
#[derive(Clone, Copy, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageScope {
    /// Client inputs.
    User,
    /// Runs of model response text.
    Agent,
    /// Both authors in event order.
    All,
}

/// A read of settled chat messages in event order.
pub enum MessageIndexQuery {
    /// Read consecutive messages.
    Page {
        /// Where to place the page.
        start: MessagePageStart,
        /// The maximum number of messages.
        limit: NonZeroUsize,
        /// A literal to show in previews when present.
        highlight: Option<String>,
    },
    /// Find all messages containing this literal, ignoring case.
    Search(String),
}

/// Where to place a page of messages.
#[derive(Clone, Copy)]
pub enum MessagePageStart {
    /// End at the last message.
    Latest,
    /// Skip this many messages.
    Offset(u64),
    /// Center on the last message at or before this cursor, or the first message.
    Around(EventCursor),
}

/// The result of a message index read.
#[derive(Debug, PartialEq, Eq)]
pub enum MessageIndex {
    /// A page of messages, oldest first.
    Page {
        /// The number of messages in scope.
        total: u64,
        /// The requested messages.
        messages: Vec<IndexedMessage>,
    },
    /// The one-based positions of matching messages in ascending order.
    Matches(Vec<u64>),
}

/// A settled message in the event log.
#[derive(Debug, PartialEq, Eq)]
pub struct IndexedMessage {
    /// The one-based position in scope.
    pub position: u64,
    /// The cursor of the containing event.
    pub cursor: EventCursor,
    /// Who wrote the message.
    pub author: MessageAuthor,
    /// The zero-based text run in the response, or zero for inputs.
    pub run: usize,
    /// At most 512 characters of the message's text.
    pub preview: String,
}

impl Store {
    /// Pages or searches an agent's settled chat messages.
    ///
    /// # Errors
    ///
    /// Returns an error if the agent is missing or the index cannot be read.
    pub async fn message_index(
        &self,
        agent: AgentId,
        scope: MessageScope,
        query: MessageIndexQuery,
    ) -> Result<QueryResponse<MessageIndex>, StoreError> {
        match query {
            MessageIndexQuery::Search(text) => self.search_messages(agent, scope, &text).await,
            MessageIndexQuery::Page {
                start,
                limit,
                highlight,
            } => {
                self.query(agent, None, move |records, agent| {
                    page(
                        records,
                        agent.agent.id,
                        scope,
                        start,
                        limit,
                        highlight.as_deref(),
                    )
                })
                .await
            }
        }
    }

    /// The range holds one snapshot across batches. Other jobs can run between batches.
    async fn search_messages(
        &self,
        agent: AgentId,
        scope: MessageScope,
        text: &str,
    ) -> Result<QueryResponse<MessageIndex>, StoreError> {
        let snapshot = self
            .query(agent, None, move |records, agent| {
                rows(records, agent.agent.id, scope, 1)
            })
            .await?;
        let mut rows = (1..).zip(snapshot.value);
        let mut needle = fold(text);
        let mut positions = Vec::new();
        loop {
            let batch = self
                .worker()
                .call(move |_| {
                    let mut remaining = 256_usize * 1024;
                    for _ in 0..256 {
                        let Some((position, row)) = rows.next() else {
                            return Ok(ControlFlow::Break(positions));
                        };
                        let text = row?.text;
                        if fold(&text).contains(&needle) {
                            positions.push(position);
                        }
                        remaining = remaining.saturating_sub(text.len());
                        if remaining == 0 {
                            break;
                        }
                    }
                    Ok(ControlFlow::Continue((rows, needle, positions)))
                })
                .await?;
            match batch {
                ControlFlow::Continue(next) => (rows, needle, positions) = next,
                ControlFlow::Break(matches) => {
                    return Ok(QueryResponse {
                        revision: snapshot.revision,
                        value: MessageIndex::Matches(matches),
                    });
                }
            }
        }
    }
}

fn page(
    records: ReadRecords,
    agent: u128,
    scope: MessageScope,
    start: MessagePageStart,
    limit: NonZeroUsize,
    highlight: Option<&str>,
) -> Result<MessageIndex, StoreError> {
    let position_at = |cursor| {
        let counts = message_index::counts_at(&records, agent, cursor)?;
        Ok::<_, StoreError>(match scope {
            MessageScope::User => counts.user,
            MessageScope::Agent => counts.agent,
            MessageScope::All => counts.total(),
        })
    };
    let total = position_at(u128::MAX)?;
    let size = u64::try_from(limit.get()).expect("page size fits u64");
    let last = total.saturating_sub(size);
    let offset = match start {
        MessagePageStart::Latest => last,
        MessagePageStart::Offset(offset) => offset,
        MessagePageStart::Around(cursor) => {
            let position = position_at(cursor.into())?;
            position
                .saturating_sub(1)
                .saturating_sub(size.div_euclid(2))
                .min(last)
        }
    };
    let needle = highlight.map(fold);
    let mut messages = Vec::new();
    let first = offset.saturating_add(1);
    for (position, row) in (first..=total)
        .zip(rows(records, agent, scope, first)?)
        .take(limit.get())
    {
        let row = row?;
        messages.push(IndexedMessage {
            position,
            cursor: row.cursor.into(),
            author: row.author,
            run: row.run,
            preview: preview(&row.text, needle.as_deref()),
        });
    }
    Ok(MessageIndex::Page { total, messages })
}

fn rows(
    records: ReadRecords,
    agent: u128,
    scope: MessageScope,
    first: u64,
) -> Result<impl Iterator<Item = Result<message_index::Message, StoreError>>, StoreError> {
    let kind = match scope {
        MessageScope::User => message_index::BY_USER,
        MessageScope::Agent => message_index::BY_AGENT,
        MessageScope::All => message_index::BY_POSITION,
    };
    let start = records::key(kind, agent, &first.to_be_bytes());
    let end = records::prefix_end(&records::key(kind, agent, &[]));
    Ok(records
        .0
        .range(start.as_slice()..end.as_slice())?
        .map(move |entry| {
            let (_, value) = entry?;
            if matches!(scope, MessageScope::All) {
                return Ok(serde_json::from_slice(value.value())?);
            }
            let position: u64 = serde_json::from_slice(value.value())?;
            let key = records::key(message_index::BY_POSITION, agent, &position.to_be_bytes());
            records
                .get(&key)?
                .ok_or(StoreError::Conflict("message index is invalid"))
        }))
}

/// Simple case folding preserves character positions in the original text.
fn fold(text: &str) -> String {
    if text.is_ascii() {
        return text.to_ascii_lowercase();
    }
    text.chars()
        .map(|c| {
            unicode_case_mapping::case_folded(c)
                .and_then(|code| char::from_u32(code.get()))
                .unwrap_or(c)
        })
        .collect()
}

fn preview(text: &str, needle: Option<&str>) -> String {
    let start = needle
        .and_then(|needle| {
            fold(text)
                .split_once(needle)
                .map(|(before, _)| before.chars().count())
        })
        .unwrap_or(0)
        .saturating_sub(48);
    let prefix = if start == 0 { "" } else { "… " };
    prefix
        .chars()
        .chain(text.chars().skip(start))
        .take(512)
        .collect()
}
