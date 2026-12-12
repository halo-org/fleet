use crate::OpenAiError;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use fleet_core::{BlobId, ModelsErrorKind};
use fleet_kit::{Blobs, BlobsErrorKind};
use serde_json::{Value, json};
use std::collections::{BTreeMap, btree_map::Entry};

const MAX_IMAGES: usize = 1_500;
const MAX_IMAGE_BYTES: u64 = 10 * 1024 * 1024;
const MAX_REQUEST_BYTES: u64 = 40 * 1024 * 1024;

fn images(values: &mut [Value]) -> Vec<&mut Value> {
    fn visit<'a>(value: &'a mut Value, images: &mut Vec<&'a mut Value>) {
        if value.get("type").and_then(Value::as_str) == Some("input_image") {
            images.push(value);
            return;
        }
        match value {
            Value::Object(object) => {
                for value in object.values_mut() {
                    visit(value, images);
                }
            }
            Value::Array(values) => {
                for value in values {
                    visit(value, images);
                }
            }
            _ => {}
        }
    }
    let mut images = Vec::new();
    for value in values {
        visit(value, &mut images);
    }
    images
}

fn image_url(image: &mut Value) -> Result<&mut String, OpenAiError> {
    match image.get_mut("image_url") {
        Some(Value::String(url)) => Ok(url),
        _ => Err(invalid("image has no usable URL")),
    }
}

pub async fn resolve<B: Blobs + Sync>(
    values: &mut [Value],
    blobs: &B,
) -> Result<BTreeMap<String, String>, OpenAiError>
where
    B::Error: Send + Sync,
{
    let mut images = images(values);
    let mut omitted = images.len();
    let mut remaining = MAX_REQUEST_BYTES;
    let mut loaded = BTreeMap::new();
    for (index, image) in images.iter_mut().enumerate().rev().take(MAX_IMAGES) {
        if remaining == 0 {
            break;
        }
        let url = image_url(image)?;
        let (size, data) = match loaded.entry(url.clone()) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let Some(blob) = load(blobs, url, remaining).await? else {
                    break;
                };
                entry.insert(blob)
            }
        };
        let Some(rest) = remaining.checked_sub(*size) else {
            break;
        };
        remaining = rest;
        url.clone_from(data);
        omitted = index;
    }
    for image in images.into_iter().take(omitted) {
        *image = json!({
            "type": "input_text",
            "text": "[Image omitted to fit the request.]",
        });
    }
    Ok(loaded
        .into_iter()
        .map(|(reference, (_, data))| (data, reference))
        .collect())
}

async fn load<B: Blobs + Sync>(
    blobs: &B,
    url: &str,
    remaining: u64,
) -> Result<Option<(u64, String)>, OpenAiError>
where
    B::Error: Send + Sync,
{
    let id = url
        .strip_prefix("fleet-blob:")
        .and_then(|id| id.parse::<u128>().ok())
        .ok_or_else(|| invalid("image has no durable blob reference"))?;
    let info = blobs
        .get(id.into())
        .await
        .map_err(|error| blob_error(id.into(), error))?
        .ok_or_else(|| blob_error(id.into(), BlobsErrorKind::NotFound))?;
    if info.image.is_none()
        || !matches!(
            info.media_type.as_str(),
            "image/png" | "image/jpeg" | "image/gif" | "image/webp"
        )
    {
        return Err(invalid("blob is not a supported image"));
    }
    if info.size > MAX_IMAGE_BYTES {
        return Err(invalid("image input exceeds request limits"));
    }
    if info.size > remaining {
        return Ok(None);
    }
    let bytes = blobs
        .read(id.into(), MAX_IMAGE_BYTES)
        .await
        .map_err(|error| blob_error(id.into(), error))?;
    if u64::try_from(bytes.len()).ok() != Some(info.size) {
        return Err(invalid("image blob size changed"));
    }
    let data = format!("data:{};base64,{}", info.media_type, STANDARD.encode(bytes));
    Ok(Some((info.size, data)))
}

pub fn retain(
    values: &mut [Value],
    references: &BTreeMap<String, String>,
    continuation: bool,
) -> Result<(), OpenAiError> {
    for image in images(values) {
        let url = image_url(image)?;
        let reference = references.get(url).ok_or_else(|| {
            OpenAiError::new(
                if continuation {
                    ModelsErrorKind::InvalidContinuation
                } else {
                    ModelsErrorKind::Other
                },
                "compaction retained an image without a durable blob reference",
            )
        })?;
        url.clone_from(reference);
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
mod tests {
    use super::*;
    use fleet_core::Error as _;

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
    fn blob_errors_preserve_the_source() {
        use core::error::Error as _;

        let error = blob_error(1.into(), BlobsErrorKind::NotFound);
        let source = error.source().unwrap();

        assert_eq!(error.kind(), ModelsErrorKind::Other);
        assert_eq!(error.to_string(), "could not load image 1");
        assert_eq!(source.to_string(), "blob not found");
    }

    #[test]
    fn only_the_newest_images_are_loaded() {
        let image = include_bytes!("../../../fleet-store/tests/fixtures/image.png");
        let blobs = fleet_store::Store::memory().unwrap();
        let output = vec![
            json!({
                "type": "input_image",
                "image_url": "fleet-blob:2",
            });
            1_500
        ];
        let mut input = [
            json!({
                "type": "message",
                "role": "user",
                "content": [{
                    "type": "input_text",
                    "text": "Image reference: 1",
                }, {
                    "type": "input_image",
                    "image_url": "fleet-blob:1",
                }],
            }),
            json!({
                "type": "function_call_output",
                "call_id": "screenshots",
                "output": output,
            }),
        ];

        futures_executor::block_on(async {
            blobs.put(2.into(), "image/png", image).await.unwrap();
            resolve(&mut input, &blobs).await.unwrap();
        });

        assert_eq!(input[0]["content"][0]["text"], "Image reference: 1");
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
        let mut input = vec![
            json!({
                "type": "input_image",
                "image_url": "fleet-blob:1",
            });
            14
        ];

        futures_executor::block_on(async {
            blobs.put(1.into(), "image/png", &image).await.unwrap();
            resolve(&mut input, &blobs).await.unwrap();
        });

        assert_eq!(input[0]["type"], "input_text");
        for part in &input[1..] {
            assert_eq!(part["type"], "input_image");
        }
    }
}
