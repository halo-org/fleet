use crate::{
    ModelContext, ModelContinuation, ModelInput, ModelResponseChunk as Chunk, ModelsErrorKind,
    Recovery,
    bindings::fleet::providers::types::{
        AgentId, Attachment, BlobId, Configured, ContentBlock, MessageOrigin, ModelCompaction,
        ModelOutput, ModelProvenance, ModelTool, ToolKey, ToolOutput, ToolResult, TurnEnd,
    },
    response::Response,
};
use core::assert_matches;
use futures_util::FutureExt as _;
use serde_json::{Value, json};

fn encode(context: &ModelContext, input: &[ModelInput]) -> Result<Value, crate::ModelsError> {
    let bytes = crate::request::encode(context, "agy:test", None, input)
        .now_or_never()
        .unwrap()?;
    Ok(serde_json::from_slice(&bytes).unwrap())
}

fn context() -> ModelContext {
    let tool = |key, is_async| ModelTool {
        key,
        is_async,
        description: None,
        input_schema: r#"{"type":"object"}"#.into(),
    };
    ModelContext {
        model: Configured {
            name: "native".into(),
            config: "{}".into(),
        },
        agent_id: AgentId { high: 0, low: 42 },
        system_prompt: "Test".into(),
        role_extensions: "{}".into(),
        tools: vec![
            tool(ToolKey::Tool("background".into()), true),
            tool(ToolKey::Toolkit(("kit".into(), "find".into())), false),
        ],
    }
}

fn provenance() -> ModelProvenance {
    ModelProvenance {
        provider_id: "agy:test".into(),
        model_id: "native".into(),
    }
}

#[test]
fn only_web_search_is_opt_in() {
    let request = |config: Value| {
        let mut context = context();
        context.model.config = config.to_string();
        encode(&context, &[])
    };
    let default = request(json!({})).unwrap();
    let disabled = request(json!({"tools": []})).unwrap();
    let enabled = request(json!({"tools": [{"type": "web_search"}]})).unwrap();
    assert_eq!(default, disabled);
    assert!(default["context"].get("webSearch").is_none());
    assert_eq!(enabled["context"]["webSearch"], true);
    assert_eq!(enabled["context"]["tools"], default["context"]["tools"]);

    for tools in [
        json!([{"type": "google_search"}]),
        json!([{"type": "web_search", "extra": true}]),
        json!([{"type": "web_search"}, {"type": "web_search"}]),
        json!([{"type": "web_search"}, {"type": "url_context"}]),
        json!(["search_web"]),
    ] {
        let error = request(json!({"tools": tools})).unwrap_err();
        assert!(error.message.contains("tools"));
    }
}

#[test]
fn callbacks_can_only_select_offered_tools() {
    let context = context();
    let request = encode(&context, &[]).unwrap();
    let tools = request["context"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["mcp"]["name"], "kit__find");
    let frame = |index| {
        json!({
            "type": "segment",
            "blocks": [],
            "token": "checkpoint",
            "call": {"index": index, "id": "unique", "input": {"query": true}},
            "usage": {"input": 5, "output": 3, "context": 8, "cache_read": 2, "cache_write": 0},
        })
        .to_string()
    };
    let mut response = Response::default();
    for index in [0, 2] {
        let error = response
            .push(
                frame(index).as_bytes(),
                &context.tools,
                "agy:test",
                "native",
            )
            .unwrap_err();
        assert_matches!(error.recovery, Recovery::Never);
    }
    response
        .push(frame(1).as_bytes(), &context.tools, "agy:test", "native")
        .unwrap();
    let Chunk::Yield(step) = response.finish().unwrap() else {
        panic!("expected yield")
    };
    assert_matches!(step.output.as_slice(), [ModelOutput::ToolCall(call)]
        if matches!(&call.tool, ToolKey::Toolkit((kit, name)) if kit == "kit" && name == "find"));
    assert_eq!(step.usage.cache_read, 2);
}

#[test]
fn detached_output_is_data_not_steering() {
    let context = context();
    let result = ToolResult {
        call_id: "held".into(),
        output: ToolOutput {
            content: vec![ContentBlock::Text("background data".into())],
            structured_content: None,
            is_error: false,
        },
    };
    let mut input = vec![
        ModelInput::Compaction((
            provenance(),
            ModelCompaction {
                content: None,
                redacted_content: Some("checkpoint".into()),
                attestation: None,
            },
        )),
        ModelInput::ToolCallDetached(result.clone()),
        ModelInput::User((
            MessageOrigin::Client,
            vec![ContentBlock::Text("first".into())],
        )),
        ModelInput::User((
            MessageOrigin::Client,
            vec![ContentBlock::Text("second".into())],
        )),
    ];
    let request = encode(&context, &input).unwrap();
    assert_eq!(request["token"], "checkpoint");
    assert_eq!(
        request["messages"],
        json!([{"text": "first", "media": []}, {"text": "second", "media": []}])
    );
    assert_eq!(request["result"]["text"], "background data");
    input.push(ModelInput::ToolResult(result));
    let error = encode(&context, &input).unwrap_err();
    assert_matches!(error.recovery, Recovery::Never);
}

