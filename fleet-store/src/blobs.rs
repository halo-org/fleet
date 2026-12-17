use crate::{
    Store, StoreError,
    blob_records::{self, Metadata},
    records::{self, Records},
};
use fleet_core::{AgentId, BlobId};
use fleet_kit::{BlobMetadata, Blobs, BlobsErrorKind, ImageDimensions};
use image::{ImageFormat, ImageReader, Limits};
use redb::{ReadableDatabase as _, ReadableTable as _};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::io::Cursor;

#[cfg(test)]
mod tests;

/// The maximum size of a blob accepted by this store.
pub const MAX_BLOB_BYTES: u64 = 40 * 1024 * 1024;
/// The maximum size of an individual resumable upload chunk.
pub const MAX_UPLOAD_CHUNK_BYTES: usize = 1024 * 1024;
const MAX_UPLOADS: usize = 64;
const MAX_STAGING_BYTES: u64 = 256 * 1024 * 1024;
const DIGEST_CHUNK_BYTES: usize = 1024 * 1024;

fn limit(media_type: &str) -> u64 {
    if blob_records::is_media(media_type) {
        MAX_BLOB_BYTES
    } else {
        10 * 1024 * 1024
    }
}

/// A resumable upload. Its ID is separate from the resulting blob ID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Upload {
    /// The caller-assigned upload identity, retained across retries.
    pub id: u128,
    /// The declared media type.
    pub media_type: String,
    /// The declared total length.
    pub size: u64,
    /// The number of durably accepted bytes.
    pub offset: u64,
    /// When this session and its completion receipt expire, in Unix milliseconds.
    pub expires_at: u64,
    /// The published blob, if completion succeeded.
    pub blob: Option<BlobId>,
}

#[derive(Clone, Serialize, Deserialize)]
struct UploadRecord {
    media_type: String,
    size: u64,
    offset: u64,
    expires_at: u64,
    blob: Option<u128>,
}

impl UploadRecord {
    fn public(&self, id: u128) -> Upload {
        Upload {
            id,
            media_type: self.media_type.clone(),
            size: self.size,
            offset: self.offset,
            expires_at: self.expires_at,
            blob: self.blob.map(Into::into),
        }
    }
}

fn inspect(media_type: &str, content: &[u8]) -> Result<Metadata, StoreError> {
    let size = u64::try_from(content.len()).map_err(|_| StoreError::BlobTooLarge)?;
    if size == 0 || size > limit(media_type) {
        return Err(StoreError::BlobTooLarge);
    }
    if media_type.is_empty()
        || media_type.len() > 100
        || !media_type.is_ascii()
        || media_type.bytes().any(|byte| byte.is_ascii_control())
    {
        return Err(StoreError::InvalidBlob);
    }
    if blob_records::is_media(media_type)
        && fleet_kit::audio_video_type(content) != Some(media_type)
    {
        return Err(StoreError::InvalidBlob);
    }
    let dimensions = if media_type.starts_with("image/") {
        let format = match media_type {
            "image/png" => ImageFormat::Png,
            "image/jpeg" => ImageFormat::Jpeg,
            "image/gif" => ImageFormat::Gif,
            "image/webp" => ImageFormat::WebP,
            _ => return Err(StoreError::InvalidBlob),
        };
        if image::guess_format(content).ok() != Some(format) {
            return Err(StoreError::InvalidBlob);
        }
        let dimensions = ImageReader::with_format(Cursor::new(content), format)
            .into_dimensions()
            .map_err(|_| StoreError::InvalidBlob)?;
        if dimensions.0 == 0
            || dimensions.1 == 0
            || dimensions.0 > 8192
            || dimensions.1 > 8192
            || u64::from(dimensions.0).saturating_mul(u64::from(dimensions.1)) > 32_000_000
        {
            return Err(StoreError::BlobTooLarge);
        }
        let mut reader = ImageReader::with_format(Cursor::new(content), format);
        let mut limits = Limits::default();
        limits.max_image_width = Some(8192);
        limits.max_image_height = Some(8192);
        limits.max_alloc = Some(128 * 1024 * 1024);
        reader.limits(limits);
        let decoded = reader.decode().map_err(|_| StoreError::InvalidBlob)?;
        if u64::from(decoded.width()).saturating_mul(u64::from(decoded.height())) > 32_000_000 {
            return Err(StoreError::BlobTooLarge);
        }
        Some((decoded.width(), decoded.height()))
    } else {
        None
    };
    Ok(Metadata {
        media_type: media_type.into(),
        size,
        image: dimensions,
        digest: Sha256::digest(content).into(),
        chunk_digests: if blob_records::is_media(media_type) && content.len() > DIGEST_CHUNK_BYTES {
            content
                .chunks(DIGEST_CHUNK_BYTES)
                .map(|chunk| Sha256::digest(chunk).into())
                .collect()
        } else {
            Vec::new()
        },
    })
}

