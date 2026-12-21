//! Drive the real request recovery code without changing core's public surface.

extern crate alloc;

#[path = "../../../fleet-core/src/event_log.rs"]
mod event_log;
#[path = "../../../fleet-core/src/model_request.rs"]
mod model_request;

mod models;

use event_log::EventLog;
use fleet_core::*;
use futures_util::{StreamExt as _, stream};
use model_request::ModelRequest;
use models::Agy;
use serde_json::json;
use std::convert::Infallible;

fn text(value: &str) -> Vec<ContentBlock> {
    vec![ContentBlock::Text(value.into())]
}

fn output(value: &str) -> ToolOutput {
    ToolOutput {
        content: text(value),
        structured_content: None,
        is_error: false,
    }
}

fn previous() -> ModelProvenance {
    ModelProvenance {
        provider_id: "previous".into(),
        model_id: "elsewhere".into(),
    }
}

const USAGE: ModelUsage = ModelUsage {
    input: 10,
    output: 3,
    cache_read: 0,
    cache_write: 0,
    context: 13,
};

async fn request(
    history: &[EventPayload],
    role: &str,
    expected: &[ModelsErrorKind],
) -> EventPayload {
    let context = ModelContext {
        model: Configured {
            name: "agy".into(),
            config: JsonObject::new(),
        },
        agent_id: 1.into(),
        system_prompt: role.into(),
        tools: Vec::new(),
        role_extensions: JsonObject::new(),
    };
    let model = Agy.get(&context.model.name).await.unwrap().unwrap();
    let stream = stream::iter(history.iter().enumerate().rev().map(|(i, payload)| {
        Ok::<_, Infallible>(Event {
            cursor: (i as u128 + 1).into(),
            payload: payload.clone(),
        })
    }));
    let mut log = EventLog::new(stream);
    assert!(!log.is_turn_finished().await.unwrap());
    let compact = log
        .last_token_count()
        .await
        .unwrap()
        .is_some_and(|n| n >= model.compaction_threshold);
    let mut request = ModelRequest::prepare(&mut log, context, model.context_window, compact)
        .await
        .unwrap();
    let mut expected = expected.iter();
    loop {
        let ctx = request.context();
        let token = request.continuation();
        let input = request.input();
        let result = if request.should_compact() {
            Agy.compact(ctx, token, input, Some("KEEP_IDS_MARK"))
                .await
                .map(|response| {
                    assert_eq!(response.usage, USAGE);
                    EventPayload::Compaction(Compaction {
                        last_event: (history.len() as u128).into(),
                        input: response.input,
                        pending_tool_calls: Vec::new(),
                        usage: response.usage,
                    })
                })
        } else {
            let mut stream = std::pin::pin!(Agy.generate(ctx, token, input));
            let result = stream.next().await.unwrap();
            assert!(stream.next().await.is_none());
            result.map(|chunk| {
                let ModelResponseChunk::ResponseEnd(response) = chunk else {
                    panic!()
                };
                assert!(response.continuation_token.is_none());
                assert_eq!(response.usage.context, response.usage.input + 3);
                assert_eq!(response.output, [ModelOutput::Text("FRESH_MARK".into())]);
                EventPayload::ModelResponse(response)
            })
        };
        match result {
            Ok(payload) => {
                assert_eq!(expected.next(), None);
                return payload;
            }
            Err(error) => {
                eprintln!("recover {:?}", error.kind());
                assert_eq!(expected.next(), Some(&error.kind()));
                assert!(request.recover(error.kind()).await.unwrap());
            }
        }
    }
}

async fn run() {
    use ModelsErrorKind::{ContextTooLong, InvalidCompaction, InvalidContinuation};

    let call = |id: &str| {
        ModelOutput::ToolCall(ToolCall {
            id: id.into(),
            tool: ToolKey::Tool("test".into()),
            is_async: false,
            input: JsonObject::from_iter([("key".into(), json!("same"))]),
        })
    };
    let mut log = vec![
        EventPayload::Input(1.into(), MessageOrigin::Client, text("OLDEST_MARK")),
        EventPayload::ModelResponse(ModelResponse {
            output: vec![
                ModelOutput::Text("ASSISTANT_MARK".into()),
                ModelOutput::Reasoning(ModelReasoning {
                    content: None,
                    redacted_content: Some("SECRET_MARK".into()),
                    attestation: None,
                }),
                ModelOutput::ProviderToolCall(ModelProviderToolCall {
                    call_id: "p".into(),
                    name: "search".into(),
                    content: Some("<PUBLIC_MARK>".into()),
                    payload: "SECRET_MARK".into(),
                }),
                call("a"),
                call("b"),
            ],
            usage: USAGE,
            provenance: previous(),
            continuation_token: Some("SECRET_MARK".into()),
        }),
        EventPayload::ToolCallDetached("a".into(), output("DETACH_MARK")),
        EventPayload::ToolResult(ToolResult {
            call_id: "b".into(),
            output: ToolOutput {
                is_error: true,
                structured_content: Some(json!({"code": 42})),
                ..output("FAIL_MARK")
            },
        }),
        EventPayload::Input(
            2.into(),
            MessageOrigin::ToolCall("a".into()),
            text("NOTICE_MARK"),
        ),
        EventPayload::ToolResult(ToolResult {
            call_id: "a".into(),
            output: output("LATE_MARK"),
        }),
    ];
    let mut oversized = log.clone();
    let Some(EventPayload::ToolResult(result)) = oversized.last_mut() else {
        unreachable!()
    };
    result.output = output(&format!("{}LATE_MARK", "zero ".repeat(60000)));

    let answer = request(&log, "ROLE_A", &[InvalidContinuation]).await;
    log.push(answer);
    log.push(EventPayload::Input(
        3.into(),
        MessageOrigin::Client,
        text("NEWEST_MARK"),
    ));
    let summary = request(
        &log,
        "ROLE_B",
        &[InvalidContinuation, ContextTooLong, ContextTooLong],
    )
    .await;
    assert!(matches!(summary, EventPayload::Compaction(_)));
    let mut compacted = log.clone();
    compacted.push(summary);
    let answer = request(&compacted, "ROLE_C", &[]).await;
    compacted.push(answer);
    compacted.push(EventPayload::Input(
        4.into(),
        MessageOrigin::Client,
        text("FOLLOW_MARK"),
    ));
    let proactive = request(&compacted, "ROLE_C", &[]).await;
    assert!(matches!(proactive, EventPayload::Compaction(_)));

    log.push(EventPayload::Compaction(Compaction {
        last_event: (log.len() as u128).into(),
        input: vec![ModelInput::Compaction(
            previous(),
            ModelCompaction {
                content: None,
                redacted_content: Some("SECRET_MARK".into()),
                attestation: None,
            },
        )],
        pending_tool_calls: Vec::new(),
        usage: USAGE,
    }));
    let rebuilt = request(&log, "ROLE_D", &[InvalidCompaction]).await;
    assert!(matches!(rebuilt, EventPayload::Compaction(_)));

    let trimmed = request(
        &oversized,
        "ROLE_E",
        &[InvalidContinuation, ContextTooLong, ContextTooLong],
    )
    .await;
    assert!(matches!(trimmed, EventPayload::Compaction(_)));
}

fn main() {
    futures_executor::block_on(run());
}
