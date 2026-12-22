use crate::{
    ModelContext, ModelContinuation, ModelInput, ModelResponseChunk as Chunk, ModelsErrorKind,
    Recovery,
    bindings::fleet::providers::types::{
        AgentId, Configured, ContentBlock, MessageOrigin, ModelCompaction, ModelOutput,
        ModelProvenance, ModelTool, ToolKey, ToolOutput, ToolResult,
    },
    response::Response,
};
use core::assert_matches;
use futures_util::FutureExt as _;
use serde_json::{Value, json};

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
fn callbacks_can_only_select_offered_tools() {
    let context = context();
    let bytes = crate::request::encode(&context, "agy:test", None, &[])
        .now_or_never()
        .unwrap()
        .unwrap();
    let request: Value = serde_json::from_slice(&bytes).unwrap();
    let tools = request["context"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["mcp"]["name"], "kit__find");
    let frame = |index| {
        json!({
            "type": "segment",
            "text": "",
            "token": "checkpoint",
            "call": {"index": index, "id": "unique", "input": {"query": true}},
            "usage": {"input": 5, "output": 3, "context": 8, "cache_read": 2, "cache_write": 1},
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
    assert_eq!(step.usage.cache_write, 1);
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
    let bytes = crate::request::encode(&context, "agy:test", None, &input)
        .now_or_never()
        .unwrap()
        .unwrap();
    let request: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(request["token"], "checkpoint");
    assert_eq!(request["messages"], json!(["first", "second"]));
    assert_eq!(request["result"]["text"], "background data");
    input.push(ModelInput::ToolResult(result));
    let error = crate::request::encode(&context, "agy:test", None, &input)
        .now_or_never()
        .unwrap()
        .unwrap_err();
    assert_matches!(error.recovery, Recovery::Never);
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
