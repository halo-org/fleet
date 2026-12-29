use super::{Service, api};
use crate::{OpenAiError, ToolNames};
use fleet_core::{
    ContentBlock, ModelContinuation, ModelInput, ModelOutput, ModelProvenance,
    ModelProviderToolCall, ModelsErrorKind, ToolResult,
};
use serde::Deserialize as _;
use serde_json::{Value, json};
use std::collections::BTreeSet;

#[derive(Clone, Copy)]
pub enum Recordings {
    ByReference,
    Audio,
    AudioAndVideo,
}

#[derive(Clone, Copy)]
pub struct Format {
    pub service: Service,
    pub recordings: Recordings,
    pub persistent: bool,
}

pub fn encode(
    format: Format,
    mut prompt: Option<&str>,
    continuation: Option<&ModelContinuation>,
    input: &[ModelInput],
    provenance: &ModelProvenance,
    names: &ToolNames,
) -> Result<Vec<Value>, OpenAiError> {
    let Format {
        service,
        recordings,
        persistent,
    } = format;
    let mut items = Vec::new();
    let mut detached = BTreeSet::new();
    let mut pending = BTreeSet::new();
    let mut compacted = false;

    let mut prompt_index = 0;
    for input in input {
        match input {
            ModelInput::User(_, content) => items.push(encode_user(content, recordings)),
            ModelInput::Assistant(source, output) => {
                let output = encode_output(output, source == provenance, persistent, names)?;
                track_calls(&mut pending, &output);
                items.extend(output);
            }
            ModelInput::ToolResult(result) if detached.contains(&result.call_id) => {
                items.push(encode_late_result(result, recordings));
            }
            ModelInput::ToolCallDetached(result) | ModelInput::ToolResult(result) => {
                if matches!(input, ModelInput::ToolCallDetached(_)) {
                    detached.insert(&result.call_id);
                }
                let matched = pending.remove(result.call_id.as_ref());
                if compacted && continuation.is_none() && !matched {
                    items.push(encode_compacted_result(result, recordings));
                } else {
                    encode_result(&mut items, result, recordings);
                }
            }
            ModelInput::TurnEnd(_) => {}
            ModelInput::Compaction(source, compaction) => {
                compacted = true;
                if let Some(redacted) = &compaction.redacted_content {
                    let state = (source == provenance)
                        .then(|| serde_json::from_str::<api::Compaction>(redacted).ok())
                        .flatten()
                        .filter(|state| {
                            state.version == 1
                                && !state.output.is_empty()
                                && (!state.persistent || persistent)
                        })
                        .ok_or_else(|| {
                            OpenAiError::new(
                                ModelsErrorKind::InvalidCompaction,
                                "compaction is incompatible with this model",
                            )
                        })?;
                    if let Some(retained) = state.retained_prompt {
                        if prompt != Some(retained.as_str()) {
                            return Err(OpenAiError::new(
                                ModelsErrorKind::InvalidCompaction,
                                "compaction retained a different developer prompt",
                            ));
                        }
                        prompt = None;
                    }
                    track_calls(&mut pending, &state.output);
                    items.extend(state.output);
                    prompt_index = items.len();
                } else if let Some(content) = &compaction.content {
                    items.push(json!({
                        "type": "message",
                        "role": "user",
                        "content": content,
                    }));
                } else {
                    return Err(OpenAiError::new(
                        ModelsErrorKind::InvalidCompaction,
                        "compaction has no usable content",
                    ));
                }
            }
        }
    }

    if let Some(prompt) = prompt {
        let message = match service {
            Service::Api => api_prompt(prompt, &provenance.model_id),
            Service::ChatGpt | Service::Codex => developer(prompt),
        };
        items.insert(prompt_index, message);
    }
    Ok(items)
}

fn supports_breakpoints(model: &str) -> bool {
    let Some(version) = model
        .strip_prefix("gpt-")
        .and_then(|name| name.split('-').next())
    else {
        return false;
    };
    let (major, minor) = version.split_once('.').unwrap_or((version, "0"));
    matches!(
        (major.parse::<u32>(), minor.parse::<u32>()),
        (Ok(5), Ok(6..)) | (Ok(6..), Ok(_))
    )
}