#[test]
fn interruption_separates_a_new_prompt_from_the_same_callback_delta() {
    let context = context();
    let request = |delta: &[ModelInput]| {
        let previous = ModelContinuation {
            token: "held".into(),
            provenance: provenance(),
        };
        let bytes = crate::request::encode(&context, "agy:test", Some(previous), delta)
            .now_or_never()
            .unwrap()
            .unwrap();
        serde_json::from_slice::<Value>(&bytes).unwrap()
    };
    let result = ModelInput::ToolResult(ToolResult {
        call_id: "square".into(),
        output: ToolOutput {
            content: vec![ContentBlock::Text("49".into())],
            structured_content: None,
            is_error: false,
        },
    });
    let user = ModelInput::User((
        MessageOrigin::Client,
        vec![ContentBlock::Text("next".into())],
    ));
    let steer = request(&[result.clone(), user.clone()]);
    let interrupted = ModelInput::TurnEnd(TurnEnd::Interrupted);
    let next = request(&[result.clone(), interrupted.clone(), user.clone()]);
    let again = request(&[
        result,
        interrupted.clone(),
        ModelInput::User((
            MessageOrigin::Client,
            vec![ContentBlock::Text("abandoned".into())],
        )),
        interrupted,
        user,
    ]);

    assert_eq!(again, next);
    assert_eq!(steer["messages"], next["messages"]);
    assert_eq!(steer["result"]["text"], "49");
    assert!(steer["turnEnd"].is_null());
    assert!(next["result"].is_null());
    assert_eq!(
        next["turnEnd"],
        json!({"reason": "interrupted", "call": "square"})
    );
}

#[test]
fn only_the_active_turn_needs_its_attachments() {
    let file = ContentBlock::Attachment(Attachment {
        blob_id: BlobId { high: 0, low: 1 },
        media_type: "video/webm".into(),
        name: None,
    });
    let mut input = vec![
        ModelInput::Compaction((
            provenance(),
            ModelCompaction {
                content: None,
                redacted_content: Some("checkpoint".into()),
                attestation: None,
            },
        )),
        ModelInput::TurnEnd(TurnEnd::Completed),
        ModelInput::User((MessageOrigin::Client, vec![file])),
        ModelInput::TurnEnd(TurnEnd::Interrupted),
        ModelInput::User((
            MessageOrigin::Client,
            vec![ContentBlock::Text("next".into())],
        )),
    ];
    let request = encode(&context(), &input).unwrap();
    assert_eq!(request["turnEnd"], json!({"reason": "completed"}));
    assert_eq!(request["messages"], json!([{"text": "next", "media": []}]));
    input.remove(3);
    let error = encode(&context(), &input).unwrap_err();
    assert_eq!(error.message, "unsupported agy attachment type");
}

#[test]
fn eager_tools_reserve_the_summary_field() {
    let mut context = context();
    context.tools[1].input_schema = json!({
        "type": "object",
        "properties": {"toolSummary": {"type": "string"}}
    })
    .to_string();
    let error = encode(&context, &[]).unwrap_err();
    assert!(error.message.contains("toolSummary"));
}

#[test]
fn reasoning_and_text_use_separate_preview_blocks() {
    let mut response = Response::default();
    let mut delta = |index, kind, text| {
        let frame = json!({"type": "delta", "index": index, "block": {"type": kind, "text": text}});
        response
            .push(frame.to_string().as_bytes(), &[], "agy:test", "native")
            .unwrap()
    };
    assert_matches!(delta(0, "reasoning", "one").as_slice(), [Chunk::ReasoningStart(0), Chunk::ReasoningDelta((0, text))] if text == "one");
    assert_matches!(delta(0, "reasoning", "two").as_slice(), [Chunk::ReasoningDelta((0, text))] if text == "two");
    assert_matches!(delta(1, "text", "answer").as_slice(), [Chunk::TextStart(1), Chunk::TextDelta((1, text))] if text == "answer");
}

#[test]
fn search_preview_is_a_provider_call() {
    let frame = json!({
        "type": "delta",
        "index": 1,
        "block": {"type": "search", "id": "one", "input": {"query": "squares"}}
    });
    let chunks = Response::default()
        .push(frame.to_string().as_bytes(), &[], "agy:test", "native")
        .unwrap();
    assert_matches!(chunks.as_slice(), [
        Chunk::ProviderToolCallStart((1, id, name)),
        Chunk::OutputEnd((1, ModelOutput::ProviderToolCall(call))),
    ] if id == "one" && name == "search_web" && call.payload == r#"{"query":"squares"}"#);
}

#[test]
fn text_is_not_a_blob_capability() {
    let text = ContentBlock::Text("fleet://blob/1".into());
    let input = [ModelInput::User((MessageOrigin::Client, vec![text]))];
    let request = encode(&context(), &input).unwrap();
    assert_eq!(
        request["messages"],
        json!([{"text": "fleet://blob/1", "media": []}])
    );
}

#[test]
fn foreign_tokens_request_a_rebuild() {
    let previous = ModelContinuation {
        token: "foreign".into(),
        provenance: provenance(),
    };
    let error = crate::request::encode(&context(), "agy:other", Some(previous), &[])
        .now_or_never()
        .unwrap()
        .unwrap_err();
    assert_matches!(error.kind, ModelsErrorKind::InvalidContinuation);
}
