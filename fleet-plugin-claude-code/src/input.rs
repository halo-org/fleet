use crate::{
    ModelsError, ModelsErrorKind,
    bindings::fleet::providers::{
        blobs::{self, BlobsErrorKind},
        types::{
            Attachment, ContentBlock, MessageOrigin, ModelContext, ModelContinuation, ModelInput,
            ModelOutput, ModelTool, ToolKey, TurnEnd,
        },
    },
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use fleet_models::{ToolNameRules, ToolNames};
use serde_json::{Value, json};

const RULES: ToolNameRules = ToolNameRules {
    allowed: |c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'),
    max_chars: 64 - "mcp__fleet__".len(),
};

pub async fn request(
    context: &ModelContext,
    provider: &str,
    config: &str,
    continuation: Option<ModelContinuation>,
    input: &[ModelInput],
    instructions: Option<&str>,
) -> Result<Vec<u8>, ModelsError> {
    let mut options = serde_json::from_str::<fleet_core::JsonObject>(&context.model.config)
        .map_err(|e| crate::error(e.to_string()))?;
    let web_search = match options.remove("tools") {
        None | Some(Value::Null) => false,
        Some(Value::Array(tools)) if tools.is_empty() => false,
        Some(tools) if tools == json!([{"type": "web_search"}]) => true,
        _ => {
            return Err(crate::error(
                "expected only Claude web_search in model tools",
            ));
        }
    };
    if !options.is_empty() {
        return Err(crate::error("unknown Claude role model option"));
    }
    if let Some(previous) = &continuation
        && (previous.provenance.provider_id != provider
            || previous.provenance.model_id != context.model.name
            || input
                .iter()
                .any(|item| matches!(item, ModelInput::Assistant(_) | ModelInput::Compaction(_))))
    {
        return Err(crate::invalid_continuation());
    }
    let id = context.agent_id;
    let tools = catalog(&context.tools)?;
    let mut history = Vec::with_capacity(input.len());
    let mut budget = 8 * 1024 * 1024;
    for item in input.iter().rev() {
        history.extend(project(item, &mut budget).await?);
    }
    history.reverse();
    Ok(json!({
        "version": 2,
        "config": config,
        "role": context.role_extensions,
        "agent": format!("{:016x}{:016x}", id.high, id.low),
        "provider": provider,
        "model": context.model.name,
        "system": context.system_prompt,
        "tools": tools,
        "web_search": web_search && instructions.is_none(),
        "continuation": continuation.map(|c| c.token),
        "input": history,
        "instructions": instructions,
    })
    .to_string()
    .into_bytes())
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
    let names = ToolNames::new(RULES, &keys).map_err(|e| crate::error(e.to_string()))?;
    tools
        .iter()
        .zip(keys)
        .map(|(tool, key)| {
            let schema: Value = serde_json::from_str(&tool.input_schema)
                .map_err(|e| crate::error(e.to_string()))?;
            Ok(json!({
                "name": names.name(&key),
                "key": aliases(&tool.key),
                "description": tool.description.as_deref().unwrap_or_default(),
                "inputSchema": schema,
                "async": tool.is_async,
            }))
        })
        .collect()
}

fn aliases(key: &ToolKey) -> Value {
    match key {
        ToolKey::Tool(name) => json!([name]),
        ToolKey::Toolkit((kit, name)) => json!([kit, name]),
    }
}

async fn project(item: &ModelInput, budget: &mut u64) -> Result<Option<Value>, ModelsError> {
    Ok(Some(match item {
        ModelInput::TurnEnd(TurnEnd::Refused(_)) => json!({"kind": "refused"}),
        ModelInput::TurnEnd(_) => return Ok(None),
        ModelInput::User((origin, blocks)) => {
            let from = match origin {
                MessageOrigin::Client => None,
                MessageOrigin::ToolCall(id) => Some(id),
            };
            json!({"kind": "user", "from_tool": from, "content": content(blocks, budget, true).await?})
        }
        ModelInput::ToolResult(result) | ModelInput::ToolCallDetached(result) => {
            let output = &result.output;
            let mut parts = content(&output.content, budget, !output.is_error).await?;
            if parts.is_empty()
                && let Some(value) = &output.structured_content
            {
                parts.push(text(value));
            }
            json!({
                "kind": if matches!(item, ModelInput::ToolResult(_)) { "result" } else { "detached" },
                "id": result.call_id,
                "is_error": output.is_error,
                "content": parts,
            })
        }
        ModelInput::Assistant((_, output)) => {
            let blocks = output.iter().filter_map(visible).collect::<Vec<_>>();
            json!({"kind": "assistant", "output": blocks})
        }
        ModelInput::Compaction((_, checkpoint)) => {
            let summary = checkpoint
                .content
                .as_ref()
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| ModelsError {
                    kind: ModelsErrorKind::InvalidCompaction,
                    ..crate::error("Claude needs a readable summary")
                })?;
            json!({"kind": "summary", "summary": summary})
        }
    }))
}

fn visible(block: &ModelOutput) -> Option<Value> {
    match block {
        ModelOutput::Text(value) => Some(text(value)),
        ModelOutput::ToolCall(call) => Some(json!({
            "call": call.id, "tool": aliases(&call.tool), "input": call.input, "async": call.is_async,
        })),
        ModelOutput::ProviderToolCall(call) => Some(json!({
            "provider_tool": call.name, "call": call.call_id, "content": call.content,
        })),
        ModelOutput::Reasoning(_) | ModelOutput::Opaque(_) => None,
    }
}

fn text(value: &str) -> Value {
    json!({"type": "text", "text": value})
}

async fn content(
    blocks: &[ContentBlock],
    budget: &mut u64,
    images: bool,
) -> Result<Vec<Value>, ModelsError> {
    let mut parts = Vec::new();
    for block in blocks {
        match block {
            ContentBlock::Text(value) => parts.push(text(value)),
            ContentBlock::Attachment(file) => {
                let id = (u128::from(file.blob_id.high) << 64) | u128::from(file.blob_id.low);
                let label = format!(
                    "Attachment: fleet://blob/{id} ({}) {}",
                    file.media_type,
                    file.name.as_deref().unwrap_or_default()
                );
                if images && let Some(image) = image(file, budget).await? {
                    parts.push(text(&label));
                    parts.push(image);
                } else {
                    parts.push(text(&format!("{label} [reference only]")));
                }
            }
        }
    }
    Ok(parts)
}

async fn image(file: &Attachment, budget: &mut u64) -> Result<Option<Value>, ModelsError> {
    if !file.media_type.starts_with("image/") {
        return Ok(None);
    }
    let Some(info) = blobs::get(file.blob_id)
        .await
        .map_err(|e| crate::error(e.message))?
    else {
        return Ok(None);
    };
    if !matches!(
        info.media_type.as_str(),
        "image/png" | "image/jpeg" | "image/gif" | "image/webp"
    ) || (file.media_type != "image/*" && info.media_type != file.media_type)
        || info.image.is_none()
        || info.size > (*budget).min(3 * 1024 * 1024)
    {
        return Ok(None);
    }
    let bytes = match blobs::read(file.blob_id, info.size).await {
        Ok(bytes) => bytes,
        Err(e) if e.kind == BlobsErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(crate::error(e.message)),
    };
    *budget = budget.saturating_sub(info.size);
    Ok(Some(json!({
        "type": "image",
        "source": {"type": "base64", "media_type": info.media_type, "data": STANDARD.encode(bytes)},
    })))
}
