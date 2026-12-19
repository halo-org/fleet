//! Client-side video observations. Only explicit attachments authorize a read.

use super::{api, inline};
use crate::OpenAiError;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use core::time::Duration;
use fleet_core::{BlobId, Error as _, ModelProviderToolCall, ModelsErrorKind};
use fleet_kit::{
    Blobs, BlobsErrorKind, Crop, ExtractedMedia, Extraction, ImageDimensions, ImageSampling, Media,
    MediaErrorKind, MediaInfo, MediaOutput,
};
use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeMap, BTreeSet};

const MAX_BYTES: usize = 40 * 1024 * 1024;
const NEW_READ_RESERVE: usize = 16 * 1024 * 1024;

pub enum Failure {
    Diagnostic(&'static str),
    Unavailable(OpenAiError),
    Provider(OpenAiError),
}

fn failure(error: impl fleet_core::Error<MediaErrorKind> + Send + Sync + 'static) -> Failure {
    match error.kind() {
        MediaErrorKind::Invalid => Failure::Diagnostic(
            "Cannot decode this recording or interval. Check the range, crop and requested tracks.",
        ),
        MediaErrorKind::NotFound => Failure::Diagnostic("Recording no longer available."),
        MediaErrorKind::TooLarge => Failure::Diagnostic(
            "Media limit exceeded. Request a shorter interval or fewer, smaller images.",
        ),
        MediaErrorKind::Unavailable => {
            Failure::Unavailable(OpenAiError::source("media processor unavailable", error))
        }
        MediaErrorKind::Other => {
            Failure::Provider(OpenAiError::source("failed to process recording", error))
        }
    }
}

pub trait Processor: Send + Sync {
    fn inspect(&self, id: BlobId) -> BoxFuture<'_, Result<MediaInfo, Failure>>;
    fn extract(
        &self,
        id: BlobId,
        request: Extraction,
    ) -> BoxFuture<'_, Result<ExtractedMedia, Failure>>;
}

impl<M: Media + Send + Sync> Processor for M {
    fn inspect(&self, id: BlobId) -> BoxFuture<'_, Result<MediaInfo, Failure>> {
        Box::pin(async move { Media::inspect(self, id).await.map_err(failure) })
    }
    fn extract(
        &self,
        id: BlobId,
        request: Extraction,
    ) -> BoxFuture<'_, Result<ExtractedMedia, Failure>> {
        Box::pin(async move { Media::extract(self, id, request).await.map_err(failure) })
    }
}

pub fn is_call(item: &Value) -> bool {
    matches!(
        item["type"].as_str(),
        Some("video_read_call" | "video_metadata_call")
    )
}

pub fn is_output(item: &Value) -> bool {
    matches!(
        item["type"].as_str(),
        Some("video_read_call_output" | "video_metadata_call_output")
    )
}

pub struct Videos {
    sources: BTreeSet<String>,
    remaining: usize,
}

