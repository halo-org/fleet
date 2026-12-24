use crate::{
    ModelsError,
    bindings::fleet::providers::{
        blobs,
        types::{
            Attachment, ContentBlock, MessageOrigin, ModelContext, ModelContinuation, ModelInput,
            ModelOutput, ModelTool, ToolKey, TurnEnd,
        },
    },
    history::Checkpoint,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use fleet_models::{ToolNameRules, ToolNames};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Options {
    thought_level: Option<String>,
    #[serde(default)]
    tools: Vec<Value>,
}

#[derive(Serialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
enum Boundary<'a> {
    Completed {
        #[serde(skip_serializing_if = "Option::is_none")]
        missed: Option<String>,
    },
    Interrupted {
        call: Option<&'a str>,
    },
}

pub async fn encode(
    context: &ModelContext,
    provider: &str,
    continuation: Option<ModelContinuation>,
    input: &[ModelInput],
) -> Result<Vec<u8>, ModelsError> {
    let scope = scope(context, provider)?;
    let (prefix, delta) = crate::history::split(input);
    let checkpoint = if let Some(previous) = &continuation {
        if previous.provenance.provider_id != provider || !prefix.is_empty() {
            return Err(crate::invalid_continuation());
        }
        Checkpoint::Native(previous.token.clone())
    } else {
        crate::history::checkpoint(prefix, provider)?
    };
    let native = matches!(checkpoint, Checkpoint::Native(_));
    let callback = native || matches!(checkpoint, Checkpoint::Rebuild);
    let (end, current) = current_turn(delta, provider, callback)?;
    let interrupts = crate::history::interrupts(delta);
    let (ended, _) = input.split_at(input.len().saturating_sub(current.len()));
    let legacy = matches!(prefix, [ModelInput::Compaction((source, checkpoint))]
        if source.provider_id == provider && checkpoint.content.is_none() && native);
    let history = if continuation.is_some() || legacy || ended.is_empty() {
        None
    } else {
        Some(crate::history::transcript(ended, provider)?)
    };
    let mut remaining = 10 * 1024 * 1024;
    let mut messages = Vec::new();
    let mut result = None;
    for item in current {
        match item {
            ModelInput::User((MessageOrigin::Client, blocks)) => {
                let (text, media) = content(blocks, &mut remaining).await?;
                messages.push(json!({"text": text, "media": media}));
            }
            ModelInput::ToolResult(value) | ModelInput::ToolCallDetached(value)
                if callback && end.is_none() && result.is_none() && messages.is_empty() =>
            {
                let output = &value.output;
                let (mut body, media) = content(&output.content, &mut (10 * 1024)).await?;
                if !media.is_empty()
                    && !matches!(media.as_slice(), [block] if !output.is_error && block.get("type").and_then(Value::as_str) == Some("image"))
                {
                    return Err(crate::stall(
                        "agy only supports a single image in successful tool results",
                    ));
                }
                if let Some(structured) = &output.structured_content {
                    if body.is_empty() {
                        body.clone_from(structured);
                    } else if output.content.len() == media.len() {
                        body.push('\n');
                        body.push_str(structured);
                    }
                }
                result = Some(json!({
                    "id": value.call_id,
                    "text": body,
                    "media": media,
                    "error": output.is_error,
                    "detached": matches!(item, ModelInput::ToolCallDetached(_)),
                }));
            }
            _ => {
                return Err(crate::stall(
                    "agy cannot safely import this history or late tool output",
                ));
            }
        }
    }
    if end.is_none()
        && result.is_none()
        && let Some(ModelInput::Assistant((_, output))) = prefix.last()
        && output
            .iter()
            .any(|block| matches!(block, ModelOutput::ToolCall(_)))
    {
        return Err(crate::stall("unresolved tool call before agy recovery"));
    }
    Ok(json!({
        "context": scope,
        "checkpoint": checkpoint,
        "turnEnd": end,
        "interrupts": interrupts,
        "messages": messages,
        "result": result,
        "history": history,
        "legacy": legacy,
    })
    .to_string()
    .into_bytes())
}

fn scope(context: &ModelContext, provider: &str) -> Result<fleet_core::JsonObject, ModelsError> {
    let options: Options = serde_json::from_str(&context.model.config)
        .map_err(|e| crate::error(format!("invalid agy options: {e}")))?;
    if !options.tools.is_empty() && options.tools != [json!({"type": "web_search"})] {
        return Err(crate::error("expected only agy web_search in model tools"));
    }
    let id = context.agent_id;
    let mut scope = fleet_core::JsonObject::from_iter([
        (
            "agent".into(),
            json!(format!("{:016x}{:016x}", id.high, id.low)),
        ),
        ("provider".into(), json!(provider)),
        ("model".into(), json!(context.model.name)),
        ("thoughtLevel".into(), json!(options.thought_level)),
        ("system".into(), json!(context.system_prompt)),
        ("role".into(), json!(context.role_extensions)),
        ("tools".into(), Value::Array(catalog(&context.tools)?)),
    ]);
    if !options.tools.is_empty() {
        scope.insert("webSearch".into(), Value::Bool(true));
    }
    Ok(scope)
}

