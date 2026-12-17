use crate::OpenAiError;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use fleet_core::{BlobId, Error as _, ModelsErrorKind};
use fleet_kit::{Blobs, BlobsErrorKind};
use serde_json::{Value, json};
use std::collections::{BTreeMap, btree_map::Entry};

const MAX_PARTS: usize = 1_500;
const MAX_IMAGE_BYTES: u64 = 10 * 1024 * 1024;
const MAX_AUDIO_URL_BYTES: u64 = 50 * 1024 * 1024;
const MAX_REQUEST_BYTES: u64 = 40 * 1024 * 1024;

pub fn label(uri: &str) -> String {
    format!("Image reference: {uri} (Markdown: ![alt](URI) or [link](URI))")
}

/// Only explicit input parts carry media. Provider tool payloads and text are not attachments.
fn parts(values: &mut [Value]) -> Vec<(Option<&str>, &mut Value)> {
    let mut attachments = Vec::new();
    for item in values {
        let field = match item.get("type").and_then(Value::as_str) {
            Some("input_image" | "input_audio") => {
                attachments.push((None, item));
                continue;
            }
            Some("message") => "content",
            Some("function_call_output") => "output",
            _ => continue,
        };
        let Some(parts) = item.get_mut(field).and_then(Value::as_array_mut) else {
            continue;
        };
        let mut previous = None;
        for part in parts {
            if matches!(
                part.get("type").and_then(Value::as_str),
                Some("input_image" | "input_audio")
            ) {
                attachments.push((previous.take(), part));
            } else {
                previous = part.get("text").and_then(Value::as_str);
            }
        }
    }
    attachments
}

fn url(part: &mut Value) -> Result<&mut String, OpenAiError> {
    let field = if part["type"] == "input_audio" {
        "audio_url"
    } else {
        "image_url"
    };
    match part.get_mut(field) {
        Some(Value::String(url)) => Ok(url),
        _ => Err(invalid("attachment has no usable URL")),
    }
}

pub async fn resolve<B: Blobs + Sync>(
    values: &mut [Value],
    blobs: &B,
) -> Result<BTreeMap<String, Vec<String>>, OpenAiError>
where
    B::Error: Send + Sync,
{
    let mut attachments = parts(values);
    let mut omitted = attachments.len();
    let mut remaining = MAX_REQUEST_BYTES;
    let mut loaded = BTreeMap::new();
    for (index, (_, part)) in attachments.iter_mut().enumerate().rev().take(MAX_PARTS) {
        if remaining == 0 {
            break;
        }
        let audio = part["type"] == "input_audio";
        let url = url(part)?;
        let (size, data) = match loaded.entry((url.clone(), audio)) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => match load(blobs, url, remaining, audio).await? {
                Inline::Loaded(size, data) => entry.insert((size, data)),
                Inline::OverBudget => break,
                Inline::Missing => {
                    let kind = if audio { "Audio" } else { "Image" };
                    **part = json!({
                        "type": "input_text",
                        "text": format!("[{kind} no longer available.]"),
                    });
                    omitted = index;
                    continue;
                }
            },
        };
        let Some(rest) = remaining.checked_sub(*size) else {
            break;
        };
        remaining = rest;
        url.clone_from(data);
        omitted = index;
    }
    for (_, part) in attachments.into_iter().take(omitted) {
        let kind = if part["type"] == "input_audio" {
            "Audio"
        } else {
            "Image"
        };
        *part = json!({
            "type": "input_text",
            "text": format!("[{kind} omitted to fit the request.]"),
        });
    }
    let mut references = BTreeMap::new();
    for ((reference, _), (_, data)) in loaded {
        references
            .entry(data)
            .or_insert_with(Vec::new)
            .push(reference);
    }
    Ok(references)
}

enum Inline {
    Loaded(u64, String),
    Missing,
    OverBudget,
}

