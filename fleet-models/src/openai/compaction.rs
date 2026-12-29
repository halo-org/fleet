use super::{
    OpenAiModels, Service, api,
    client::{Client, RequestScope},
    inline, input,
};
use crate::{Credentials, Http, OpenAiError};
use fleet_core::{
    ModelCompaction, ModelCompactionResponse, ModelContext, ModelInput, ModelsErrorKind,
};
use fleet_kit::Blobs;
use futures_util::StreamExt as _;
use serde_json::{Value, json};

pub async fn compact<H, C, B>(
    models: &OpenAiModels<H, C, B>,
    context: &ModelContext,
    mut request: api::Request,
    instructions: Option<&str>,
    scope: RequestScope,
) -> Result<ModelCompactionResponse, OpenAiError>
where
    H: Http + Sync,
    C: Credentials + Sync,
    B: Blobs + Sync,
    B::Error: Send + Sync,
{
    let persistent = request.reasoning.is_persistent();
    let prepared =
        super::video::resolve(&mut request, &models.blobs, models.media.as_deref()).await?;
    let mut retained_prompt = None;
    let mut response = if matches!(models.service, Service::ChatGpt | Service::Codex) {
        trigger(&models.client, request, instructions, scope).await?
    } else {
        let response = models
            .client
            .compact(
                &api::CompactRequest {
                    model: &request.model,
                    input: &request.input,
                    tools: &request.tools,
                    reasoning: &request.reasoning,
                    service_tier: request.service_tier.as_deref(),
                    instructions: instructions.or(request.instructions.as_deref()),
                    previous_response_id: request.previous_response_id.as_deref(),
                },
                scope,
            )
            .await?;
        if request.instructions.is_none()
            && !context.system_prompt.is_empty()
            && response.output.iter().any(|item| {
                item["role"] == "developer" && item.get("type").is_none_or(|kind| kind == "message")
            })
        {
            retained_prompt = Some(context.system_prompt.clone());
        }
        response
    };
    if response.output.is_empty() {
        return Err(invalid("compaction returned no context"));
    }
    super::video::retain(&mut response.output, &prepared)?;
    inline::retain(
        &mut response.output,
        &prepared.references,
        scope.continuation,
    )?;
    let state = api::Compaction {
        version: 1,
        persistent,
        retained_prompt,
        output: response.output,
    };
    let redacted_content = serde_json::to_string(&state)
        .map_err(|error| OpenAiError::source("failed to encode compaction state", error))?;

    Ok(ModelCompactionResponse {
        input: vec![ModelInput::Compaction(
            models.provenance(context),
            ModelCompaction {
                content: None,
                redacted_content: Some(redacted_content),
                attestation: None,
            },
        )],
        usage: response.usage.into(),
    })
}

async fn trigger<H: Http + Sync, C: Credentials + Sync>(
    client: &Client<H, C>,
    mut request: api::Request,
    instructions: Option<&str>,
    scope: RequestScope,
) -> Result<api::CompactResponse, OpenAiError> {
    if let Some(instructions) = instructions {
        request.input.push(input::developer(instructions));
    }
    request.input.push(json!({ "type": "compaction_trigger" }));
    let mut events = client.events(&request, scope).await?;
    let mut checkpoint = Ok(None);
    while let Some(event) = events.next().await {
        match event? {
            api::Event::OutputDone { item, .. }
                if item.get("type").and_then(Value::as_str) == Some("compaction") =>
            {
                checkpoint = match checkpoint {
                    Ok(None) => Ok(Some(item)),
                    Ok(Some(_)) => Err(invalid("compaction returned multiple checkpoints")),
                    Err(error) => Err(error),
                };
            }
            api::Event::Completed { response } if response.error.is_none() => {
                let item =
                    checkpoint?.ok_or_else(|| invalid("compaction returned no checkpoint"))?;
                if item
                    .get("status")
                    .is_some_and(|status| !status.is_null() && status != "completed")
                {
                    return Err(invalid("compaction contains unfinished output"));
                }
                if item
                    .get("encrypted_content")
                    .and_then(Value::as_str)
                    .is_none_or(str::is_empty)
                {
                    return Err(invalid("compaction has no encrypted content"));
                }
                let usage = response
                    .usage
                    .ok_or_else(|| invalid("compaction returned no token usage"))?;
                return Ok(api::CompactResponse {
                    output: vec![item],
                    usage,
                });
            }
            api::Event::OutputAdded { .. }
            | api::Event::ReasoningDelta { .. }
            | api::Event::Unknown => {}
            api::Event::OutputDone { item, .. }
                if item.get("type").and_then(Value::as_str) == Some("reasoning") => {}
            api::Event::Incomplete { .. } | api::Event::Completed { .. } => {
                return Err(invalid("unexpected output during compaction"));
            }
            _ => checkpoint = Err(invalid("unexpected output during compaction")),
        }
    }
    Err(invalid("compaction stream ended before completion"))
}

const fn invalid(message: &'static str) -> OpenAiError {
    OpenAiError::new(ModelsErrorKind::Other, message)
}