/// The first boundary ends the checkpoint's turn. Only input after the last is still live.
fn current_turn<'a>(
    input: &'a [ModelInput],
    provider: &str,
    callback: bool,
) -> Result<(Option<Boundary<'a>>, &'a [ModelInput]), ModelsError> {
    let Some(last) = input
        .iter()
        .rposition(|item| matches!(item, ModelInput::TurnEnd(_)))
    else {
        return Ok((None, input));
    };
    let (ended, current) = input.split_at(last.saturating_add(1));
    let mut end = None;
    let mut call = None;
    for (index, item) in ended.iter().enumerate() {
        match item {
            ModelInput::ToolResult(_) | ModelInput::ToolCallDetached(_) if !callback => {}
            ModelInput::ToolResult(result) | ModelInput::ToolCallDetached(result) if index == 0 => {
                call = Some(result.call_id.as_str());
            }
            ModelInput::User((MessageOrigin::Client, _)) => {}
            ModelInput::TurnEnd(TurnEnd::Completed) if index == 0 => {
                end = Some(Boundary::Completed { missed: None });
            }
            ModelInput::TurnEnd(TurnEnd::Interrupted | TurnEnd::Refused(_)) => {
                end.get_or_insert(Boundary::Interrupted { call });
            }
            _ => return Err(crate::stall("incompatible agy turn history")),
        }
    }
    if let Some(Boundary::Completed { missed }) = &mut end
        && last > 0
    {
        let text = crate::history::transcript(ended, provider)?;
        if text != "[]" {
            *missed = Some(text);
        }
    }
    Ok((end, current))
}

async fn content(
    blocks: &[ContentBlock],
    remaining: &mut u64,
) -> Result<(String, Vec<Value>), ModelsError> {
    let mut text = Vec::new();
    let mut media = Vec::new();
    for block in blocks {
        match block {
            ContentBlock::Text(value) => text.push(value.clone()),
            ContentBlock::Attachment(file) => {
                let id = (u128::from(file.blob_id.high) << 64) | u128::from(file.blob_id.low);
                let uri = format!("fleet://blob/{id}");
                media.push(attachment(file, &uri, remaining).await?);
                text.push(format!("Attachment: {uri}"));
            }
        }
    }
    Ok((text.join("\n"), media))
}

async fn attachment(
    file: &Attachment,
    uri: &str,
    remaining: &mut u64,
) -> Result<Value, ModelsError> {
    let kind = match file.media_type.as_str() {
        "image/*" | "image/png" | "image/jpeg" | "image/webp" | "image/gif" => "image",
        "audio/wav" | "audio/mp4" | "audio/mpeg" => "audio",
        "video/mp4" => "resource",
        _ => return Err(crate::stall("unsupported agy attachment type")),
    };
    let metadata = blobs::get(file.blob_id)
        .await
        .map_err(|e| crate::error(format!("look up agy attachment: {}", e.message)))?
        .ok_or_else(|| crate::stall("missing agy attachment"))?;
    let mime = metadata.media_type.as_str();
    if metadata.size == 0
        || (file.media_type != "image/*" && mime != file.media_type)
        || (kind == "image"
            && (metadata.image.is_none()
                || !matches!(
                    mime,
                    "image/png" | "image/jpeg" | "image/webp" | "image/gif"
                )))
    {
        return Err(crate::stall("invalid agy attachment metadata"));
    }
    *remaining = remaining
        .checked_sub(metadata.size)
        .ok_or_else(|| crate::stall("agy media exceeds 10 MiB prompt or 10 KiB tool limit"))?;
    let bytes = blobs::read(file.blob_id, metadata.size)
        .await
        .map_err(|e| crate::error(format!("read agy attachment: {}", e.message)))?;
    if bytes.len() as u64 != metadata.size {
        return Err(crate::stall("incomplete agy attachment"));
    }
    let data = STANDARD.encode(bytes);
    if kind == "resource" {
        Ok(json!({"type": kind, "resource": {"uri": uri, "mimeType": mime, "blob": data}}))
    } else {
        Ok(json!({"type": kind, "mimeType": mime, "data": data}))
    }
}

fn catalog(tools: &[ModelTool]) -> Result<Vec<Value>, ModelsError> {
    let keys = tools
        .iter()
        .map(|tool| match &tool.key {
            ToolKey::Tool(alias) => fleet_core::ToolKey::Tool(alias.clone().into()),
            ToolKey::Toolkit((kit, alias)) => {
                fleet_core::ToolKey::Toolkit(kit.clone().into(), alias.clone().into())
            }
        })
        .collect::<Vec<_>>();
    let rules = ToolNameRules {
        allowed: |c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'),
        max_chars: const { 64 - "mcp_fleet_".len() },
    };
    let names = ToolNames::new(rules, &keys).map_err(|e| crate::error(e.to_string()))?;
    tools
        .iter()
        .zip(keys)
        .enumerate()
        .filter(|(_, (tool, _))| !tool.is_async)
        .map(|(index, (tool, key))| {
            let schema: fleet_core::JsonObject = serde_json::from_str(&tool.input_schema)
                .map_err(|e| crate::error(e.to_string()))?;
            if schema
                .get("properties")
                .and_then(|p| p.get("toolSummary"))
                .is_some()
                || schema
                    .get("required")
                    .and_then(Value::as_array)
                    .is_some_and(|keys| keys.iter().any(|k| k == "toolSummary"))
            {
                return Err(crate::error("agy reserves the tool argument toolSummary"));
            }
            let aliases = match &tool.key {
                ToolKey::Tool(name) => vec![name],
                ToolKey::Toolkit((kit, name)) => vec![kit, name],
            };
            Ok(json!({
                "index": index,
                "key": aliases,
                "mcp": {
                    "name": names.name(&key),
                    "description": tool.description.as_deref().unwrap_or_default(),
                    "inputSchema": schema,
                },
            }))
        })
        .collect()
}