fn verified_range<'a>(
    content: &'a [u8],
    info: &Metadata,
    range: core::ops::Range<usize>,
) -> Result<&'a [u8], StoreError> {
    if u64::try_from(content.len()).ok() != Some(info.size) {
        return Err(StoreError::InvalidBlob);
    }
    let bytes = content.get(range.clone()).ok_or(StoreError::InvalidBlob)?;
    if info.chunk_digests.is_empty() || bytes.len() == content.len() {
        if <[u8; 32]>::from(Sha256::digest(content)) != info.digest {
            return Err(StoreError::InvalidBlob);
        }
    } else {
        let first = range.start.div_euclid(DIGEST_CHUNK_BYTES);
        let end = range.end.div_ceil(DIGEST_CHUNK_BYTES);
        for (index, chunk) in content
            .chunks(DIGEST_CHUNK_BYTES)
            .enumerate()
            .take(end)
            .skip(first)
        {
            let digest: [u8; 32] = Sha256::digest(chunk).into();
            if info.chunk_digests.get(index) != Some(&digest) {
                return Err(StoreError::InvalidBlob);
            }
        }
    }
    Ok(bytes)
}

fn metadata(value: &Metadata) -> BlobMetadata {
    BlobMetadata {
        media_type: value.media_type.clone(),
        size: value.size,
        image: value
            .image
            .map(|(width, height)| ImageDimensions { width, height }),
    }
}

fn publish(
    transaction: &redb::WriteTransaction,
    records: &mut Records<redb::Table<'_, &[u8], &[u8]>>,
    info: &Metadata,
    content: &[u8],
) -> Result<u128, StoreError> {
    let mut table = transaction.open_table(blob_records::BYTES)?;
    let id = blob_records::new_id(records, &table)?;
    table.insert(id, content)?;
    records.put(&records::key(blob_records::METADATA, id, &[]), info)?;
    Ok(id)
}

impl Blobs for Store {
    type Error = StoreError;

    async fn get(&self, id: BlobId) -> Result<Option<BlobMetadata>, StoreError> {
        self.worker()
            .call(move |worker| {
                let transaction = worker.database.begin_read()?;
                let records = Records(transaction.open_table(records::RECORDS)?);
                Ok(blob_records::lookup(&records, id.into())?
                    .as_ref()
                    .map(metadata))
            })
            .await
    }

    async fn read(&self, id: BlobId, limit: u64) -> Result<Vec<u8>, StoreError> {
        self.blob_bytes(id, limit, None).await
    }

    fn put(
        &self,
        _media_type: &str,
        _content: &[u8],
    ) -> impl Future<Output = Result<(BlobId, BlobMetadata), StoreError>> + Send {
        core::future::ready(Err(StoreError::BlobDenied))
    }
}

/// Blob access with writes owned by one agent.
#[derive(Clone)]
pub struct AgentBlobs {
    store: Store,
    agent_id: AgentId,
}

impl Blobs for AgentBlobs {
    type Error = StoreError;

    async fn get(&self, id: BlobId) -> Result<Option<BlobMetadata>, StoreError> {
        self.store.get(id).await
    }

    async fn read(&self, id: BlobId, limit: u64) -> Result<Vec<u8>, StoreError> {
        self.store.read(id, limit).await
    }

