use crate::bindings::inspection::{Detail, Entry, Failure};
use fleet_core::{
    ContentBlock, Event, EventPayload, MessageOrigin, ModelOutput, ToolCallId, ToolKey, ToolOutput,
    TurnEnd,
};
use serde_json::{Value, json};

pub(super) fn tool_name(key: &ToolKey) -> String {
    match key {
        ToolKey::Tool(alias) => alias.to_string(),
        ToolKey::Toolkit(kit, alias) => format!("{kit}.{alias}"),
    }
}

fn text(text: &str, detail: Detail) -> Value {
    if matches!(detail, Detail::Summary) && text.len() > 160 {
        json!({"preview":text.get(..text.floor_char_boundary(160)).expect("character boundary"),"bytes":text.len()})
    } else {
        json!({"text":text})
    }
}

fn content(blocks: &[ContentBlock], detail: Detail) -> Vec<Value> {
    blocks
        .iter()
        .map(|block| match block {
            ContentBlock::Text(value) => text(value, detail),
            ContentBlock::Attachment(file) => {
                json!({"media_type":file.media_type,"name":file.name})
            }
        })
        .collect()
}

fn output(item: &ModelOutput, detail: Detail) -> Option<Value> {
    match item {
        ModelOutput::Text(value) => Some(text(value, detail)),
        ModelOutput::ToolCall(call) => {
            let mut value =
                json!({"tool":tool_name(&call.tool),"call":call.id.as_ref(),"async":call.is_async});
            if matches!(detail, Detail::Full) {
                super::insert(&mut value, "arguments", json!(call.input));
            }
            Some(value)
        }
        ModelOutput::ProviderToolCall(call) => {
            Some(json!({"provider_tool":call.name.as_ref(),"call":call.call_id.as_ref()}))
        }
        ModelOutput::Reasoning(_) | ModelOutput::Opaque(_) => None,
    }
}

fn result(call: &ToolCallId, output: &ToolOutput, detail: Detail) -> Value {
    let mut value = json!({"call":call.as_ref(),"is_error":output.is_error});
    if matches!(detail, Detail::Full) {
        super::insert(
            &mut value,
            "content",
            json!(content(&output.content, detail)),
        );
        if let Some(structured) = &output.structured_content {
            super::insert(&mut value, "structured_content", structured.clone());
        }
    }
    value
}

pub(super) fn turn(end: &TurnEnd, detail: Detail) -> Value {
    match end {
        TurnEnd::Completed => json!({"reason":"completed"}),
        TurnEnd::ToolRequested => json!({"reason":"tool_requested"}),
        TurnEnd::Interrupted => json!({"reason":"interrupted"}),
        TurnEnd::Refused(refusal) => {
            json!({
                "reason": "refused",
                "refusal": text(&refusal.message,detail),
                "model": refusal.provenance.model_id,
                "provider": refusal.provenance.provider_id,
            })
        }
    }
}

pub(super) fn entry(event: &Event, detail: Detail, offset: u64) -> Result<Entry, Failure> {
    let cursor = event.cursor.to_string();
    let (kind, mut value) = match &event.payload {
        EventPayload::Input(id, origin, blocks) => {
            let mut value = json!({"message":id.to_string(),"content":content(blocks,detail)});
            if let MessageOrigin::ToolCall(call) = origin {
                super::insert(&mut value, "from_call", json!(call.as_ref()));
            }
            ("input", value)
        }
        EventPayload::ModelResponse(response) => (
            "model_response",
            json!({
                "model":response.provenance.model_id,"provider":response.provenance.provider_id,
                "output":response.output.iter().filter_map(|item|output(item,detail)).collect::<Vec<_>>()
            }),
        ),
        EventPayload::ToolResult(tool) => {
            ("tool_result", result(&tool.call_id, &tool.output, detail))
        }
        EventPayload::ToolCallDetached(call, ready) => {
            ("tool_call_detached", result(call, ready, detail))
        }
        EventPayload::Compaction(compaction) => (
            "compaction",
            json!({"last_event":compaction.last_event.to_string()}),
        ),
        EventPayload::TurnEnd(end) => ("turn_end", turn(end, detail)),
    };
    super::insert(&mut value, "type", json!(kind));
    super::insert(&mut value, "cursor", json!(cursor));
    let reason = value
        .get("reason")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let json = value.to_string();
    let rest = usize::try_from(offset)
        .ok()
        .and_then(|start| json.get(start..))
        .filter(|rest| !rest.is_empty())
        .ok_or_else(|| Failure::Invalid("Invalid event byte offset.".into()))?;
    Ok(Entry {
        cursor,
        kind: kind.into(),
        reason,
        bytes: json.len() as u64,
        data: rest
            .get(..rest.floor_char_boundary(super::LIMIT))
            .expect("character boundary")
            .into(),
    })
}
