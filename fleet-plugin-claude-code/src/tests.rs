use crate::{
    ModelsErrorKind,
    bindings::fleet::providers::types::{
        AgentId, Configured, ModelCompaction, ModelContext, ModelContinuation, ModelInput,
        ModelOutput, ModelProvenance, ModelProviderToolCall, ModelRefusal, ModelResponseChunk,
        ModelTool, ToolKey, TurnEnd,
    },
    response::Response,
};
use core::assert_matches;
use futures_util::FutureExt as _;
use serde_json::{Value, json};

fn context() -> ModelContext {
    ModelContext {
        agent_id: AgentId { high: 0, low: 1 },
        model: Configured {
            name: "claude-test".into(),
            config: "{}".into(),
        },
        system_prompt: "test".into(),
        tools: vec![],
        role_extensions: "{}".into(),
    }
}

fn provenance() -> ModelProvenance {
    ModelProvenance {
        model_id: "other".into(),
        provider_id: "foreign".into(),
    }
}

#[test]
fn only_web_search_is_opt_in() {
    let request = |config: Value, instructions| {
        let mut context = context();
        context.model.config = config.to_string();
        crate::input::request(&context, "claude:test", "{}", None, &[], instructions)
            .now_or_never()
            .unwrap()
            .map(|bytes| serde_json::from_slice::<Value>(&bytes).unwrap())
    };
    let search = json!({"tools": [{"type": "web_search"}]});
    let enabled = request(search.clone(), None).unwrap();
    let summary = request(search, Some("Summarize")).unwrap();
    assert_eq!(enabled["web_search"], true);
    assert_eq!(summary["web_search"], false);
    for config in [json!({}), json!({"tools": null}), json!({"tools": []})] {
        let disabled = request(config, None).unwrap();
        assert_eq!(disabled["web_search"], false);
    }
    for config in [
        json!({"tools": [{"type": "web_fetch"}]}),
        json!({"tools": [{"type": "web_search", "extra": true}]}),
        json!({"tools": [{"type": "web_search"}, {"type": "web_search"}]}),
        json!({"tools": ["Bash"]}),
        json!({"allowedTools": ["WebFetch"]}),
    ] {
        request(config, None).unwrap_err();
    }
}

#[test]
fn foreign_state_requires_rebuilding() {
    let context = context();
    let previous = ModelContinuation {
        provenance: provenance(),
        token: "private".into(),
    };
    let error = crate::input::request(&context, "claude:test", "{}", Some(previous), &[], None)
        .now_or_never()
        .unwrap()
        .unwrap_err();
    assert_eq!(error.kind, ModelsErrorKind::InvalidContinuation);

    let checkpoint = ModelCompaction {
        content: None,
        redacted_content: Some("private".into()),
        attestation: None,
    };
    let input = [ModelInput::Compaction((provenance(), checkpoint))];
    let error = crate::input::request(&context, "claude:test", "{}", None, &input, None)
        .now_or_never()
        .unwrap()
        .unwrap_err();
    assert_eq!(error.kind, ModelsErrorKind::InvalidCompaction);
}

#[test]
fn reconstruction_omits_opaque_history() {
    let output = vec![
        ModelOutput::Opaque("private".into()),
        ModelOutput::ProviderToolCall(ModelProviderToolCall {
            call_id: "search1".into(),
            name: "search".into(),
            content: Some("found".into()),
            payload: "private".into(),
        }),
    ];
    let input = [
        ModelInput::Assistant((provenance(), output)),
        ModelInput::TurnEnd(TurnEnd::ToolRequested),
        ModelInput::TurnEnd(TurnEnd::Interrupted),
        ModelInput::TurnEnd(TurnEnd::Refused(ModelRefusal {
            message: "private".into(),
            provenance: provenance(),
            usage: None,
        })),
    ];
    let request = crate::input::request(&context(), "claude:test", "{}", None, &input, None)
        .now_or_never()
        .unwrap()
        .unwrap();
    let request: Value = serde_json::from_slice(&request).unwrap();
    assert_eq!(
        request["input"],
        json!([{
            "kind": "assistant",
            "output": [{"provider_tool": "search", "call": "search1", "content": "found"}],
        }, {"kind": "refused"}])
    );
}

#[test]
fn proposals_use_the_offered_key_and_async_flag() {
    let tools = [ModelTool {
        key: ToolKey::Toolkit(("math".into(), "sum".into())),
        description: None,
        input_schema: r#"{"type":"object"}"#.into(),
        is_async: true,
    }];
    let mut response = Response::default();
    let frame = br#"{"type":"tool_use","id":"one","tool":0,"input":{"n":2}}"#;
    let chunk = response.push(frame, &tools, "test").unwrap().unwrap();
    let ModelResponseChunk::OutputEnd((0, ModelOutput::ToolCall(call))) = chunk else {
        panic!("expected a tool call")
    };
    assert_matches!(call.tool, ToolKey::Toolkit((kit, name)) if kit == "math" && name == "sum");
    assert!(call.is_async);
    assert_eq!(call.id, "one");
    assert_eq!(call.input, r#"{"n":2}"#);
    response.finish().unwrap_err();
}