    async fn put(
        &self,
        media_type: &str,
        content: &[u8],
    ) -> Result<(BlobId, BlobMetadata), StoreError> {
        if content.is_empty()
            || u64::try_from(content.len()).map_err(|_| StoreError::BlobTooLarge)?
                > limit(media_type)
        {
            return Err(StoreError::BlobTooLarge);
        }
        let media_type = media_type.to_owned();
        let content = content.to_vec();
        let agent_id = self.agent_id;
        self.store
            .worker()
            .call(move |worker| {
                let info = inspect(&media_type, &content)?;
                let transaction = worker.database.begin_write()?;
                let mut records = Records(transaction.open_table(records::RECORDS)?);
                let owner = agent_id.into();
                records.agent(owner)?;
                let key = blob_records::dedup_key(owner, &info);
                if let Some(id) = records.get::<u128>(&key)? {
                    let table = transaction.open_table(blob_records::BYTES)?;
                    if table.get(id)?.is_none_or(|value| value.value() != content) {
                        return Err(StoreError::InvalidBlob);
                    }
                    return Ok((id.into(), metadata(&info)));
                }
                let id = publish(&transaction, &mut records, &info, &content)?;
                blob_records::own(&mut records, owner, id, &info)?;
                drop(records);
                transaction.commit()?;
                Ok((id.into(), metadata(&info)))
            })
            .await
    }
}

fn upload(
    table: &impl redb::ReadableTable<u128, &'static [u8]>,
    id: u128,
) -> Result<UploadRecord, StoreError> {
    let value = table.get(id)?.ok_or(StoreError::UploadNotFound)?;
    let record: UploadRecord = serde_json::from_slice(value.value())?;
    if record.expires_at <= crate::agents::now_millis() {
        return Err(StoreError::UploadNotFound);
    }
    Ok(record)
}

fn chunk_key(id: u128, offset: u64) -> Vec<u8> {
    [id.to_be_bytes().as_slice(), offset.to_be_bytes().as_slice()].concat()
}

fn remove_chunks(table: &mut redb::Table<'_, &[u8], &[u8]>, id: u128) -> Result<(), StoreError> {
    let start = chunk_key(id, 0);
    let end = chunk_key(id, u64::MAX);
    let keys = table
        .range(start.as_slice()..=end.as_slice())?
        .map(|entry| entry.map(|(key, _)| key.value().to_vec()))
        .collect::<Result<Vec<_>, _>>()?;
    for key in keys {
        table.remove(key.as_slice())?;
    }
    Ok(())
}

impl Store {
    /// Reads a byte range of an immutable blob. The end is exclusive.
    ///
    /// # Errors
    ///
    /// Returns an error for an unavailable blob, invalid range or corrupt contents.
    pub async fn read_blob_range(
        &self,
        id: BlobId,
        range: core::ops::Range<u64>,
    ) -> Result<Vec<u8>, StoreError> {
        self.blob_bytes(id, MAX_BLOB_BYTES, Some(range)).await
    }

    async fn blob_bytes(
        &self,
        id: BlobId,
        limit: u64,
        range: Option<core::ops::Range<u64>>,
    ) -> Result<Vec<u8>, StoreError> {
        self.worker()
            .call(move |worker| {
                let transaction = worker.database.begin_read()?;
                let records = Records(transaction.open_table(records::RECORDS)?);
                let info =
                    blob_records::lookup(&records, id.into())?.ok_or(StoreError::BlobNotFound)?;
                if info.size > limit.min(MAX_BLOB_BYTES) {
                    return Err(StoreError::BlobTooLarge);
                }
                let table = transaction.open_table(blob_records::BYTES)?;
                let content = table.get(u128::from(id))?.ok_or(StoreError::InvalidBlob)?;
                let range = range.unwrap_or(0..info.size);
                let start = usize::try_from(range.start).map_err(|_| StoreError::InvalidBlob)?;
                let end = usize::try_from(range.end).map_err(|_| StoreError::InvalidBlob)?;
                Ok(verified_range(content.value(), &info, start..end)?.to_vec())
            })
            .await
    }

    /// Assigns ownership of new blobs to the given agent.
    #[must_use]
    pub fn agent_blobs(&self, agent_id: AgentId) -> AgentBlobs {
        AgentBlobs {
            store: self.clone(),
            agent_id,
        }
    }