fn api_prompt(prompt: &str, model: &str) -> Value {
    if !supports_breakpoints(model) {
        return developer(prompt);
    }
    json!({
        "type": "message",
        "role": "developer",
        "content": [{
            "type": "input_text",
            "text": prompt,
            "prompt_cache_breakpoint": { "mode": "explicit" },
        }],
    })
}

pub fn developer(content: &str) -> Value {
    json!({
        "type": "message",
        "role": "developer",
        "content": content,
    })
}

/// Tracks unanswered functions in both replayed responses and retained compaction items.
fn track_calls(pending: &mut BTreeSet<String>, items: &[Value]) {
    for item in items {
        let Some(id) = item.get("call_id").and_then(Value::as_str) else {
            continue;
        };
        match item.get("type").and_then(Value::as_str) {
            Some("function_call") => {
                pending.insert(id.to_owned());
            }
            Some("function_call_output") => {
                pending.remove(id);
            }
            _ => {}
        }
    }
}

/// Labels a result whose call or detach was replaced by compaction.
fn encode_compacted_result(result: &ToolResult, recordings: Recordings) -> Value {
    let mut content = vec![ContentBlock::Text(
        "[Result of a tool call made before compaction]".into(),
    )];
    content.extend_from_slice(&result.output.content);
    encode_user(&content, recordings)
}

fn encode_result(items: &mut Vec<Value>, result: &ToolResult, recordings: Recordings) {
    let (media, output): (Vec<_>, Vec<_>) = encode_content(&result.output.content, recordings)
        .into_iter()
        .partition(|part| {
            matches!(
                part["type"].as_str(),
                Some("input_audio" | "input_video_reference")
            )
        });
    items.push(json!({
        "type": "function_call_output",
        "call_id": result.call_id.as_ref(),
        "output": output,
    }));
    if !media.is_empty() {
        items.push(json!({"type":"message", "role":"user", "content":media}));
    }
}

/// Encodes the result of a call whose output was already given when it detached.
///
/// A function call has one output, so the result follows as a user message.
fn encode_late_result(result: &ToolResult, recordings: Recordings) -> Value {
    encode_user(&result.output.content, recordings)
}

fn encode_user(content: &[ContentBlock], recordings: Recordings) -> Value {
    json!({
        "type": "message",
        "role": "user",
        "content": encode_content(content, recordings),
    })
}

fn encode_content(content: &[ContentBlock], recordings: Recordings) -> Vec<Value> {
    let mut encoded = Vec::new();
    for block in content {
        match block {
            ContentBlock::Text(text) => encoded.push(json!({
                "type": "input_text",
                "text": text,
            })),
            ContentBlock::Attachment(a) => {
                let uri = fleet_kit::blob_uri(a.blob_id);
                let unsupported = match (recordings, a.media_type.as_str()) {
                    (Recordings::ByReference, "audio/mpeg" | "audio/mp4" | "audio/wav") => {
                        Some("Audio")
                    }
                    (Recordings::ByReference | Recordings::Audio, "video/mp4") => Some("Video"),
                    _ => None,
                };
                if let Some(kind) = unsupported {
                    let name = a.name.as_deref().unwrap_or("(unnamed)");
                    let text = format!(
                        "{kind} attachment: {name}\nReference: {uri}\nMedia type: {}\n\
                         This model does not support direct {} input.",
                        a.media_type,
                        kind.to_ascii_lowercase()
                    );
                    encoded.push(json!({"type": "input_text", "text": text}));
                    continue;
                }
                let image = a.media_type.starts_with("image/");
                let mut label = if image {
                    super::inline::label(&uri)
                } else {
                    format!("Attachment ({}): {uri}", a.media_type)
                };
                if let Some(name) = &a.name {
                    label = format!("{label} ({name})");
                }
                encoded.push(json!({"type": "input_text", "text": label}));
                match a.media_type.as_str() {
                    "audio/mpeg" | "audio/mp4" | "audio/wav" => encoded.push(json!({
                        "type": "input_audio",
                        "audio_url": uri,
                    })),
                    "video/mp4" => encoded.push(json!({
                        "type": "input_video_reference",
                        "execution": "client",
                        "video_id": uri,
                    })),
                    _ if image => encoded.push(json!({
                        "type": "input_image",
                        "image_url": uri,
                    })),
                    _ => {}
                }
            }
        }
    }
    encoded
}

