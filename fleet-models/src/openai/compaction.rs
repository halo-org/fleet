use super::{
    api,
    client::{Client, Events, RequestScope},
    images, input,
};
use crate::{Credentials, Http, OpenAiError};
use fleet_core::{
    ModelCompaction, ModelCompactionResponse, ModelInput, ModelProvenance, ModelsErrorKind,
};
use fleet_kit::Blobs;
use futures_util::StreamExt as _;
use serde::Serialize;
use serde_json::{Value, json};

#[derive(Serialize)]
struct AutomaticCompaction {
    #[serde(flatten)]
    request: api::Request,
    context_management: [ContextManagement; 1],
}

#[derive(Serialize)]
struct ContextManagement {
    r#type: &'static str,
    compact_threshold: u32,
}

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
    let references = images::resolve(&mut request.input, blobs).await?;
    let mut response = if scope.chatgpt_session.is_some() {
        if let Some(instructions) = instructions {
            request.input.push(input::developer(instructions));
        }
        stream(client, request, scope).await?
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
    images::retain(&mut response.output, &references, scope.continuation)?;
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

async fn stream<H: Http + Sync, C: Credentials + Sync>(
    client: &Client<H, C>,
    mut request: api::Request,
    scope: RequestScope,
) -> Result<api::CompactResponse, OpenAiError> {
    request.input.push(json!({ "type": "compaction_trigger" }));
    let mut events = match client.events(&request, scope).await {
        Ok(events) => events,
        Err(error) if error.is_unsupported_subscription_capability() => {
            request.input.pop();
            let automatic = AutomaticCompaction {
                request,
                context_management: [ContextManagement {
                    r#type: "compaction",
                    compact_threshold: 1024,
                }],
            };
            let mut events = client.events(&automatic, scope).await?;
            return Ok(api::CompactResponse {
                output: vec![checkpoint(&mut events).await?],
                usage: api::Usage {
                    input_tokens: 0,
                    output_tokens: 0,
                    input_tokens_details: api::InputTokensDetails::default(),
                },
            });
        }
        Err(error) => return Err(error),
    };
    let item = checkpoint(&mut events).await?;
    while let Some(event) = events.next().await {
        match event? {
            api::Event::Completed { response } if response.error.is_none() => {
                let usage = response
                    .usage
                    .ok_or_else(|| invalid("compaction returned no token usage"))?;
                return Ok(api::CompactResponse {
                    output: vec![item],
                    usage,
                });
            }
            api::Event::Unknown => {}
            _ => return Err(invalid("unexpected output during compaction")),
        }
    }
    Err(invalid("compaction stream ended before completion"))
}

async fn checkpoint(events: &mut Events) -> Result<Value, OpenAiError> {
    while let Some(event) = events.next().await {
        match event? {
            api::Event::OutputAdded {
                output_index: 0,
                item,
            } if item.get("type").and_then(Value::as_str) == Some("compaction") => {}
            api::Event::OutputDone {
                output_index: 0,
                item,
            } if item.get("type").and_then(Value::as_str) == Some("compaction") => {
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
                return Ok(item);
            }
            api::Event::Completed { .. } => {
                return Err(invalid("compaction returned no checkpoint"));
            }
            api::Event::Unknown => {}
            _ => return Err(invalid("unexpected output during compaction")),
        }
    }
    Err(invalid("compaction stream ended before the checkpoint"))
}

const fn invalid(message: &'static str) -> OpenAiError {
    OpenAiError::new(ModelsErrorKind::Other, message)
}