    /// Creates a bounded upload session. Matching retries return the existing session.
    ///
    /// # Errors
    ///
    /// Returns an error for unsupported attachments, exhausted staging capacity, or a reused ID with
    /// different arguments. Expired sessions are reclaimed before capacity is checked.
    pub async fn create_upload(
        &self,
        id: u128,
        media_type: &str,
        size: u64,
    ) -> Result<Upload, StoreError> {
        if !matches!(
            media_type,
            "image/png" | "image/jpeg" | "image/gif" | "image/webp"
        ) && !blob_records::is_media(media_type)
        {
            return Err(StoreError::InvalidBlob);
        }
        if size == 0 || size > limit(media_type) {
            return Err(StoreError::BlobTooLarge);
        }
        let media_type = media_type.to_owned();
        self.worker()
            .call(move |worker| {
                let transaction = worker.database.begin_write()?;
                let result = {
                    let mut table = transaction.open_table(blob_records::UPLOADS)?;
                    let mut chunks = transaction.open_table(blob_records::CHUNKS)?;
                    let now = crate::agents::now_millis();
                    let records = table
                        .iter()?
                        .map(|entry| {
                            let (key, value) = entry?;
                            Ok((
                                key.value(),
                                serde_json::from_slice::<UploadRecord>(value.value())?,
                            ))
                        })
                        .collect::<Result<Vec<_>, StoreError>>()?;
                    let mut index = Records(transaction.open_table(records::RECORDS)?);
                    let (mut count, mut reserved) = blob_records::expire(&transaction, &mut index)?;
                    for (key, record) in records {
                        if record.expires_at <= now {
                            table.remove(key)?;
                            remove_chunks(&mut chunks, key)?;
                        } else if record.blob.is_none() {
                            count = count.saturating_add(1);
                            reserved = reserved.saturating_add(record.size);
                        }
                    }
                    if let Some(value) = table.get(id)? {
                        let record: UploadRecord = serde_json::from_slice(value.value())?;
                        if record.size != size || record.media_type != media_type {
                            return Err(StoreError::UploadConflict);
                        }
                        record.public(id)
                    } else {
                        if count >= MAX_UPLOADS || reserved.saturating_add(size) > MAX_STAGING_BYTES
                        {
                            return Err(StoreError::BlobTooLarge);
                        }
                        let record = UploadRecord {
                            media_type,
                            size,
                            offset: 0,
                            expires_at: now.saturating_add(blob_records::UPLOAD_LIFETIME),
                            blob: None,
                        };
                        table.insert(id, serde_json::to_vec(&record)?.as_slice())?;
                        record.public(id)
                    }
                };
                transaction.commit()?;
                Ok(result)
            })
            .await
    }

    /// Returns the durably accepted offset and completion state.
    ///
    /// # Errors
    ///
    /// Returns an error when the upload is absent, expired, or cannot be read.
    pub async fn upload(&self, id: u128) -> Result<Upload, StoreError> {
        self.worker()
            .call(move |worker| {
                let transaction = worker.database.begin_read()?;
                Ok(upload(&transaction.open_table(blob_records::UPLOADS)?, id)?.public(id))
            })
            .await
    }

    /// Appends a chunk at exactly the current offset, atomically advancing that offset.
    ///
    /// # Errors
    ///
    /// Returns an error for an absent or completed upload, a mismatched offset, or a size limit.
    pub async fn append_upload(
        &self,
        id: u128,
        offset: u64,
        content: &[u8],
    ) -> Result<Upload, StoreError> {
        if content.is_empty() || content.len() > MAX_UPLOAD_CHUNK_BYTES {
            return Err(StoreError::BlobTooLarge);
        }
        let content = content.to_vec();
        self.worker()
            .call(move |worker| {
                let transaction = worker.database.begin_write()?;
                let result = {
                    let mut table = transaction.open_table(blob_records::UPLOADS)?;
                    let mut record = upload(&table, id)?;
                    if record.blob.is_some() || record.offset != offset {
                        return Err(StoreError::UploadConflict);
                    }
                    let end = offset
                        .checked_add(
                            u64::try_from(content.len()).map_err(|_| StoreError::BlobTooLarge)?,
                        )
                        .ok_or(StoreError::BlobTooLarge)?;
                    if end > record.size {
                        return Err(StoreError::BlobTooLarge);
                    }
                    transaction
                        .open_table(blob_records::CHUNKS)?
                        .insert(chunk_key(id, offset).as_slice(), content.as_slice())?;
                    record.offset = end;
                    table.insert(id, serde_json::to_vec(&record)?.as_slice())?;
                    record.public(id)
                };
                transaction.commit()?;
                Ok(result)
            })
            .await
    }

