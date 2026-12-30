//! Settled client inputs in event order, maintained with all feature sets.

use crate::{
    StoreError, data,
    records::{self, Records},
};
use redb::{ReadableDatabase as _, ReadableTable, Table};
use serde::{Deserialize, de::IgnoredAny};

/// The cursor and text of a client input, keyed by its one-based position.
pub const BY_POSITION: u8 = 40;
/// The position of a client input, keyed by its event cursor.
pub const BY_CURSOR: u8 = 41;

type Index<'a> = Records<Table<'a, &'static [u8], &'static [u8]>>;

/// Reads only input fields so arbitrary nested tool and model data can be skipped.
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
}

#[derive(Deserialize)]
struct Input(
    IgnoredAny,
    Vec<data::ContentBlock>,
    #[serde(default)] data::MessageOrigin,
);

/// Reads the pre-upgrade snapshot while building the index in the upgrade transaction.
pub fn backfill(database: &redb::Database, records: &mut Index<'_>) -> Result<(), StoreError> {
    let transaction = database.begin_read()?;
    let history = transaction.open_table(records::RECORDS)?;
    let prefix = [records::EVENT];
    for entry in history.range(prefix.as_slice()..records::prefix_end(&prefix).as_slice())? {
        let (key, value) = entry?;
        let record: HistoryRecord = serde_json::from_slice(value.value())?;
        if let Some(Input(_, blocks, data::MessageOrigin::Client)) = record.event.payload.input {
            let (id, _) = key
                .value()
                .strip_prefix(&prefix)
                .and_then(<[u8]>::split_first_chunk)
                .ok_or(StoreError::UnsupportedFormat)?;
            append(
                records,
                u128::from_be_bytes(*id),
                record.event.cursor,
                &blocks,
            )?;
        }
    }
    Ok(())
}

pub fn append(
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
    let position = position_at(records, agent, u128::MAX)?
        .checked_add(1)
        .expect("message positions do not overflow");
    records.put(
        &records::key(BY_POSITION, agent, &position.to_be_bytes()),
        &(cursor, text),
    )?;
    records.put(
        &records::key(BY_CURSOR, agent, &cursor.to_be_bytes()),
        &position,
    )
}

/// Counts the client inputs through the given cursor.
pub fn position_at<T: ReadableTable<&'static [u8], &'static [u8]>>(
    records: &Records<T>,
    agent: u128,
    cursor: u128,
) -> Result<u64, StoreError> {
    let start = records::key(BY_CURSOR, agent, &[]);
    let end = records::prefix_end(&records::key(BY_CURSOR, agent, &cursor.to_be_bytes()));
    Ok(records
        .range(&start, &end)?
        .next_back()
        .transpose()?
        .unwrap_or(0))
}

#[cfg(all(test, feature = "queries"))]
mod tests {
    use super::*;
    use crate::{IndexedMessage, MessageIndex, MessageIndexQuery, MessagePageStart, Store};
    use fleet_core::{Agent, ClientStore as _, Configured, JsonObject};
    use serde_json::json;

    #[test]
    fn upgrade_indexes_legacy_client_inputs_including_media_only_messages() {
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
                store
                    .worker()
                    .call(|worker| {
                        let transaction = worker.database.begin_write()?;
                        {
                            let mut records = Records(transaction.open_table(records::RECORDS)?);
                            records.put(&[], &17_u32)?;
                            let inputs = [
                                json!([1, [{"Text": "private"}], {"ToolCall": "call"}]),
                                json!([2, [{"Image": 42}]]),
                                json!([3, [{"Text": "Hello"}]]),
                            ];
                            for (cursor, input) in (0_u128..).zip(inputs) {
                                let record = json!({
                                    "event": {"cursor": cursor, "payload": {"Input": input}},
                                    "revision": 1,
                                });
                                records.put(
                                    &records::key(records::EVENT, 1, &cursor.to_be_bytes()),
                                    &record,
                                )?;
                            }
                            let nested = format!("{}0{}", "[".repeat(124), "]".repeat(124));
                            let content: serde_json::Value = serde_json::from_str(&nested)?;
                            let tool = json!({
                                "event": {
                                    "cursor": 3,
                                    "payload": {"ToolResult": {
                                        "call_id": "call",
                                        "output": {"content": [], "structured_content": content, "is_error": false}
                                    }}
                                },
                                "revision": 1,
                            });
                            records.put(&records::key(records::EVENT, 1, &3_u128.to_be_bytes()), &tool)?;
                            let mut agent = records.agent(1)?;
                            agent.latest_event = Some(3);
                            records.save_agent(&agent)?;
                        }
                        transaction.commit()?;
                        Ok(())
                    })
                    .await
                    .unwrap();
            }

            let store = Store::open(&path).unwrap();
            let query = MessageIndexQuery::Page {
                start: MessagePageStart::Around(0.into()),
                limit: 1.try_into().unwrap(),
                highlight: None,
            };
            let page = store.message_index(agent.id, query).await.unwrap();
            assert_eq!(page.revision, 1.into());
            assert_eq!(
                page.value,
                MessageIndex::Page {
                    total: 2,
                    messages: vec![IndexedMessage {
                        position: 1,
                        cursor: 1.into(),
                        preview: String::new()
                    }],
                }
            );
            let search = MessageIndexQuery::Search("hello".into());
            let matches = store.message_index(agent.id, search).await.unwrap();
            assert_eq!(matches.value, MessageIndex::Matches(vec![2]));
        });
    }
}
