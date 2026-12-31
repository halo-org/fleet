//! Settled chat messages in event order, maintained with all feature sets.

use crate::{
    StoreError, data,
    records::{self, Records},
};
use redb::{ReadableDatabase as _, ReadableTable, Table};
use serde::{Deserialize, Serialize, de::IgnoredAny};

/// Messages keyed by their one-based position across both authors.
pub const BY_POSITION: u8 = 40;
/// Cumulative counts through each event with indexed messages.
pub const BY_CURSOR: u8 = 41;
/// Global positions keyed by position among user messages.
pub const BY_USER: u8 = 42;
/// Global positions keyed by position among agent messages.
pub const BY_AGENT: u8 = 43;

/// The author of a settled chat message.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageAuthor {
    /// A client input.
    User,
    /// A run of model response text.
    Agent,
}

#[derive(Serialize, Deserialize)]
pub struct Message {
    pub cursor: u128,
    pub author: MessageAuthor,
    pub run: usize,
    pub text: String,
}

#[derive(Default, Serialize, Deserialize)]
pub struct Counts {
    pub user: u64,
    pub agent: u64,
}

impl Counts {
    pub const fn total(&self) -> u64 {
        self.user
            .checked_add(self.agent)
            .expect("message positions do not overflow")
    }
}

type Index<'a> = Records<Table<'a, &'static [u8], &'static [u8]>>;

/// Reads only chat fields so arbitrary nested tool and model data can be skipped.
#[derive(Deserialize)]
struct HistoryRecord {
    event: HistoryEvent,
}

#[derive(Deserialize)]
struct HistoryEvent {
    cursor: u128,
    payload: Payload,
}

#[derive(Deserialize)]
struct Payload {
    #[serde(rename = "Input")]
    input: Option<Input>,
    #[serde(rename = "ModelResponse")]
    response: Option<Response>,
}

#[derive(Deserialize)]
struct Response {
    output: Vec<Output>,
}

#[derive(Deserialize)]
struct Output {
    #[serde(rename = "Text")]
    text: Option<String>,
    #[serde(rename = "Opaque")]
    opaque: Option<IgnoredAny>,
}

#[derive(Deserialize)]
struct Input(
    IgnoredAny,
    Vec<data::ContentBlock>,
    #[serde(default)] data::MessageOrigin,
);

/// Reads the pre-upgrade snapshot while building the index in the upgrade transaction.
pub fn backfill(database: &redb::Database, records: &mut Index<'_>) -> Result<(), StoreError> {
    for kind in [BY_POSITION, BY_CURSOR] {
        let prefix = [kind];
        records.0.retain_in(
            prefix.as_slice()..records::prefix_end(&prefix).as_slice(),
            |_, _| false,
        )?;
    }
    let transaction = database.begin_read()?;
    let history = transaction.open_table(records::RECORDS)?;
    let prefix = [records::EVENT];
    for entry in history.range(prefix.as_slice()..records::prefix_end(&prefix).as_slice())? {
        let (key, value) = entry?;
        let record: HistoryRecord = serde_json::from_slice(value.value())?;
        let (id, _) = key
            .value()
            .strip_prefix(&prefix)
            .and_then(<[u8]>::split_first_chunk)
            .ok_or(StoreError::UnsupportedFormat)?;
        let agent = u128::from_be_bytes(*id);
        let HistoryEvent { cursor, payload } = record.event;
        if let Some(Input(_, blocks, data::MessageOrigin::Client)) = payload.input {
            append_input(records, agent, cursor, &blocks)?;
        } else if let Some(response) = payload.response {
            let output = response
                .output
                .iter()
                .filter(|block| block.opaque.is_none())
                .map(|block| block.text.as_deref());
            append_response(records, agent, cursor, output)?;
        }
    }
    Ok(())
}