    /// Validates and publishes a complete attachment. Repeated completion returns the same blob ID.
    ///
    /// # Errors
    ///
    /// Returns an error for incomplete, invalid, expired, or conflicting uploads.
    pub async fn complete_upload(&self, id: u128) -> Result<BlobId, StoreError> {
        self.worker()
            .call(move |worker| {
                let transaction = worker.database.begin_write()?;
                let mut record = upload(&transaction.open_table(blob_records::UPLOADS)?, id)?;
                if let Some(blob) = record.blob {
                    return Ok(blob.into());
                }
                if record.offset != record.size {
                    return Err(StoreError::UploadConflict);
                }
                let table = transaction.open_table(blob_records::CHUNKS)?;
                let start = chunk_key(id, 0);
                let end = chunk_key(id, u64::MAX);
                let mut bytes = Vec::with_capacity(
                    usize::try_from(record.size).map_err(|_| StoreError::BlobTooLarge)?,
                );
                for entry in table.range(start.as_slice()..=end.as_slice())? {
                    let (_, value) = entry?;
                    bytes.extend_from_slice(value.value());
                    if u64::try_from(bytes.len()).map_err(|_| StoreError::BlobTooLarge)?
                        > record.size
                    {
                        return Err(StoreError::InvalidBlob);
                    }
                }
                if u64::try_from(bytes.len()).ok() != Some(record.size) {
                    return Err(StoreError::InvalidBlob);
                }
                let info = inspect(&record.media_type, &bytes)?;
                drop(table);
                let blob = {
                    let mut records = Records(transaction.open_table(records::RECORDS)?);
                    let mut table = transaction.open_table(blob_records::UPLOADS)?;
                    let blob = publish(&transaction, &mut records, &info, &bytes)?;
                    blob_records::stage(&mut records, blob, info.size, record.expires_at)?;
                    record.blob = Some(blob);
                    table.insert(id, serde_json::to_vec(&record)?.as_slice())?;
                    remove_chunks(&mut transaction.open_table(blob_records::CHUNKS)?, id)?;
                    blob
                };
                transaction.commit()?;
                Ok(blob.into())
            })
            .await
    }

    /// Discards an upload session and its staging bytes, but never a claimed blob.
    ///
    /// # Errors
    ///
    /// Returns an error when storage fails. Absent sessions are already discarded.
    pub async fn delete_upload(&self, id: u128) -> Result<(), StoreError> {
        self.worker()
            .call(move |worker| {
                let transaction = worker.database.begin_write()?;
                let mut table = transaction.open_table(blob_records::UPLOADS)?;
                if let Some(value) = table.remove(id)? {
                    let record: UploadRecord = serde_json::from_slice(value.value())?;
                    if let Some(blob) = record.blob {
                        blob_records::discard(&transaction, blob)?;
                    }
                }
                drop(table);
                remove_chunks(&mut transaction.open_table(blob_records::CHUNKS)?, id)?;
                transaction.commit()?;
                Ok(())
            })
            .await
    }
}

impl fleet_core::Error<BlobsErrorKind> for StoreError {
    fn kind(&self) -> BlobsErrorKind {
        match self {
            Self::BlobNotFound => BlobsErrorKind::NotFound,
            Self::BlobDenied | Self::AgentNotFound => BlobsErrorKind::Denied,
            Self::BlobTooLarge => BlobsErrorKind::TooLarge,
            Self::InvalidBlob | Self::Encoding(_) => BlobsErrorKind::InvalidData,
            _ => BlobsErrorKind::Other,
        }
    }
}
