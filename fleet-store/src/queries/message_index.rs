use super::ReadRecords;
use crate::{Store, StoreError, message_index, records};
use core::{num::NonZeroUsize, ops::ControlFlow};
use fleet_core::{AgentId, EventCursor};
use fleet_kit::QueryResponse;

/// A read of settled client inputs in event order.
pub enum MessageIndexQuery {
    /// Read consecutive inputs.
    Page {
        /// Where to place the page.
        start: MessagePageStart,
        /// The maximum number of inputs.
        limit: NonZeroUsize,
        /// A literal to show in previews when present.
        highlight: Option<String>,
    },
    /// Find all inputs containing this literal, ignoring case.
    Search(String),
}

/// Where to place a page of client inputs.
#[derive(Clone, Copy)]
pub enum MessagePageStart {
    /// End at the last input.
    Latest,
    /// Skip this many inputs.
    Offset(u64),
    /// Center on the last input at or before this cursor, or the first input.
    Around(EventCursor),
}

/// The result of a message index read.
#[derive(Debug, PartialEq, Eq)]
pub enum MessageIndex {
    /// A page of inputs, oldest first.
    Page {
        /// The number of client inputs in the history.
        total: u64,
        /// The requested inputs.
        messages: Vec<IndexedMessage>,
    },
    /// The one-based positions of matching inputs in ascending order.
    Matches(Vec<u64>),
}

/// A client input in the event log.
#[derive(Debug, PartialEq, Eq)]
pub struct IndexedMessage {
    /// The one-based position among client inputs.
    pub position: u64,
    /// The cursor of the input event.
    pub cursor: EventCursor,
    /// At most 512 characters of the input's text.
    pub preview: String,
}

impl Store {
    /// Pages or searches an agent's settled client inputs.
    ///
    /// # Errors
    ///
    /// Returns an error if the agent is missing or the index cannot be read.
    pub async fn message_index(
        &self,
        agent: AgentId,
        query: MessageIndexQuery,
    ) -> Result<QueryResponse<MessageIndex>, StoreError> {
        match query {
            MessageIndexQuery::Search(text) => self.search_inputs(agent, &text).await,
            MessageIndexQuery::Page {
                start,
                limit,
                highlight,
            } => {
                self.query(agent, None, move |records, agent| {
                    page(records, agent.agent.id, start, limit, highlight.as_deref())
                })
                .await
            }
        }
    }

    /// The range holds one snapshot across batches. Other jobs can run between batches.
    async fn search_inputs(
        &self,
        agent: AgentId,
        text: &str,
    ) -> Result<QueryResponse<MessageIndex>, StoreError> {
        let snapshot = self
            .query(agent, None, |records, agent| {
                inputs(records, agent.agent.id, 1)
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
                        let (_, text) = row?;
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
    records: &ReadRecords,
    agent: u128,
    start: MessagePageStart,
    limit: NonZeroUsize,
    highlight: Option<&str>,
) -> Result<MessageIndex, StoreError> {
    let total = message_index::position_at(records, agent, u128::MAX)?;
    let size = u64::try_from(limit.get()).expect("page size fits u64");
    let last = total.saturating_sub(size);
    let offset = match start {
        MessagePageStart::Latest => last,
        MessagePageStart::Offset(offset) => offset,
        MessagePageStart::Around(cursor) => {
            let position = message_index::position_at(records, agent, cursor.into())?;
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
        .zip(inputs(records, agent, first)?)
        .take(limit.get())
    {
        let (cursor, text) = row?;
        messages.push(IndexedMessage {
            position,
            cursor: cursor.into(),
            preview: preview(&text, needle.as_deref()),
        });
    }
    Ok(MessageIndex::Page { total, messages })
}

fn inputs(
    records: &ReadRecords,
    agent: u128,
    first: u64,
) -> Result<impl Iterator<Item = Result<(u128, String), StoreError>> + use<>, StoreError> {
    let start = records::key(message_index::BY_POSITION, agent, &first.to_be_bytes());
    let end = records::prefix_end(&records::key(message_index::BY_POSITION, agent, &[]));
    Ok(records
        .0
        .range(start.as_slice()..end.as_slice())?
        .map(|entry| {
            let (_, value) = entry?;
            Ok(serde_json::from_slice(value.value())?)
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