impl Videos {
    pub const fn new() -> Self {
        Self {
            sources: BTreeSet::new(),
            remaining: MAX_BYTES,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.sources.is_empty()
    }

    async fn result(
        &mut self,
        call: &Value,
        processor: Option<&dyn Processor>,
    ) -> Result<Value, OpenAiError> {
        let Some(source) = call["video_id"]
            .as_str()
            .filter(|id| self.sources.contains(*id))
        else {
            return Ok("Unknown video. Use an attached video reference.".into());
        };
        let id = fleet_kit::parse_blob_uri(source).ok_or_else(invalid)?;
        let processor = processor.ok_or_else(invalid)?;
        match observe(processor, id, call, &mut self.remaining).await {
            Ok(result) => Ok(result),
            Err(Failure::Diagnostic(message)) => Ok(message.into()),
            Err(Failure::Unavailable(error) | Failure::Provider(error)) => Err(error),
        }
    }

    pub async fn record(
        &mut self,
        id: String,
        call: &mut Value,
        processor: Option<&dyn Processor>,
    ) -> Result<(ModelProviderToolCall, Value), OpenAiError> {
        if call.get("execution").is_some_and(|v| v != "client")
            || call.get("status").is_some_and(|s| s != "completed")
            || !call["call_id"].is_string()
        {
            return Err(invalid());
        }
        call["execution"] = "client".into();
        let result = self.result(call, processor).await?;
        let saved = observation(call, &result)?;
        Ok((
            ModelProviderToolCall {
                call_id: id.into(),
                name: "video_read".into(),
                content: None,
                payload: saved.to_string(),
            },
            output(call, result),
        ))
    }
}

fn observation(call: &Value, result: &Value) -> Result<Value, OpenAiError> {
    let mut saved = call.as_object().ok_or_else(invalid)?.clone();
    if result.is_string() || call["type"] == "video_metadata_call" {
        saved.insert("fleet_result".into(), result.clone());
    } else {
        saved.insert("fleet_digest".into(), digest(result)?.into());
    }
    Ok(Value::Object(saved))
}

fn output(call: &Value, result: Value) -> Value {
    let mut item = serde_json::Map::from_iter([
        ("execution".into(), "client".into()),
        ("call_id".into(), call["call_id"].clone()),
        ("output".into(), result),
    ]);
    let kind = if call["type"] == "video_metadata_call" {
        "video_metadata_call_output"
    } else {
        item.insert("status".into(), "completed".into());
        "video_read_call_output"
    };
    item.insert("type".into(), kind.into());
    Value::Object(item)
}

fn digest(value: &(impl Serialize + ?Sized)) -> Result<String, OpenAiError> {
    let mut hash = Sha256::new();
    serde_json::to_writer(&mut hash, value)
        .map_err(|error| OpenAiError::source("failed to hash video samples", error))?;
    Ok(STANDARD.encode(hash.finalize()))
}

#[derive(Deserialize)]
struct Read {
    start_seconds: f64,
    end_seconds: f64,
    modalities: Vec<String>,
    frames: Option<Frames>,
}

#[derive(Deserialize)]
struct Frames {
    fps: f64,
    size: Option<Size>,
    crop: Option<Rectangle>,
}

#[derive(Deserialize)]
struct Size {
    width: u32,
    height: u32,
}

#[derive(Deserialize)]
struct Rectangle {
    x: u32,
    y: u32,
    #[serde(flatten)]
    size: Size,
}

impl From<Size> for ImageDimensions {
    fn from(s: Size) -> Self {
        Self {
            width: s.width,
            height: s.height,
        }
    }
}

impl Read {
    fn request(self, info: MediaInfo) -> Option<Extraction> {
        let start = Duration::try_from_secs_f64(self.start_seconds).ok()?;
        let end = Duration::try_from_secs_f64(self.end_seconds)
            .ok()?
            .min(info.duration);
        if start >= end
            || self
                .modalities
                .iter()
                .any(|m| !matches!(m.as_str(), "frames" | "audio"))
            || self.frames.is_some() != self.modalities.iter().any(|m| m == "frames")
        {
            return None;
        }
        let images = self.frames.map(|f| ImageSampling {
            fps: f.fps,
            size: f.size.map(Into::into),
            crop: f.crop.map(|c| Crop {
                x: c.x,
                y: c.y,
                size: c.size.into(),
            }),
        });
        let audio = info.audio.is_some() && self.modalities.iter().any(|m| m == "audio");
        if audio && end.saturating_sub(start) < Duration::from_micros(12_500) {
            return None;
        }
        let output = match (images, audio) {
            (Some(s), true) => MediaOutput::ImagesAndAudio(s),
            (Some(s), false) => MediaOutput::Images(s),
            (None, true) => MediaOutput::Audio,
            (None, false) => return None,
        };
        Some(Extraction { start, end, output })
    }
}

async fn observe(
    processor: &dyn Processor,
    id: BlobId,
    call: &Value,
    remaining: &mut usize,
) -> Result<Value, Failure> {
    let info = processor.inspect(id).await?;
    let video = info.video.ok_or(Failure::Diagnostic("No video track."))?;
    if call["type"] == "video_metadata_call" {
        let mut data = serde_json::Map::from_iter([
            (
                "duration_seconds".into(),
                info.duration.as_secs_f64().into(),
            ),
            ("width".into(), video.size.width.into()),
            ("height".into(), video.size.height.into()),
            ("has_audio".into(), info.audio.is_some().into()),
        ]);
        if let Some(fps) = video.fps {
            data.insert("source_fps".into(), fps.into());
        }
        return Ok(Value::Object(data));
    }
    let request = Read::deserialize(call)
        .ok()
        .and_then(|r| r.request(info))
        .ok_or(Failure::Diagnostic(
            "Choose a valid video interval, modalities and available tracks.",
        ))?;
    let samples = processor.extract(id, request).await?;
    charge(&samples, remaining)?;
    let mut result = serde_json::Map::new();
    if !samples.images.is_empty() {
        let frames = samples
            .images
            .into_iter()
            .map(|frame| {
                json!({
                    "timestamp_seconds": frame.timestamp.as_secs_f64(),
                    "image_url": jpeg(&frame.bytes),
                })
            })
            .collect();
        result.insert("frames".into(), Value::Array(frames));
    }
    if let Some(clip) = samples.audio {
        result.insert(
            "audio".into(),
            json!({
                "start_seconds": clip.start.as_secs_f64(),
                "audio_url": format!("data:audio/wav;base64,{}", STANDARD.encode(clip.bytes)),
            }),
        );
    }
    Ok(Value::Object(result))
}

fn charge(samples: &ExtractedMedia, remaining: &mut usize) -> Result<(), Failure> {
    let bytes = samples
        .images
        .iter()
        .map(|i| i.bytes.len())
        .sum::<usize>()
        .saturating_add(samples.audio.as_ref().map_or(0, |clip| clip.bytes.len()));
    *remaining = remaining
        .checked_sub(bytes)
        .ok_or(Failure::Diagnostic("Video sample budget exhausted."))?;
    Ok(())
}

fn jpeg(bytes: &[u8]) -> String {
    format!("data:image/jpeg;base64,{}", STANDARD.encode(bytes))
}

fn note(text: &str) -> Value {
    json!({"type":"input_text","text":text})
}

async fn overview(
    processor: &dyn Processor,
    id: BlobId,
    remaining: &mut usize,
) -> Result<Vec<Value>, Failure> {
    let info = processor.inspect(id).await?;
    let size = info
        .video
        .ok_or(Failure::Diagnostic("No video track."))?
        .size;
    let scale = size.width.max(size.height).max(768);
    let fit = |d: u32| d.saturating_mul(768).checked_div(scale).unwrap_or(0).max(1);
    let duration = info.duration.as_secs_f64();
    let images = ImageSampling {
        fps: (12.0 / duration).min(2.0),
        crop: None,
        size: Some(ImageDimensions {
            width: fit(size.width),
            height: fit(size.height),
        }),
    };
    let samples = processor
        .extract(
            id,
            Extraction {
                start: Duration::ZERO,
                end: info.duration,
                output: MediaOutput::Images(images),
            },
        )
        .await?;
    charge(&samples, remaining)?;
    let mut parts = Vec::new();
    for frame in samples.images {
        parts.push(note(&format!("{:.3}s", frame.timestamp.as_secs_f64())));
        parts.push(json!({"type":"input_image","image_url":jpeg(&frame.bytes)}));
    }
    Ok(parts)
}

pub struct Prepared {
    pub videos: Videos,
    pub references: BTreeMap<String, Vec<String>>,
    pub calls: BTreeMap<String, Value>,
    pub overviews: BTreeMap<String, Overview>,
}

pub struct Overview {
    reference: Value,
    parts: usize,
    digest: String,
}

impl Prepared {
    async fn replay(
        &mut self,
        input: &mut Vec<Value>,
        processor: Option<&dyn Processor>,
    ) -> Result<(), OpenAiError> {
        if !input.iter().any(|item| is_call(item) || is_output(item)) {
            return Ok(());
        }
        self.videos.remaining = MAX_BYTES - NEW_READ_RESERVE;
        for mut item in core::mem::take(input).into_iter().rev() {
            if is_output(&item) {
                continue;
            }
            if is_call(&item) {
                let attached = item
                    .get("video_id")
                    .and_then(Value::as_str)
                    .is_some_and(|source| self.videos.sources.contains(source));
                if processor.is_none()
                    || item.get("execution").and_then(Value::as_str) != Some("client")
                    || (!attached && !item.get("fleet_result").is_some_and(Value::is_string))
                {
                    continue;
                }
                input.push(self.replay_call(&mut item, processor).await?);
            }
            input.push(item);
        }
        input.reverse();
        self.videos.remaining = self.videos.remaining.saturating_add(NEW_READ_RESERVE);
        Ok(())
    }

