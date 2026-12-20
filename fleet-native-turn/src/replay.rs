use fleet_core::{
    ContentBlock, Event, EventPayload, MessageOrigin, ModelOutput, ToolKey, ToolOutput, TurnEnd,
};
use serde_json::{Value, json};

pub fn key(tool: &ToolKey) -> Value {
    match tool {
        ToolKey::Tool(alias) => json!([alias.as_ref()]),
        ToolKey::Toolkit(kit, alias) => json!([kit.as_ref(), alias.as_ref()]),
    }
}

fn content(blocks: &[ContentBlock]) -> Vec<Value> {
    blocks
        .iter()
        .map(|block| match block {
            ContentBlock::Text(text) => json!({"type": "text", "text": text}),
            ContentBlock::Attachment(file) => json!({
                "type": "resource_link",
                "name": file.name.as_deref().unwrap_or("attachment"),
                "mimeType": file.media_type,
                "uri": format!("fleet://blob/{}", file.blob_id),
            }),
        })
        .collect()
}

pub fn result(output: &ToolOutput) -> Value {
    let mut blocks = content(&output.content);
    if let Some(data) = &output.structured_content
        && !data.is_object()
    {
        blocks.push(json!({"type": "text", "text": data.to_string()}));
    }
    if let Some(Value::Object(object)) = &output.structured_content {
        json!({"content": blocks, "isError": output.is_error, "structuredContent": object})
    } else {
        json!({"content": blocks, "isError": output.is_error})
    }
}

fn assistant(item: &ModelOutput) -> Option<Value> {
    match item {
        ModelOutput::Text(text) => Some(json!({"text": text})),
        ModelOutput::ToolCall(call) => Some(json!({
            "id": call.id.as_ref(), "tool": key(&call.tool), "async": call.is_async, "input": call.input,
        })),
        ModelOutput::ProviderToolCall(call) => Some(json!({
            "providerTool": call.name.as_ref(), "id": call.call_id.as_ref(), "content": call.content,
        })),
        ModelOutput::Reasoning(_) => None,
    }
}

pub fn history(events: &[Event]) -> Vec<Value> {
    events
        .iter()
        .rev()
        .filter_map(|event| {
            Some(match &event.payload {
                EventPayload::Input(id, origin, blocks) => {
                    let from = match origin {
                        MessageOrigin::Client => None,
                        MessageOrigin::ToolCall(call) => Some(call.as_ref()),
                    };
                    json!({"user": content(blocks), "id": id.to_string(), "fromCall": from})
                }
                EventPayload::ModelResponse(response) => json!({
                    "assistant": response.output.iter().filter_map(assistant).collect::<Vec<_>>(),
                    "provider": response.provenance.provider_id,
                    "model": response.provenance.model_id,
                }),
                EventPayload::ToolCallDetached(id, output) => {
                    json!({"detached": id.as_ref(), "output": result(output)})
                }
                EventPayload::ToolResult(tool) => {
                    json!({"result": tool.call_id.as_ref(), "output": result(&tool.output)})
                }
                EventPayload::Compaction(_) => return None,
                EventPayload::TurnEnd(end) => json!({"end": match end {
                    TurnEnd::Completed => "completed", TurnEnd::Interrupted => "interrupted",
                }}),
            })
        })
        .collect()
}
