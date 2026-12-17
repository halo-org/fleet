use super::{
    api,
    client::{Client, RequestScope},
    inline, input,
};
use crate::{Credentials, Http, OpenAiError};
use fleet_core::{
    ModelCompaction, ModelCompactionResponse, ModelInput, ModelProvenance, ModelsErrorKind,
};
use fleet_kit::Blobs;
use futures_util::StreamExt as _;
use serde_json::{Value, json};

pub async fn compact<H, C, B>(
    client: &Client<H, C>,
    blobs: &B,
    mut request: api::Request,
    provenance: ModelProvenance,
    instructions: Option<&str>,
    scope: RequestScope,
) -> Result<ModelCompactionResponse, OpenAiError>
where
    H: Http + Sync,
    C: Credentials + Sync,
    B: Blobs + Sync,
    B::Error: Send + Sync,
{
    let videos = super::video::resolve(&mut request, client, blobs, scope).await?;
    let references = inline::resolve(&mut request.input, blobs).await?;
    let mut response = if scope.codex_session.is_some() {
        if let Some(instructions) = instructions {
            request.input.push(input::developer(instructions));
        }
        codex(client, request, scope).await?
    } else {
        client
            .compact(
                &api::CompactRequest {
                    model: &request.model,
                    input: &request.input,
                    instructions: instructions.or(request.instructions.as_deref()),
                    previous_response_id: request.previous_response_id.as_deref(),
                },
                scope,
            )
            .await?
    };
    if response.output.is_empty() {
        return Err(invalid("compaction returned no context"));
    }
    super::video::retain(&mut response.output, &videos, scope.continuation)?;
    inline::retain(&mut response.output, &references, scope.continuation)?;
    let state = api::Compaction {
        version: 1,
        output: response.output,
    };
    let redacted_content = serde_json::to_string(&state)
        .map_err(|error| OpenAiError::source("failed to encode compaction state", error))?;

    Ok(ModelCompactionResponse {
        input: vec![ModelInput::Compaction(
            provenance,
            ModelCompaction {
                content: None,
                redacted_content: Some(redacted_content),
                attestation: None,
            },
        )],
        usage: response.usage.into(),
    })
}

async fn codex<H: Http + Sync, C: Credentials + Sync>(
    client: &Client<H, C>,
    mut request: api::Request,
    scope: RequestScope,
) -> Result<api::CompactResponse, OpenAiError> {
    request.input.push(json!({ "type": "compaction_trigger" }));
    let mut events = client.events(&request, scope).await?;
    let mut checkpoint = None;
    while let Some(event) = events.next().await {
        match event? {
            api::Event::OutputDone { item, .. }
                if item.get("type").and_then(Value::as_str) == Some("compaction") =>
            {
                if checkpoint.is_some() {
                    return Err(invalid("compaction returned multiple checkpoints"));
                }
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
                checkpoint = Some(item);
            }
            api::Event::Completed { response } if response.error.is_none() => {
                let item =
                    checkpoint.ok_or_else(|| invalid("compaction returned no checkpoint"))?;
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
            _ => return Err(invalid("unexpected output during compaction")),
        }
    }
    Err(invalid("compaction stream ended before completion"))
}

const fn invalid(message: &'static str) -> OpenAiError {
    OpenAiError::new(ModelsErrorKind::Other, message)
}