pub fn append_input(
    records: &mut Index<'_>,
    agent: u128,
    cursor: u128,
    blocks: &[data::ContentBlock],
) -> Result<(), StoreError> {
    let text = blocks
        .iter()
        .filter_map(|block| match block {
            data::ContentBlock::Text(text) => Some(text.as_str()),
            data::ContentBlock::Image(_) | data::ContentBlock::Attachment { .. } => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    append(
        records,
        agent,
        &Message {
            cursor,
            author: MessageAuthor::User,
            run: 0,
            text,
        },
    )
}

pub fn append_response<'a>(
    records: &mut Index<'_>,
    agent: u128,
    cursor: u128,
    mut output: impl Iterator<Item = Option<&'a str>>,
) -> Result<(), StoreError> {
    let runs = core::iter::from_fn(|| {
        let mut text = output.by_ref().flatten().next()?.to_owned();
        while let Some(Some(block)) = output.next() {
            text.push_str("\n\n");
            text.push_str(block);
        }
        Some(text)
    });
    for (run, text) in runs.enumerate() {
        if text.trim().is_empty() {
            continue;
        }
        append(
            records,
            agent,
            &Message {
                cursor,
                author: MessageAuthor::Agent,
                run,
                text,
            },
        )?;
    }
    Ok(())
}

fn append(records: &mut Index<'_>, agent: u128, message: &Message) -> Result<(), StoreError> {
    let mut counts = counts_at(records, agent, u128::MAX)?;
    let (kind, position) = match message.author {
        MessageAuthor::User => (BY_USER, &mut counts.user),
        MessageAuthor::Agent => (BY_AGENT, &mut counts.agent),
    };
    *position = position
        .checked_add(1)
        .expect("message positions do not overflow");
    let key = records::key(kind, agent, &position.to_be_bytes());
    let total = counts.total();
    records.put(&key, &total)?;
    records.put(
        &records::key(BY_POSITION, agent, &total.to_be_bytes()),
        message,
    )?;
    records.put(
        &records::key(BY_CURSOR, agent, &message.cursor.to_be_bytes()),
        &counts,
    )
}

/// Counts the messages through the given cursor, including all runs at that cursor.
pub fn counts_at<T: ReadableTable<&'static [u8], &'static [u8]>>(
    records: &Records<T>,
    agent: u128,
    cursor: u128,
) -> Result<Counts, StoreError> {
    let start = records::key(BY_CURSOR, agent, &[]);
    let end = records::prefix_end(&records::key(BY_CURSOR, agent, &cursor.to_be_bytes()));
    Ok(records
        .range(&start, &end)?
        .next_back()
        .transpose()?
        .unwrap_or_default())
}

#[cfg(all(test, feature = "queries"))]
mod tests {
    use super::*;
    use crate::{
        IndexedMessage, MessageIndex, MessageIndexQuery, MessagePageStart, MessageScope, Store,
    };
    use fleet_core::{Agent, ClientStore as _, Configured, JsonObject};
    use serde_json::json;

    fn write_format_18_history(worker: &mut crate::worker::Worker) -> Result<(), StoreError> {
        let transaction = worker.database.begin_write()?;
        {
            let mut records = Records(transaction.open_table(records::RECORDS)?);
            records.put(&[], &18_u32)?;
            for (position, text) in [(1_u64, ""), (2, "Hello")] {
                let cursor = u128::from(position);
                records.put(
                    &records::key(BY_POSITION, 1, &position.to_be_bytes()),
                    &(cursor, text),
                )?;
                records.put(
                    &records::key(BY_CURSOR, 1, &cursor.to_be_bytes()),
                    &position,
                )?;
            }
            let nested = format!("{}0{}", "[".repeat(124), "]".repeat(124));
            let content: serde_json::Value = serde_json::from_str(&nested)?;
            let history = [
                json!({"Input": [1, [{"Text": "private"}], {"ToolCall": "call"}]}),
                json!({"Input": [2, [{"Image": 42}]]}),
                json!({"Input": [3, [{"Text": "Hello"}]]}),
                json!({"ToolResult": {
                    "call_id": "call",
                    "output": {"content": [], "structured_content": content, "is_error": false}
                }}),
                json!({"ModelResponse": {"output": [
                    {"Text": ""},
                    {"Reasoning": {"content": "private"}},
                    {"ToolCall": {"input": content}},
                    {"Text": "Hello"},
                    {"Opaque": "private"},
                    {"Text": "again"}
                ]}}),
            ];
            for (cursor, payload) in (0_u128..).zip(history) {
                let record = json!({
                    "event": {"cursor": cursor, "payload": payload},
                    "revision": 1,
                });
                records.put(
                    &records::key(records::EVENT, 1, &cursor.to_be_bytes()),
                    &record,
                )?;
            }
            let mut agent = records.agent(1)?;
            agent.latest_event = Some(4);
            records.save_agent(&agent)?;
        }
        transaction.commit()?;
        Ok(())
    }

    #[test]
    fn upgrade_rebuilds_the_client_index_with_response_runs() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("fleet.db");
        let agent = Agent {
            id: 1.into(),
            role: Configured {
                name: "assistant".into(),
                config: JsonObject::new(),
            },
            extensions: JsonObject::new(),
        };
        futures_executor::block_on(async {
            {
                let store = Store::open(&path).unwrap();
                store.create_agent("create", &agent, None).await.unwrap();
                store.worker().call(write_format_18_history).await.unwrap();
            }

            let store = Store::open(&path).unwrap();
            let query = MessageIndexQuery::Page {
                start: MessagePageStart::Around(0.into()),
                limit: 1.try_into().unwrap(),
                highlight: None,
            };
            let page = store
                .message_index(agent.id, MessageScope::User, query)
                .await
                .unwrap();
            assert_eq!(page.revision, 1.into());
            assert_eq!(
                page.value,
                MessageIndex::Page {
                    total: 2,
                    messages: vec![IndexedMessage {
                        position: 1,
                        cursor: 1.into(),
                        author: MessageAuthor::User,
                        run: 0,
                        preview: String::new()
                    }],
                }
            );
            let query = MessageIndexQuery::Page {
                start: MessagePageStart::Latest,
                limit: 1.try_into().unwrap(),
                highlight: None,
            };
            let page = store
                .message_index(agent.id, MessageScope::Agent, query)
                .await
                .unwrap();
            assert_eq!(
                page.value,
                MessageIndex::Page {
                    total: 1,
                    messages: vec![IndexedMessage {
                        position: 1,
                        cursor: 4.into(),
                        author: MessageAuthor::Agent,
                        run: 1,
                        preview: "Hello\n\nagain".into()
                    }],
                }
            );
            let search = MessageIndexQuery::Search("hello".into());
            let matches = store
                .message_index(agent.id, MessageScope::All, search)
                .await
                .unwrap();
            assert_eq!(matches.value, MessageIndex::Matches(vec![2, 3]));
        });
    }
}
