use crate::{
    StoreError, data,
    records::{self, Records},
};
use redb::{ReadableTable, Table, TableDefinition, WriteTransaction};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

mod migration;
pub use migration::migrate;

pub const BYTES: TableDefinition<u128, &[u8]> = TableDefinition::new("blob_bytes");
pub const UPLOADS: TableDefinition<u128, &[u8]> = TableDefinition::new("uploads");
pub const CHUNKS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("upload_chunks");
#[cfg(feature = "blobs")]
pub const UPLOAD_LIFETIME: u64 = 24 * 60 * 60 * 1000;
pub const METADATA: u8 = 13;
const OWNED: u8 = 32;
pub const DEDUP: u8 = 33;
const STAGED: u8 = 34;
/// A bare ID distinguishes deleted images in replay from fabricated references.
pub const DELETED: u8 = 35;

type Index<'a> = Records<Table<'a, &'static [u8], &'static [u8]>>;

#[derive(Deserialize)]
struct UploadState {
    blob: Option<u128>,
}

#[derive(Serialize, Deserialize)]
struct Staged {
    id: u128,
    size: u64,
    expires_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Metadata {
    pub media_type: String,
    pub size: u64,
    pub image: Option<(u32, u32)>,
    pub digest: [u8; 32],
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chunk_digests: Vec<[u8; 32]>,
}

pub fn new_id(
    records: &Index<'_>,
    bytes: &impl ReadableTable<u128, &'static [u8]>,
) -> Result<u128, StoreError> {
    loop {
        let mut random = [0; 16];
        getrandom::fill(&mut random).map_err(StoreError::Random)?;
        let id = u128::from_be_bytes(random);
        if bytes.get(id)?.is_none()
            && records
                .get::<()>(&records::key(DELETED, id, &[]))?
                .is_none()
        {
            return Ok(id);
        }
    }
}

pub fn dedup_key(owner: u128, info: &Metadata) -> Vec<u8> {
    let mut key = records::key(DEDUP, owner, &info.digest);
    key.extend_from_slice(info.media_type.as_bytes());
    key
}

pub fn own(
    records: &mut Index<'_>,
    owner: u128,
    id: u128,
    info: &Metadata,
) -> Result<(), StoreError> {
    records.put(&records::key(OWNED, owner, &id.to_be_bytes()), &id)?;
    let key = dedup_key(owner, info);
    if records.get::<u128>(&key)?.is_none() {
        records.put(&key, &id)?;
    }
    Ok(())
}

#[cfg(feature = "blobs")]
pub fn stage(
    records: &mut Index<'_>,
    id: u128,
    size: u64,
    expires_at: u64,
) -> Result<(), StoreError> {
    records.put(
        &records::key(STAGED, id, &[]),
        &Staged {
            id,
            size,
            expires_at,
        },
    )
}

#[cfg(feature = "blobs")]
pub fn discard(transaction: &WriteTransaction, id: u128) -> Result<(), StoreError> {
    let mut records = Records(transaction.open_table(records::RECORDS)?);
    let key = records::key(STAGED, id, &[]);
    if records.get::<Staged>(&key)?.is_some() {
        records.remove(&key)?;
        records.remove(&records::key(METADATA, id, &[]))?;
        transaction.open_table(BYTES)?.remove(id)?;
    }
    Ok(())
}

pub fn expire(
    transaction: &WriteTransaction,
    records: &mut Index<'_>,
) -> Result<(usize, u64), StoreError> {
    let now = crate::agents::now_millis();
    let mut count = 0_usize;
    let mut reserved = 0_u64;
    let mut expired = Vec::new();
    for entry in records.prefix::<Staged>(&[STAGED])? {
        let entry = entry?;
        if entry.expires_at <= now {
            expired.push(entry.id);
        } else {
            count = count.saturating_add(1);
            reserved = reserved.saturating_add(entry.size);
        }
    }
    let mut bytes = transaction.open_table(BYTES)?;
    for id in expired {
        records.remove(&records::key(STAGED, id, &[]))?;
        records.remove(&records::key(METADATA, id, &[]))?;
        bytes.remove(id)?;
    }
    Ok((count, reserved))
}

#[cfg(feature = "blobs")]
pub fn lookup<T: ReadableTable<&'static [u8], &'static [u8]>>(
    records: &Records<T>,
    id: u128,
) -> Result<Option<Metadata>, StoreError> {
    if records
        .get::<Staged>(&records::key(STAGED, id, &[]))?
        .is_some_and(|s| s.expires_at <= crate::agents::now_millis())
    {
        return Ok(None);
    }
    records.get(&records::key(METADATA, id, &[]))
}

#[derive(Clone, Copy)]
enum Source {
    Message,
    ToolOutput,
    Compaction,
}

pub fn is_media(media_type: &str) -> bool {
    matches!(
        media_type,
        "audio/wav" | "audio/mpeg" | "audio/mp4" | "video/mp4"
    )
}

pub fn attach(
    records: &mut Index<'_>,
    agent: u128,
    content: &[data::ContentBlock],
) -> Result<(), StoreError> {
    validate(records, agent, content, Source::Message)
}

fn validate(
    records: &mut Index<'_>,
    agent: u128,
    content: &[data::ContentBlock],
    source: Source,
) -> Result<(), StoreError> {
    let mut size = 0_u64;
    let mut count = 0_u32;
    for block in content {
        let (id, media_type) = match block {
            data::ContentBlock::Text(_) => continue,
            data::ContentBlock::Image(id) => (*id, None),
            data::ContentBlock::Attachment {
                blob_id,
                media_type,
                name,
            } => {
                if name
                    .as_ref()
                    .is_some_and(|name| name.len() > 1024 || name.contains(char::is_control))
                {
                    return Err(StoreError::InvalidBlob);
                }
                (*blob_id, Some(media_type))
            }
        };
        let Some(metadata) = records.get::<Metadata>(&records::key(METADATA, id, &[]))? else {
            if !matches!(source, Source::Message)
                && records
                    .get::<()>(&records::key(DELETED, id, &[]))?
                    .is_some()
            {
                continue;
            }
            return Err(StoreError::BlobNotFound);
        };
        if media_type.map_or_else(
            || metadata.image.is_none(),
            |media_type| {
                *media_type != metadata.media_type
                    || (metadata.image.is_none() && !is_media(media_type))
            },
        ) {
            return Err(StoreError::InvalidBlob);
        }
        count = count.saturating_add(1);
        size = size.saturating_add(metadata.size);
        if count > 20 || size > 40 * 1024 * 1024 {
            return Err(StoreError::BlobTooLarge);
        }
        let key = records::key(STAGED, id, &[]);
        if let Some(staged) = records.get::<Staged>(&key)? {
            if matches!(source, Source::Compaction)
                || staged.expires_at <= crate::agents::now_millis()
            {
                return Err(StoreError::BlobNotFound);
            }
            records.remove(&key)?;
            own(records, agent, id, &metadata)?;
        }
    }
    Ok(())
}

/// Queued input and compactions replay existing attachments, even after their owner was deleted.
pub fn record_event(
    records: &mut Index<'_>,
    agent: u128,
    payload: &data::EventPayload,
) -> Result<(), StoreError> {
    match payload {
        data::EventPayload::ToolCallDetached(_, data::ToolDetach { output })
        | data::EventPayload::ToolResult(data::ToolResult { output, .. }) => {
            validate(records, agent, &output.content, Source::ToolOutput)
        }
        data::EventPayload::Compaction(compaction) => {
            for input in &compaction.input {
                let content = match input {
                    data::ModelInput::User(content)
                    | data::ModelInput::UserFromToolCall(_, content) => content,
                    data::ModelInput::ToolCallDetached(result)
                    | data::ModelInput::ToolResult(result) => &result.output.content,
                    _ => continue,
                };
                validate(records, agent, content, Source::Compaction)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

pub fn delete(
    transaction: &WriteTransaction,
    records: &mut Index<'_>,
    agents: &BTreeSet<u128>,
) -> Result<(), StoreError> {
    let mut deleted = BTreeSet::new();
    let mut bytes = transaction.open_table(BYTES)?;
    for &agent in agents {
        let prefix = records::key(OWNED, agent, &[]);
        let ids = records
            .prefix::<u128>(&prefix)?
            .collect::<Result<Vec<_>, _>>()?;
        for id in ids {
            records.remove(&records::key(OWNED, agent, &id.to_be_bytes()))?;
            records.remove(&records::key(METADATA, id, &[]))?;
            bytes.remove(id)?;
            records.put(&records::key(DELETED, id, &[]), &())?;
            deleted.insert(id);
        }
    }
    if !deleted.is_empty() {
        let mut uploads = transaction.open_table(UPLOADS)?;
        let mut receipts = Vec::new();
        for entry in uploads.iter()? {
            let (key, value) = entry?;
            let upload: UploadState = serde_json::from_slice(value.value())?;
            if upload.blob.is_some_and(|id| deleted.contains(&id)) {
                receipts.push(key.value());
            }
        }
        for id in receipts {
            uploads.remove(id)?;
        }
    }
    Ok(())
}
