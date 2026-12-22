use crate::{
    ModelsError, ModelsErrorKind,
    bindings::fleet::providers::{
        blobs,
        types::{
            Attachment, ContentBlock, MessageOrigin, ModelContext, ModelContinuation, ModelInput,
            ModelTool, ToolKey,
        },
    },
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use fleet_models::{ToolNameRules, ToolNames};
use serde_json::{Value, json};

pub async fn encode(
    context: &ModelContext,
    provider: &str,
    continuation: Option<ModelContinuation>,
    input: &[ModelInput],
) -> Result<Vec<u8>, ModelsError> {
    if !serde_json::from_str::<fleet_core::JsonObject>(&context.model.config)
        .map_err(|e| crate::error(e.to_string()))?
        .is_empty()
    {
        return Err(crate::error("agy does not accept role model options"));
    }
    let (token, input) = if let Some(previous) = continuation {
        if previous.provenance.provider_id != provider
            || previous.provenance.model_id != context.model.name
            || input
                .iter()
                .any(|item| matches!(item, ModelInput::Assistant(_) | ModelInput::Compaction(_)))
        {
            return Err(crate::invalid_continuation());
        }
        (Some(previous.token), input)
    } else if let [ModelInput::Compaction((source, checkpoint)), tail @ ..] = input {
        let token = checkpoint
            .redacted_content
            .as_ref()
            .filter(|_| source.provider_id == provider && source.model_id == context.model.name)
            .ok_or_else(|| ModelsError {
                kind: ModelsErrorKind::InvalidCompaction,
                ..crate::error("incompatible agy checkpoint")
            })?;
        (Some(token.clone()), tail)
    } else {
        (None, input)
    };
    let mut remaining = 10 * 1024 * 1024;
    let mut messages = Vec::new();
    let mut result = None;
    for item in input {
        match item {
            ModelInput::User((MessageOrigin::Client, blocks)) => {
                let (text, images) = content(blocks, &mut remaining).await?;
                messages.push(json!({"text": text, "images": images}));
            }
            ModelInput::ToolResult(value) | ModelInput::ToolCallDetached(value)
                if token.is_some() && result.is_none() && messages.is_empty() =>
            {
                let output = &value.output;
                let (mut body, images) = content(&output.content, &mut remaining).await?;
                if output.is_error && !images.is_empty() {
                    return Err(crate::stall("agy cannot deliver images in tool errors"));
                }
                if let Some(structured) = &output.structured_content {
                    if body.is_empty() {
                        body.clone_from(structured);
                    } else if output.content.len() == images.len() {
                        body.push('\n');
                        body.push_str(structured);
                    }
                }
                result = Some(json!({
                    "id": value.call_id,
                    "text": body,
                    "images": images,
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
    let id = context.agent_id;
    Ok(json!({
        "context": {
            "agent": format!("{:016x}{:016x}", id.high, id.low),
            "provider": provider,
            "model": context.model.name,
            "system": context.system_prompt,
            "role": context.role_extensions,
            "tools": catalog(&context.tools)?,
        },
        "token": token,
        "messages": messages,
        "result": result,
    })
    .to_string()
    .into_bytes())
}

async fn content(
    blocks: &[ContentBlock],
    remaining: &mut u64,
) -> Result<(String, Vec<Value>), ModelsError> {
    let mut text = Vec::new();
    let mut images = Vec::new();
    for block in blocks {
        match block {
            ContentBlock::Text(value) => text.push(value.clone()),
            ContentBlock::Attachment(file) => {
                let id = (u128::from(file.blob_id.high) << 64) | u128::from(file.blob_id.low);
                let mime = file.media_type.as_str();
                if !mime.to_ascii_lowercase().starts_with("image/") {
                    text.push(format!(
                        "Attachment: fleet://blob/{id} ({mime}) [reference only]"
                    ));
                    continue;
                }
                images.push(image(file, remaining).await?);
                text.push(format!("Image: fleet://blob/{id}"));
            }
        }
    }
    Ok((text.join("\n"), images))
}

async fn image(file: &Attachment, remaining: &mut u64) -> Result<Value, ModelsError> {
    let supported = |mime: &str| matches!(mime, "image/png" | "image/jpeg" | "image/webp");
    if file.media_type != "image/*" && !supported(&file.media_type) {
        return Err(crate::stall("unsupported agy image type"));
    }
    let metadata = blobs::get(file.blob_id)
        .await
        .map_err(|e| crate::error(format!("look up agy image: {}", e.message)))?
        .ok_or_else(|| crate::stall("missing agy image"))?;
    if !supported(&metadata.media_type)
        || (file.media_type != "image/*" && metadata.media_type != file.media_type)
        || metadata.image.is_none()
        || metadata.size == 0
    {
        return Err(crate::stall("invalid agy image metadata"));
    }
    *remaining = remaining
        .checked_sub(metadata.size)
        .ok_or_else(|| crate::stall("agy images exceed 10 MiB"))?;
    let bytes = blobs::read(file.blob_id, metadata.size)
        .await
        .map_err(|e| crate::error(format!("read agy image: {}", e.message)))?;
    if bytes.len() as u64 != metadata.size {
        return Err(crate::stall("incomplete agy image"));
    }
    Ok(json!({
        "type": "image",
        "mimeType": metadata.media_type,
        "data": STANDARD.encode(bytes),
    }))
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
        max_chars: 64,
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
