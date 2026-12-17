//! Hosted reads. Fleet references outlive the provider's uploaded copies.

use super::{
    api,
    client::{Client, RequestScope},
};
use crate::{Credentials, Http, OpenAiError};
use fleet_core::{Error as _, ModelProviderToolCall, ModelsErrorKind};
use fleet_kit::{Blobs, BlobsErrorKind};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// Remote file ID to original blob URI for this request.
pub type Files = BTreeMap<String, String>;

pub fn name(item: &Value) -> Option<&'static str> {
    match item.get("type")?.as_str()? {
        "video_read_call"
        | "video_metadata_call"
        | "video_read_call_output"
        | "video_metadata_call_output" => Some("video_read"),
        _ => None,
    }
}

pub fn record(
    id: String,
    mut item: Value,
    files: &Files,
) -> Result<ModelProviderToolCall, OpenAiError> {
    if item.get("execution").and_then(Value::as_str) != Some("server")
        || item
            .get("status")
            .is_some_and(|status| status != "completed")
    {
        return Err(OpenAiError::new(
            ModelsErrorKind::Other,
            "expected a completed hosted video read",
        ));
    }
    preserve(&mut item, files);
    Ok(ModelProviderToolCall {
        call_id: id.into(),
        name: "video_read".into(),
        content: None,
        payload: item.to_string(),
    })
}

fn preserve(item: &mut Value, files: &Files) {
    if let Some(uri) = item
        .get("file_id")
        .and_then(Value::as_str)
        .and_then(|file| files.get(file))
    {
        item["fleet_source"] = uri.clone().into();
    }
    if item["type"] == "video_read_call_output" && !item["output"].is_string() {
        item["output"] =
            "Previous video samples not retained. Read the video again if needed.".into();
    }
}

fn parts(input: &mut [Value]) -> impl DoubleEndedIterator<Item = &mut Value> {
    input
        .iter_mut()
        .flat_map(|item| {
            if item["type"] == "message" {
                item.get_mut("content")
                    .and_then(Value::as_array_mut)
                    .map(Vec::as_mut_slice)
                    .unwrap_or_default()
            } else {
                core::slice::from_mut(item)
            }
        })
        .filter(|part| {
            matches!(
                part["type"].as_str(),
                Some("input_audio" | "input_video_reference")
            )
        })
}

pub async fn resolve<H, C, B>(
    request: &mut api::Request,
    client: &Client<H, C>,
    blobs: &B,
    scope: RequestScope,
) -> Result<Files, OpenAiError>
where
    H: Http + Sync,
    C: Credentials + Sync,
    B: Blobs + Sync,
    B::Error: Send + Sync,
{
    let native = request.model == "gpt-6.3-astra" || request.model.starts_with("gpt-6.3-astra-");
    let previous: BTreeMap<_, _> = request
        .input
        .iter()
        .filter(|item| name(item).is_some())
        .filter_map(|item| {
            Some((
                item["fleet_source"].as_str()?.to_owned(),
                item["file_id"].as_str()?.to_owned(),
            ))
        })
        .collect();
    let mut files = BTreeMap::new();
    let mut remaining = 40 * 1024 * 1024;
    for part in parts(&mut request.input).rev() {
        if !native {
            *part = note("[Attachment available by reference only.]");
            continue;
        }
        if part["type"] == "input_audio" {
            continue;
        }
        let source = part["file_id"].as_str().ok_or_else(invalid)?;
        if let Some(file) = files.get(source) {
            part["file_id"] = Value::String(String::clone(file));
            continue;
        }
        let id = fleet_kit::parse_blob_uri(source).ok_or_else(invalid)?;
        let info = match blobs.get(id).await {
            Ok(info) => info,
            Err(error) if error.kind() == BlobsErrorKind::NotFound => None,
            Err(error) => return Err(OpenAiError::blob(ModelsErrorKind::Other, id, error)),
        };
        let Some(info) = info else {
            *part = note("[Video no longer available.]");
            continue;
        };
        if info.media_type != "video/mp4" {
            return Err(invalid());
        }
        if info.size > remaining {
            *part = note("[Video omitted to fit the request.]");
            continue;
        }
        let cached = client
            .cached_file(id)
            .or_else(|| previous.get(source).cloned());
        let file = if let Some(file) = cached
            && client.available(&file, scope).await?
        {
            file
        } else {
            let bytes = match blobs.read(id, remaining).await {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == BlobsErrorKind::NotFound => {
                    *part = note("[Video no longer available.]");
                    continue;
                }
                Err(error) => return Err(OpenAiError::blob(ModelsErrorKind::Other, id, error)),
            };
            let Some(file) = client.upload_video(id, &bytes, scope).await? else {
                *part = note(
                    "[This service does not accept video uploads. Available by reference only.]",
                );
                continue;
            };
            file
        };
        remaining = remaining.saturating_sub(info.size);
        files.insert(source.to_owned(), file.clone());
        part["file_id"] = file.into();
    }
    if !files.is_empty() || (native && scope.continuation) {
        request.tools.push(api::Tool::VideoRead {
            r#type: "video_read",
            execution: "server",
        });
    }
    replay(&mut request.input, &files);
    Ok(files.into_iter().map(|(uri, file)| (file, uri)).collect())
}

fn replay(input: &mut Vec<Value>, files: &BTreeMap<String, String>) {
    let mut calls = BTreeSet::new();
    input.retain_mut(|item| {
        if name(item).is_none() {
            return true;
        }
        let Some(call) = item["call_id"].as_str().map(str::to_owned) else {
            return false;
        };
        if item.get("file_id").is_none() {
            return calls.remove(&call);
        }
        let Some(source) = item.as_object_mut().and_then(|o| o.remove("fleet_source")) else {
            return false;
        };
        let Some(file) = source.as_str().and_then(|uri| files.get(uri)) else {
            return false;
        };
        item["file_id"] = file.clone().into();
        calls.insert(call)
    });
}

pub fn retain(output: &mut [Value], files: &Files, continuation: bool) -> Result<(), OpenAiError> {
    for part in parts(output) {
        if part["type"] == "input_video_reference" {
            let uri = part["file_id"]
                .as_str()
                .and_then(|file| files.get(file))
                .ok_or_else(|| {
                    OpenAiError::new(
                        if continuation {
                            ModelsErrorKind::InvalidContinuation
                        } else {
                            ModelsErrorKind::Other
                        },
                        "compaction retained a video without a durable blob reference",
                    )
                })?;
            part["file_id"] = uri.clone().into();
        }
    }
    for item in output.iter_mut().filter(|item| name(item).is_some()) {
        preserve(item, files);
    }
    Ok(())
}

fn note(text: &str) -> Value {
    json!({"type":"input_text", "text":text})
}

const fn invalid() -> OpenAiError {
    OpenAiError::new(
        ModelsErrorKind::InvalidCompaction,
        "video has no durable blob reference",
    )
}
