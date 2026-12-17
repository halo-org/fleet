use crate::{
    BlobId, BlobsErrorKind, Config, ContentBlock, Error, Tool, ToolOutput, WorkspaceBinding, blobs,
    types,
};
use serde::Deserialize;
use serde_json::json;

const BLOB_LIMIT: u64 = 40 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Read {
    path: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Write {
    path: String,
    content: Option<String>,
    blob: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EditFile {
    path: String,
    edits: Vec<Edit>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Edit {
    old: String,
    new: String,
}

pub fn metadata() -> [Tool; 3] {
    [
        crate::metadata(
            "read",
            "Read",
            "Reads text, images, WAV, MP3, M4A and MP4 from a workspace path or Fleet blob URI. Media is returned as an attachment. If only a reference is available, use the blob argument of Write to copy it into the workspace for processing. Use Bash to read sections of larger text files.",
            &json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "minLength": 1,
                        "description": "File path or fleet://blob/<decimal> URI. Relative paths start in the workspace directory.",
                    },
                },
                "required": ["path"],
                "additionalProperties": false,
            }),
        ),
        crate::metadata(
            "write",
            "Write",
            "Creates or completely replaces a file in the workspace with UTF-8 content or a blob's bytes. Creates missing parent directories.",
            &json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "minLength": 1,
                        "description": "File path. Relative paths start in the workspace directory.",
                    },
                    "content": {
                        "type": "string",
                        "description": "Complete file contents.",
                    },
                    "blob": {
                        "type": "string",
                        "description": "A fleet://blob/<decimal> URI to write instead of content.",
                    },
                },
                "required": ["path"],
                "additionalProperties": false,
            }),
        ),
        crate::metadata(
            "edit",
            "Edit",
            "Applies exact text replacements in order to one UTF-8 file. Each old text must occur exactly once at that step. The file is unchanged if any replacement fails.",
            &json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "minLength": 1,
                        "description": "File path. Relative paths start in the workspace directory.",
                    },
                    "edits": {
                        "type": "array",
                        "minItems": 1,
                        "items": {
                            "type": "object",
                            "properties": {
                                "old": {
                                    "type": "string",
                                    "minLength": 1,
                                },
                                "new": {
                                    "type": "string",
                                },
                            },
                            "required": ["old", "new"],
                            "additionalProperties": false,
                        },
                    },
                },
                "required": ["path", "edits"],
                "additionalProperties": false,
            }),
        ),
    ]
}

pub async fn read(config: &Config, input: &str) -> Result<ToolOutput, Error> {
    let Read { path } = serde_json::from_str(input)?;
    validate_path(&path)?;
    let limit = config.read_limit.unwrap_or(65_536);
    let bytes = if path.starts_with("fleet://") {
        let id = blob_id(&path)?;
        let info = blobs::get(id)
            .await
            .map_err(|error| blob_error(&path, error))?
            .ok_or_else(|| unavailable(&path))?;
        if info.image.is_some() || fleet_kit::is_audio_video(&info.media_type) {
            return Ok(attachment(&path, id, info, None));
        }
        if info.size > limit {
            return Err(Error::Input("The blob exceeds the text read limit.".into()));
        }
        blobs::read(id, limit)
            .await
            .map_err(|error| blob_error(&path, error))?
    } else {
        let workspace = crate::open_workspace().await?;
        let bytes =
            crate::workspace_access::read(workspace, path.clone(), limit.max(BLOB_LIMIT)).await?;
        if let Some(media_type) = image_type(&bytes).or_else(|| fleet_kit::audio_video_type(&bytes))
        {
            let (id, info) = blobs::put(media_type.into(), bytes).await?;
            let name = info
                .image
                .is_none()
                .then(|| path.rsplit('/').next().unwrap_or_default().to_owned());
            return Ok(attachment(&path, id, info, name));
        }
        bytes
    };
    if u64::try_from(bytes.len()).map_or(true, |length| length > limit) {
        return Err(Error::Input(
            "The file exceeds the read limit. Use Bash to read sections of larger files.".into(),
        ));
    }
    let text = String::from_utf8(bytes)
        .map_err(|_| Error::Input("The file is not valid UTF-8.".into()))?;
    Ok(crate::success_output(text))
}

fn attachment(
    path: &str,
    id: BlobId,
    info: blobs::BlobMetadata,
    name: Option<String>,
) -> ToolOutput {
    let media_type = info.media_type;
    let description = info.image.map_or_else(
        || format!("{path}: {media_type}."),
        |image| {
            format!(
                "{path}: {media_type} image, {}x{} pixels.",
                image.width, image.height
            )
        },
    );
    ToolOutput {
        content: vec![
            ContentBlock::Text(description),
            ContentBlock::Attachment(types::Attachment {
                blob_id: id,
                media_type,
                name,
            }),
        ],
        structured_content: None,
        is_error: false,
    }
}

pub async fn write(
    workspace: WorkspaceBinding,
    is_retry: bool,
    input: &str,
) -> Result<ToolOutput, Error> {
    let input: Write = serde_json::from_str(input)?;
    validate_path(&input.path)?;
    if is_retry {
        return Ok(unsafe_retry());
    }
    let content = match (input.content, input.blob) {
        (Some(content), None) => content.into_bytes(),
        (None, Some(reference)) => blobs::read(blob_id(&reference)?, BLOB_LIMIT)
            .await
            .map_err(|error| blob_error(&reference, error))?,
        _ => return Err(Error::Input("Supply either content or blob.".into())),
    };
    let length = content.len();
    crate::workspace_access::write(
        workspace,
        types::WorkspaceWrite {
            path: input.path.clone(),
            content,
            expected: None,
            create_parents: true,
        },
    )
    .await?;
    Ok(crate::success_output(format!(
        "Wrote {length} bytes to {}.",
        input.path
    )))
}