async fn load<B: Blobs + Sync>(
    blobs: &B,
    url: &str,
    remaining: u64,
    audio: bool,
) -> Result<Inline, OpenAiError>
where
    B::Error: Send + Sync,
{
    let id = fleet_kit::parse_blob_uri(url).ok_or_else(|| {
        OpenAiError::new(
            ModelsErrorKind::InvalidCompaction,
            "attachment has no durable blob reference",
        )
    })?;
    let info = match blobs.get(id).await {
        Ok(Some(info)) => info,
        Ok(None) => return Ok(Inline::Missing),
        Err(error) if error.kind() == BlobsErrorKind::NotFound => return Ok(Inline::Missing),
        Err(error) => return Err(blob_error(id, error)),
    };
    let valid = if audio {
        matches!(
            info.media_type.as_str(),
            "audio/mp4" | "audio/mpeg" | "audio/wav"
        )
    } else {
        info.image.is_some()
            && info.size <= MAX_IMAGE_BYTES
            && matches!(
                info.media_type.as_str(),
                "image/png" | "image/jpeg" | "image/gif" | "image/webp"
            )
    };
    if !valid {
        return Err(invalid("unsupported attachment type or size"));
    }
    if info.size > remaining
        || (audio
            && info.size.div_ceil(3).saturating_mul(4).saturating_add(32) > MAX_AUDIO_URL_BYTES)
    {
        return Ok(Inline::OverBudget);
    }
    let bytes = match blobs.read(id, remaining).await {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == BlobsErrorKind::NotFound => return Ok(Inline::Missing),
        Err(error) => return Err(blob_error(id, error)),
    };
    if u64::try_from(bytes.len()).ok() != Some(info.size) {
        return Err(invalid("attachment size changed"));
    }
    let data = format!("data:{};base64,{}", info.media_type, STANDARD.encode(bytes));
    Ok(Inline::Loaded(info.size, data))
}

pub fn retain(
    values: &mut [Value],
    references: &BTreeMap<String, Vec<String>>,
    continuation: bool,
) -> Result<(), OpenAiError> {
    for (previous, part) in parts(values) {
        let url = url(part)?;
        let candidates = references.get(url).ok_or_else(|| {
            OpenAiError::new(
                if continuation {
                    ModelsErrorKind::InvalidContinuation
                } else {
                    ModelsErrorKind::Other
                },
                "compaction retained an attachment without a durable blob reference",
            )
        })?;
        // Different owners can send identical bytes. Never substitute another owner's ID.
        if let [reference] = candidates.as_slice() {
            url.clone_from(reference);
        } else if let Some(reference) = candidates
            .iter()
            .find(|uri| previous.is_some_and(|text| text == label(uri)))
        {
            url.clone_from(reference);
        } else {
            *part =
                json!({"type": "input_text", "text": "[Attachment omitted: ambiguous reference.]"});
        }
    }
    Ok(())
}

const fn invalid(message: &'static str) -> OpenAiError {
    OpenAiError::new(ModelsErrorKind::Other, message)
}