    async fn replay_call(
        &mut self,
        call: &mut Value,
        processor: Option<&dyn Processor>,
    ) -> Result<Value, OpenAiError> {
        let id = call["call_id"].as_str().ok_or_else(invalid)?;
        self.calls.insert(id.to_owned(), call.clone());
        let saved = call.as_object_mut().ok_or_else(invalid)?;
        let result = if let Some(result) = saved.remove("fleet_result") {
            result
        } else {
            let expected = saved.remove("fleet_digest").ok_or_else(invalid)?;
            let observed = self.videos.result(call, processor).await?;
            if expected == digest(&observed)? {
                observed
            } else {
                "Previous samples could not be reproduced. Inspect the video again.".into()
            }
        };
        Ok(output(call, result))
    }

    fn restore_overviews(&self, content: &mut Vec<Value>) -> Result<(), OpenAiError> {
        if self.overviews.is_empty() {
            return Ok(());
        }
        let mut input = core::mem::take(content).into_iter();
        while let Some(part) = input.next() {
            if let Some(overview) = part
                .get("text")
                .and_then(Value::as_str)
                .and_then(|text| self.overviews.get(text))
                && let Some(samples) = input.as_slice().get(..overview.parts)
                && digest(samples)? == overview.digest
            {
                input.by_ref().take(overview.parts).for_each(drop);
                content.push(overview.reference.clone());
            } else {
                content.push(part);
            }
        }
        Ok(())
    }
}

pub async fn resolve<B: Blobs + Sync>(
    request: &mut api::Request,
    blobs: &B,
    processor: Option<&dyn Processor>,
) -> Result<Prepared, OpenAiError>
where
    B::Error: Send + Sync,
{
    let astra = request.model == "gpt-6.3-astra" || request.model.starts_with("gpt-6.3-astra-");
    if !astra {
        for part in parts(&mut request.input) {
            if part["type"] == "input_audio" {
                *part = note("[Attachment available by reference only.]");
            }
        }
    }
    let references = inline::resolve(&mut request.input, blobs).await?;
    let mut prepared = Prepared {
        videos: Videos::new(),
        references,
        calls: BTreeMap::new(),
        overviews: BTreeMap::new(),
    };
    if astra && processor.is_some() {
        request.tools.push(api::Tool::VideoRead {
            r#type: "video_read",
            execution: "client",
        });
    }
    for item in &mut request.input {
        if item["type"] == "input_video_reference" {
            return Err(invalid_reference());
        }
        if item["type"] == "message"
            && let Some(content) = item.get_mut("content").and_then(Value::as_array_mut)
        {
            for part in core::mem::take(content) {
                if part.get("type").and_then(Value::as_str) != Some("input_video_reference") {
                    content.push(part);
                    continue;
                }
                let source = part
                    .get("video_id")
                    .and_then(Value::as_str)
                    .ok_or_else(invalid_reference)?;
                let id = fleet_kit::parse_blob_uri(source).ok_or_else(invalid_reference)?;
                let Some(processor) = processor else {
                    content.push(note("[Video processing unavailable.]"));
                    continue;
                };
                match blobs.get(id).await {
                    Ok(Some(info)) if info.media_type == "video/mp4" => {}
                    Ok(None) => {
                        content.push(note("[Video no longer available.]"));
                        continue;
                    }
                    Ok(Some(_)) => return Err(invalid_reference()),
                    Err(error) if error.kind() == BlobsErrorKind::NotFound => {
                        content.push(note("[Video no longer available.]"));
                        continue;
                    }
                    Err(error) => return Err(OpenAiError::blob(ModelsErrorKind::Other, id, error)),
                }
                prepared.videos.sources.insert(source.to_owned());
                if astra {
                    content.push(part);
                } else {
                    match overview(processor, id, &mut prepared.videos.remaining).await {
                        Ok(images) => {
                            let header = format!("Sampled video {source} (no audio):");
                            prepared.overviews.insert(
                                header.clone(),
                                Overview {
                                    reference: part,
                                    parts: images.len(),
                                    digest: digest(&images)?,
                                },
                            );
                            content.push(note(&header));
                            content.extend(images);
                        }
                        Err(Failure::Diagnostic(message)) => content.push(note(message)),
                        Err(Failure::Unavailable(_)) => {
                            content.push(note("[Video processing unavailable.]"));
                        }
                        Err(Failure::Provider(error)) => return Err(error),
                    }
                }
            }
        }
    }
    request.store &= prepared.videos.is_empty();
    prepared
        .replay(&mut request.input, processor.filter(|_| astra))
        .await?;
    Ok(prepared)
}

fn parts(items: &mut [Value]) -> impl Iterator<Item = &mut Value> {
    items
        .iter_mut()
        .filter_map(|item| item.get_mut("content")?.as_array_mut())
        .flatten()
}

pub fn retain(output: &mut Vec<Value>, prepared: &Prepared) -> Result<(), OpenAiError> {
    let videos = &prepared.videos;
    output.retain_mut(|item| {
        if is_call(item) {
            let Some(saved) = item["call_id"]
                .as_str()
                .and_then(|id| prepared.calls.get(id))
            else {
                return false;
            };
            item.clone_from(saved);
            return true;
        }
        !is_output(item)
    });
    for content in output
        .iter_mut()
        .filter_map(|item| item.get_mut("content")?.as_array_mut())
    {
        prepared.restore_overviews(content)?;
    }
    let mut missing = videos.sources.clone();
    for part in parts(output) {
        if part["type"] == "input_video_reference" {
            let source = part["video_id"].as_str().ok_or_else(invalid)?;
            if !videos.sources.contains(source) {
                return Err(invalid());
            }
            missing.remove(source);
        }
    }
    for source in missing {
        output.push(json!({
            "type": "message",
            "role": "user",
            "content": [{"type": "input_video_reference", "execution": "client", "video_id": source}],
        }));
    }
    Ok(())
}

const fn invalid_reference() -> OpenAiError {
    OpenAiError::new(
        ModelsErrorKind::InvalidCompaction,
        "invalid compacted video reference",
    )
}

const fn invalid() -> OpenAiError {
    OpenAiError::new(ModelsErrorKind::Other, "invalid video reference or read")
}