pub async fn edit(
    config: &Config,
    workspace: WorkspaceBinding,
    is_retry: bool,
    input: &str,
) -> Result<ToolOutput, Error> {
    let input: EditFile = serde_json::from_str(input)?;
    validate_path(&input.path)?;
    if is_retry {
        return Ok(unsafe_retry());
    }
    let original = crate::workspace_access::read(
        workspace.clone(),
        input.path.clone(),
        config.read_limit.unwrap_or(65_536),
    )
    .await?;
    let text = core::str::from_utf8(&original)
        .map_err(|_| Error::Input("The file is not valid UTF-8.".into()))?;
    let updated = apply_edits(text, &input.edits)?;
    crate::workspace_access::write(
        workspace,
        types::WorkspaceWrite {
            path: input.path.clone(),
            content: updated.into_bytes(),
            expected: Some(original),
            create_parents: false,
        },
    )
    .await?;
    Ok(crate::success_output(format!("Edited {}.", input.path)))
}

fn image_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        Some("image/webp")
    } else {
        None
    }
}

fn unavailable(reference: &str) -> Error {
    Error::Input(format!("Blob {reference} is not available to this agent."))
}

fn blob_error(reference: &str, error: crate::BlobsError) -> Error {
    match error.kind {
        BlobsErrorKind::NotFound | BlobsErrorKind::Denied => unavailable(reference),
        BlobsErrorKind::TooLarge => Error::Input(format!(
            "Blob {reference} exceeds the {BLOB_LIMIT}-byte limit."
        )),
        _ => Error::Blobs(error),
    }
}

fn blob_id(reference: &str) -> Result<BlobId, Error> {
    let id = fleet_kit::parse_blob_uri(reference).ok_or_else(|| {
        Error::Input(format!(
            "Blob reference {reference} must be a fleet://blob/<decimal> URI."
        ))
    })?;
    let id = u128::from(id);
    Ok(BlobId {
        high: u64::try_from(id >> 64).expect("high bits fit in u64"),
        low: u64::try_from(id & u128::from(u64::MAX)).expect("low bits fit in u64"),
    })
}

fn apply_edits(original: &str, edits: &[Edit]) -> Result<String, Error> {
    if edits.is_empty() {
        return Err(Error::Input("At least one edit is required.".into()));
    }
    let mut updated = original.to_owned();
    for (index, edit) in edits.iter().enumerate() {
        let number = index.checked_add(1).expect("edit number fits in usize");
        if edit.old.is_empty() || edit.old == edit.new {
            return Err(Error::Input(format!(
                "Edit {number} needs nonempty old text and different new text."
            )));
        }
        let Some(start) = updated.find(&edit.old) else {
            return Err(Error::Input(format!(
                "Edit {number} did not match. The file was not changed."
            )));
        };
        if updated.rfind(&edit.old) != Some(start) {
            return Err(Error::Input(format!(
                "Edit {number} matched more than once. The file was not changed."
            )));
        }
        let end = start
            .checked_add(edit.old.len())
            .expect("match is within the file");
        updated.replace_range(start..end, &edit.new);
    }
    Ok(updated)
}

pub fn validate_path(path: &str) -> Result<(), Error> {
    if path.is_empty() || path.contains('\0') {
        return Err(Error::Input(
            "Paths must not be empty or contain null bytes.".into(),
        ));
    }
    Ok(())
}

fn unsafe_retry() -> ToolOutput {
    crate::error_output("The file may have already changed. Read it before trying again.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_path_accepts_absolute_and_parent_paths() {
        for path in ["../file", "dir/../file", "/file", "C:\\project\\file"] {
            validate_path(path).unwrap();
        }
    }

    #[test]
    fn image_type_detects_supported_signatures() {
        for (bytes, media_type) in [
            (b"\x89PNG\r\n\x1a\n".as_slice(), Some("image/png")),
            (b"\xff\xd8\xff\xe0", Some("image/jpeg")),
            (b"GIF89a", Some("image/gif")),
            (b"RIFF\0\0\0\0WEBP", Some("image/webp")),
            (b"RIFF\0\0\0\0WAVE", None),
            (b"<svg></svg>", None),
        ] {
            assert_eq!(image_type(bytes), media_type);
        }
    }

    #[test]
    fn apply_edits_uses_previous_replacements() {
        let edits = [
            Edit {
                old: "hello".into(),
                new: "héllo".into(),
            },
            Edit {
                old: "héllo world".into(),
                new: "done".into(),
            },
        ];

        let text = apply_edits("hello world", &edits).unwrap();

        assert_eq!(text, "done");
    }

    #[test]
    fn apply_edits_rejects_missing_and_ambiguous_matches() {
        for original in ["missing", "aa aa", "aaa"] {
            let edits = [Edit {
                old: "aa".into(),
                new: "b".into(),
            }];

            let error = apply_edits(original, &edits).unwrap_err();

            assert!(matches!(error, Error::Input(_)));
        }
    }
}