fn blob_error(
    id: BlobId,
    error: impl fleet_core::Error<BlobsErrorKind> + Send + Sync + 'static,
) -> OpenAiError {
    OpenAiError::blob(ModelsErrorKind::Other, id, error)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub(in crate::openai) fn upload(store: &fleet_store::Store, bytes: &[u8]) -> BlobId {
        futures_executor::block_on(async {
            store
                .create_upload(1, "image/png", bytes.len() as u64)
                .await
                .unwrap();
            for chunk in bytes.chunks(1024 * 1024) {
                let offset = store.upload(1).await.unwrap().offset;
                store.append_upload(1, offset, chunk).await.unwrap();
            }
            store.complete_upload(1).await.unwrap()
        })
    }

    #[test]
    fn compaction_rejects_unresolved_images_and_requests_full_replay_when_possible() {
        for (continuation, expected) in [
            (true, ModelsErrorKind::InvalidContinuation),
            (false, ModelsErrorKind::Other),
        ] {
            let mut output = [json!({
                "type": "input_image",
                "image_url": "data:image/png;base64,unknown",
            })];
            let error = retain(&mut output, &BTreeMap::new(), continuation).unwrap_err();

            assert_eq!(error.kind(), expected);
        }
        let mut output = [json!({
            "type": "input_image",
            "file_id": "ephemeral",
        })];
        let error = retain(&mut output, &BTreeMap::new(), false).unwrap_err();

        assert_eq!(error.kind(), ModelsErrorKind::Other);
    }

    #[test]
    fn legacy_compacted_images_request_replay_but_text_never_loads_pixels() {
        let mut input = [json!({
            "type": "input_text",
            "text": "![plot](fleet://blob/1)",
        })];
        let before = input.clone();
        let mut legacy = [json!({
            "type": "input_image",
            "image_url": "fleet-blob:1",
        })];
        futures_executor::block_on(async {
            resolve(&mut input, &fleet_kit::NoBlobs).await.unwrap();
            let error = resolve(&mut legacy, &fleet_kit::NoBlobs).await.unwrap_err();
            assert_eq!(error.kind(), ModelsErrorKind::InvalidCompaction);
        });
        assert_eq!(input, before);
    }

    #[test]
    fn compaction_keeps_distinct_references_to_identical_bytes() {
        let refs = BTreeMap::from([(
            "data".into(),
            vec!["fleet://blob/1".into(), "fleet://blob/2".into()],
        )]);
        let mut output = [json!({
            "type": "message",
            "content": [
                {"type": "input_text", "text": label("fleet://blob/2")},
                {"type": "input_image", "image_url": "data"},
                {"type": "input_image", "image_url": "data"},
            ],
        })];
        retain(&mut output, &refs, false).unwrap();
        assert_eq!(output[0]["content"][1]["image_url"], "fleet://blob/2");
        assert_eq!(output[0]["content"][2]["type"], "input_text");
    }

    #[test]
    fn blob_errors_preserve_the_source() {
        use core::error::Error as _;

        let error = blob_error(1.into(), BlobsErrorKind::NotFound);
        let source = error.source().unwrap();

        assert_eq!(error.kind(), ModelsErrorKind::Other);
        assert_eq!(error.to_string(), "could not load attachment 1");
        assert_eq!(source.to_string(), "blob not found");
    }

    #[test]
    fn only_the_newest_images_are_loaded() {
        let image = include_bytes!("../../../fleet-store/tests/fixtures/image.png");
        let blobs = fleet_store::Store::memory().unwrap();
        let uri = fleet_kit::blob_uri(upload(&blobs, image));
        let output = vec![
            json!({
                "type": "input_image",
                "image_url": uri,
            });
            1_500
        ];
        let mut input = [
            json!({
                "type": "message",
                "role": "user",
                "content": [{
                    "type": "input_text",
                    "text": "Image reference: fleet://blob/1",
                }, {
                    "type": "input_image",
                    "image_url": "fleet://blob/1",
                }],
            }),
            json!({
                "type": "function_call_output",
                "call_id": "screenshots",
                "output": output,
            }),
        ];

        futures_executor::block_on(async {
            resolve(&mut input, &blobs).await.unwrap();
        });

        assert_eq!(
            input[0]["content"][0]["text"],
            "Image reference: fleet://blob/1"
        );
        assert_eq!(
            input[0]["content"][1],
            json!({
                "type": "input_text",
                "text": "[Image omitted to fit the request.]",
            })
        );
        let data = format!("data:image/png;base64,{}", STANDARD.encode(image));
        let output = input[1]["output"].as_array().unwrap();
        assert_eq!(output.len(), 1_500);
        for part in output {
            assert_eq!(part["image_url"], data);
        }
    }

    #[test]
    fn repeated_images_count_towards_the_byte_limit() {
        let mut image = include_bytes!("../../../fleet-store/tests/fixtures/image.png").to_vec();
        image.resize(3 * 1024 * 1024, 0);
        let blobs = fleet_store::Store::memory().unwrap();
        let uri = fleet_kit::blob_uri(upload(&blobs, &image));
        let mut input = vec![
            json!({
                "type": "input_image",
                "image_url": uri,
            });
            14
        ];

        futures_executor::block_on(async {
            resolve(&mut input, &blobs).await.unwrap();
        });

        assert_eq!(input[0]["type"], "input_text");
        for part in &input[1..] {
            assert_eq!(part["type"], "input_image");
        }
    }
}
