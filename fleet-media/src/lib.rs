//! Bounded media extraction with sandboxed `FFmpeg` processes on Linux.

mod decoder;

use core::fmt;
use fleet_core::BlobId;
use fleet_kit::{
    Blobs, BlobsErrorKind, ExtractedMedia, Extraction, Media, MediaErrorKind as Kind, MediaInfo,
};
use std::{borrow::Cow, collections::VecDeque, path::PathBuf, sync::Arc};
use tempfile::TempPath;
use tokio::{
    io::AsyncWriteExt as _,
    sync::{Mutex, Semaphore},
};

/// A processor with a private, bounded cache of seekable sources and encoded observations.
///
/// Requires Bubblewrap, prlimit, ffprobe and ffmpeg in `/usr/bin`. No processes run until
/// the first inspection. Dropping a request stops its decoder.
pub struct Ffmpeg<B> {
    blobs: B,
    directory: PathBuf,
    cache: Mutex<Cache>,
    decoders: Semaphore,
}

#[derive(Default)]
struct Cache {
    sources: VecDeque<(BlobId, Arc<TempPath>, MediaInfo)>,
    results: VecDeque<(BlobId, Extraction, ExtractedMedia)>,
}

impl Cache {
    fn source(&mut self, id: BlobId) -> Option<(Arc<TempPath>, MediaInfo)> {
        let index = self.sources.iter().position(|entry| entry.0 == id)?;
        let entry = self.sources.remove(index)?;
        let source = (Arc::clone(&entry.1), entry.2);
        self.sources.push_front(entry);
        Some(source)
    }

    fn result(&mut self, source: BlobId, request: Extraction) -> Option<ExtractedMedia> {
        let index = self
            .results
            .iter()
            .position(|(id, extraction, _)| *id == source && *extraction == request)?;
        let entry = self.results.remove(index)?;
        let result = entry.2.clone();
        self.results.push_front(entry);
        Some(result)
    }
}

impl<B> Ffmpeg<B> {
    /// Reads recordings through the given blob capability and creates temporary files
    /// in `directory`. The directory is created on first use.
    pub fn new(blobs: B, directory: PathBuf) -> Self {
        Self {
            blobs,
            directory,
            cache: Mutex::default(),
            decoders: Semaphore::new(2),
        }
    }
}

impl<B: Blobs + Sync> Ffmpeg<B>
where
    B::Error: Send + Sync,
{
    async fn check(&self, id: BlobId) -> Result<(), MediaError> {
        let info = self
            .blobs
            .get(id)
            .await
            .map_err(MediaError::blob)?
            .ok_or_else(|| MediaError::new(Kind::NotFound, "recording no longer available"))?;
        if !fleet_kit::is_audio_video(&info.media_type) {
            return Err(MediaError::invalid());
        }
        Ok(())
    }

    async fn source(&self, id: BlobId) -> Result<(Arc<TempPath>, MediaInfo), MediaError> {
        let cached = self.cache.lock().await.source(id);
        if let Some(source) = cached {
            return Ok(source);
        }
        tokio::fs::create_dir_all(&self.directory)
            .await
            .map_err(|error| MediaError {
                kind: Kind::Other,
                message: format!("failed to create media cache {}", self.directory.display())
                    .into(),
                source: Some(Box::new(error)),
            })?;
        let (handle, file) = tempfile::NamedTempFile::new_in(&self.directory)
            .map_err(MediaError::cache)?
            .into_parts();
        let bytes = self
            .blobs
            .read(id, 40 * 1024 * 1024)
            .await
            .map_err(MediaError::blob)?;
        let mut writer = tokio::fs::File::from_std(handle);
        writer.write_all(&bytes).await.map_err(MediaError::io)?;
        writer.flush().await.map_err(MediaError::io)?;
        drop(bytes);
        let info = decoder::inspect(&file).await?;
        let file = Arc::new(file);
        let mut cache = self.cache.lock().await;
        cache.sources.retain(|entry| entry.0 != id);
        cache.sources.push_front((id, Arc::clone(&file), info));
        cache.sources.truncate(4);
        drop(cache);
        Ok((file, info))
    }
}

impl<B: Blobs + Sync> Media for Ffmpeg<B>
where
    B::Error: Send + Sync,
{
    type Error = MediaError;

    async fn inspect(&self, source: BlobId) -> Result<MediaInfo, Self::Error> {
        self.check(source).await?;
        let cached = self.cache.lock().await.source(source);
        if let Some((_, info)) = cached {
            return Ok(info);
        }
        let _permit = self.decoders.acquire().await.expect("never closed");
        Ok(self.source(source).await?.1)
    }

    async fn extract(
        &self,
        source: BlobId,
        request: Extraction,
    ) -> Result<ExtractedMedia, Self::Error> {
        self.check(source).await?;
        let cached = self.cache.lock().await.result(source, request);
        if let Some(result) = cached {
            return Ok(result);
        }
        let permit = self.decoders.acquire().await.expect("never closed");
        let (file, info) = self.source(source).await?;
        let result = decoder::extract(&file, &self.directory, info, request).await?;
        drop(permit);
        let mut cache = self.cache.lock().await;
        cache
            .results
            .retain(|(id, extraction, _)| *id != source || *extraction != request);
        cache.results.push_front((source, request, result.clone()));
        let mut remaining = 40 * 1024 * 1024_usize;
        cache.results.truncate(128);
        cache.results.retain(|(_, _, result)| {
            let size = result
                .images
                .iter()
                .map(|image| image.bytes.len())
                .sum::<usize>()
                .saturating_add(result.audio.as_ref().map_or(0, |audio| audio.bytes.len()));
            remaining.checked_sub(size).is_some_and(|rest| {
                remaining = rest;
                true
            })
        });
        drop(cache);
        Ok(result)
    }
}

/// A source or decoder error.
#[derive(Debug)]
pub struct MediaError {
    kind: Kind,
    message: Cow<'static, str>,
    source: Option<Box<dyn core::error::Error + Send + Sync>>,
}

impl MediaError {
    const fn new(kind: Kind, message: &'static str) -> Self {
        Self {
            kind,
            message: Cow::Borrowed(message),
            source: None,
        }
    }

    const fn invalid() -> Self {
        Self::new(Kind::Invalid, "invalid recording or extraction parameters")
    }

    const fn limit() -> Self {
        Self::new(Kind::TooLarge, "media extraction limit exceeded")
    }

    fn cache(error: std::io::Error) -> Self {
        Self {
            kind: Kind::Other,
            message: "failed to create temporary media file".into(),
            source: Some(Box::new(error)),
        }
    }

    fn io(error: std::io::Error) -> Self {
        Self {
            kind: Kind::Other,
            message: "failed to run sandboxed media processor".into(),
            source: Some(Box::new(error)),
        }
    }

    fn blob(error: impl fleet_core::Error<BlobsErrorKind> + Send + Sync + 'static) -> Self {
        let kind = match error.kind() {
            BlobsErrorKind::NotFound => Kind::NotFound,
            BlobsErrorKind::TooLarge => Kind::TooLarge,
            _ => Kind::Other,
        };
        Self {
            kind,
            message: "failed to load recording".into(),
            source: Some(Box::new(error)),
        }
    }
}

impl fmt::Display for MediaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl core::error::Error for MediaError {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        self.source.as_deref().map(|source| source as _)
    }
}

impl fleet_core::Error<Kind> for MediaError {
    fn kind(&self) -> Kind {
        self.kind
    }
}
