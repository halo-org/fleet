use super::api;
use crate::{OpenAiError, ToolNames};
use fleet_core::{
    ContentBlock, MessageOrigin, ModelInput, ModelOutput, ModelProvenance, ModelsErrorKind,
    ToolCallId, ToolResult,
};
use serde_json::{Value, json};
use std::collections::BTreeSet;

pub fn encode(
    input: &[ModelInput],
    provenance: &ModelProvenance,
    names: &ToolNames,
) -> Result<Vec<Value>, OpenAiError> {
    let mut items = Vec::new();
    let mut detached = BTreeSet::new();

    for input in input {
        match input {
            ModelInput::User(MessageOrigin::Client, content) => {
                let content = encode_content(content);
                items.push(json!({
                    "type": "message",
                    "role": "user",
                    "content": content,
                }));
            }
            ModelInput::User(MessageOrigin::ToolCall(call_id), content) => {
                items.push(encode_from_call("tool_message", call_id, content));
            }
            ModelInput::Assistant(source, output) => {
                items.extend(encode_output(output, source == provenance, names)?);
            }
            ModelInput::ToolCallDetached(result) => {
                detached.insert(&result.call_id);
                items.push(encode_result(result));
            }
            ModelInput::ToolResult(result) if detached.contains(&result.call_id) => {
                items.push(encode_late_result(result));
            }
            ModelInput::ToolResult(result) => items.push(encode_result(result)),
            ModelInput::Compaction(source, compaction) => {
                if let Some(redacted) = &compaction.redacted_content {
                    let state = (source == provenance)
                        .then(|| serde_json::from_str::<api::Compaction>(redacted).ok())
                        .flatten()
                        .filter(|state| state.version == 1 && !state.output.is_empty())
                        .ok_or_else(|| {
                            OpenAiError::new(
                                ModelsErrorKind::InvalidCompaction,
                                "compaction is incompatible with this model",
                            )
                        })?;
                    items.extend(state.output);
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

    Ok(items)
}

fn encode_result(result: &ToolResult) -> Value {
    json!({
        "type": "function_call_output",
        "call_id": result.call_id.as_ref(),
        "output": encode_content(&result.output.content),
    })
}

/// Encodes the result of a call whose output was already given when it detached.
///
/// A function call has one output, so the result follows as a message that names the call.
fn encode_late_result(result: &ToolResult) -> Value {
    encode_from_call("tool_result", &result.call_id, &result.output.content)
}

/// Encodes content from a tool call as a user message wrapped in an element that names the call.
fn encode_from_call(element: &str, call_id: &ToolCallId, content: &[ContentBlock]) -> Value {
    let call_id = call_id
        .as_ref()
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;");
    let content = [
        vec![json!({
            "type": "input_text",
            "text": format!(r#"<{element} call_id="{call_id}">"#),
        })],
        encode_content(content),
        vec![json!({
            "type": "input_text",
            "text": format!("</{element}>"),
        })],
    ]
    .concat();
    json!({
        "type": "message",
        "role": "user",
        "content": content,
    })
}

fn encode_content(content: &[ContentBlock]) -> Vec<Value> {
    let mut encoded = Vec::new();
    for block in content {
        match block {
            ContentBlock::Text(text) => encoded.push(json!({
                "type": "input_text",
                "text": text,
            })),
            ContentBlock::Image(id) => {
                encoded.push(json!({
                    "type": "input_text",
                    "text": format!("Image reference: {id}"),
                }));
                encoded.push(json!({
                    "type": "input_image",
                    "image_url": format!("fleet-blob:{id}"),
                }));
            }
        }
    }
    encoded
}

fn encode_output(
    output: &[ModelOutput],
    compatible: bool,
    names: &ToolNames,
) -> Result<Vec<Value>, OpenAiError> {
    let mut items = Vec::new();
    let has_tool_call = output
        .iter()
        .any(|output| matches!(output, ModelOutput::ToolCall(_)));

    for (index, item) in output.iter().enumerate() {
        match item {
            ModelOutput::Text(text) => {
                let phase = if !has_tool_call && index.saturating_add(1) == output.len() {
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
            ModelOutput::ProviderToolCall(call) if compatible => {
                let item: Value = serde_json::from_str(&call.payload).map_err(|error| {
                    OpenAiError::source("failed to decode provider tool call", error)
                })?;
                if call.name.as_ref() != "web_search"
                    || item.get("type").and_then(Value::as_str) != Some("web_search_call")
                    || item.get("id").and_then(Value::as_str) != Some(call.call_id.as_ref())
                    || !matches!(
                        item.get("status").and_then(Value::as_str),
                        Some("completed" | "failed")
                    )
                {
                    return Err(OpenAiError::new(
                        ModelsErrorKind::Other,
                        "invalid provider tool call",
                    ));
                }
                items.push(item);
            }
            ModelOutput::Reasoning(_) | ModelOutput::ProviderToolCall(_) => {}
        }
    }

    Ok(items)
}