fn encode_output(
    output: &[ModelOutput],
    compatible: bool,
    persistent: bool,
    names: &ToolNames,
) -> Result<Vec<Value>, OpenAiError> {
    let mut items = Vec::new();
    let has_tool_call = output
        .iter()
        .any(|output| matches!(output, ModelOutput::ToolCall(_)));

    let last = output
        .iter()
        .rposition(|item| !matches!(item, ModelOutput::Opaque(_)));
    for (index, item) in output.iter().enumerate() {
        match item {
            ModelOutput::Text(text) => {
                let phase = if !has_tool_call && Some(index) == last {
                    "final_answer"
                } else {
                    "commentary"
                };
                items.push(json!({
                    "type": "message",
                    "role": "assistant",
                    "status": "completed",
                    "phase": phase,
                    "content": [{
                        "type": "output_text",
                        "text": text,
                    }],
                }));
            }
            ModelOutput::Reasoning(reasoning) if compatible => {
                if let Some(id) = &reasoning.attestation {
                    let summary: Vec<_> = reasoning
                        .content
                        .iter()
                        .map(|text| {
                            json!({
                                "type": "summary_text",
                                "text": text,
                            })
                        })
                        .collect();
                    let mut item = serde_json::Map::from_iter([
                        ("type".into(), "reasoning".into()),
                        ("id".into(), id.clone().into()),
                        ("summary".into(), summary.into()),
                    ]);
                    if let Some(encrypted) = &reasoning.redacted_content {
                        item.insert("encrypted_content".into(), encrypted.clone().into());
                    }
                    items.push(item.into());
                }
            }
            ModelOutput::ToolCall(call) => {
                let mut item = serde_json::Map::from_iter([
                    ("type".into(), "function_call".into()),
                    ("call_id".into(), call.id.as_ref().into()),
                    ("name".into(), names.name(&call.tool).into()),
                    (
                        "arguments".into(),
                        Value::Object(call.input.clone()).to_string().into(),
                    ),
                    ("status".into(), "completed".into()),
                ]);
                if call.is_async {
                    item.insert("async".into(), true.into());
                }
                items.push(item.into());
            }
            ModelOutput::Opaque(data) if compatible && persistent => {
                let item: Value = serde_json::from_str(data).map_err(|error| {
                    OpenAiError::source("failed to decode OpenAI timing item", error)
                })?;
                if !matches!(
                    api::Output::deserialize(&item),
                    Ok(api::Output::Timing { .. })
                ) {
                    return Err(OpenAiError::new(
                        ModelsErrorKind::Other,
                        "invalid OpenAI timing item",
                    ));
                }
                items.push(item);
            }
            ModelOutput::ProviderToolCall(call)
                if compatible && (persistent || call.name.as_ref() != "clock") =>
            {
                items.push(provider_call(call)?);
            }
            ModelOutput::Reasoning(_)
            | ModelOutput::ProviderToolCall(_)
            | ModelOutput::Opaque(_) => {}
        }
    }

    Ok(items)
}

fn provider_call(call: &ModelProviderToolCall) -> Result<Value, OpenAiError> {
    let item: Value = serde_json::from_str(&call.payload)
        .map_err(|error| OpenAiError::source("failed to decode provider tool call", error))?;
    let field = |key: &str| item.get(key).and_then(Value::as_str);
    let id = Some(call.call_id.as_ref());
    let valid = match call.name.as_ref() {
        "clock" => {
            field("type") == Some("clock_call") && field("id").is_some() && field("call_id") == id
        }
        "video_read" => {
            field("id") == id && (super::video::is_call(&item) || super::video::is_output(&item))
        }
        "web_search" => {
            field("id") == id
                && field("type") == Some("web_search_call")
                && matches!(field("status"), Some("completed" | "failed"))
        }
        _ => false,
    };
    if !valid {
        return Err(OpenAiError::new(
            ModelsErrorKind::Other,
            "invalid provider tool call",
        ));
    }
    Ok(item)
}
