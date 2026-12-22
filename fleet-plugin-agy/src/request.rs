use crate::{
    ModelsError, ModelsErrorKind,
    bindings::fleet::providers::{
        blobs::{self, BlobsErrorKind},
        types::{
            ContentBlock, MessageOrigin, ModelContext, ModelContinuation, ModelInput, ModelTool,
            ToolKey,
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
    let mut messages = Vec::new();
    let mut result = None;
    for item in input {
        match item {
            ModelInput::User((MessageOrigin::Client, blocks)) => messages.push(text(blocks)),
            ModelInput::ToolResult(value) | ModelInput::ToolCallDetached(value)
                if token.is_some() && result.is_none() && messages.is_empty() =>
            {
                let output = &value.output;
                let (mut body, image) = tool_content(item, &output.content).await?;
                if body.is_empty()
                    && let Some(structured) = &output.structured_content
                {
                    body.clone_from(structured);
                }
                result = Some(json!({
                    "id": value.call_id,
                    "text": body,
                    "image": image,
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

async fn tool_content(
    item: &ModelInput,
    blocks: &[ContentBlock],
) -> Result<(String, Option<Value>), ModelsError> {
    if let ModelInput::ToolResult(result) = item
        && !result.output.is_error
        && let [
            ContentBlock::Text(description),
            ContentBlock::Attachment(file),
        ] = blocks
        && file.media_type == "image/png"
    {
        match blobs::read(file.blob_id, 1024 * 1024).await {
            Ok(png) => {
                let image =
                    json!({"type": "image", "mimeType": "image/png", "data": STANDARD.encode(png)});
                return Ok((description.clone(), Some(image)));
            }
            Err(e) if matches!(e.kind, BlobsErrorKind::Denied | BlobsErrorKind::TooLarge) => {}
            Err(e) => return Err(crate::error(format!("read agy tool image: {}", e.message))),
        }
    }
    Ok((text(blocks), None))
}

fn text(blocks: &[ContentBlock]) -> String {
    blocks
        .iter()
        .map(|block| match block {
            ContentBlock::Text(text) => text.clone(),
            ContentBlock::Attachment(file) => {
                let id = (u128::from(file.blob_id.high) << 64) | u128::from(file.blob_id.low);
                format!(
                    "Attachment: fleet://blob/{id} ({}) [reference only]",
                    file.media_type
                )
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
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
