use super::*;

fn astra() -> ModelContext {
    let mut context = context();
    context.model.name = "gpt-6.3-astra".into();
    context.model.config = serde_json::from_value(json!({
        "effort": "persistent",
        "tools": [{ "type": "web_search" }],
    }))
    .unwrap();
    context
}

fn deadline() -> Value {
    json!({
        "type": "reasoning_deadline",
        "id": "rd_1",
        "reason": "activated",
        "deadline": "2026-12-08T14:00:00Z",
    })
}

#[test]
fn replays_timing_items_in_place_across_commentary_and_tool_results() {
    let first = [deadline(), message("Checking.", Some("commentary"))];
    let second = [
        json!({ "type": "clock_call", "id": "cc_1", "call_id": "time" }),
        json!({
            "type": "current_time_reminder", "id": "ctr_1",
            "current_time": "2026-12-07T14:00:00Z",
        }),
        json!({
            "type": "clock_call_output", "id": "cco_1", "call_id": "time",
            "output": "2026-12-07T14:20:00Z",
        }),
        json!({
            "type": "function_call", "call_id": "run", "name": "run",
            "arguments": "{}", "status": "completed",
        }),
    ];
    let http = TestHttp::new([response(&first, false), response(&second, false)]);
    let mut context = astra();
    context.tools.push(ModelTool {
        key: ToolKey::Tool("run".into()),
        description: None,
        input_schema: JsonObject::new(),
        is_async: false,
    });
    let provider = models(http.clone());
    let mut chunks = futures_executor::block_on(
        provider
            .generate(&context, None, &[])
            .try_collect::<Vec<_>>(),
    )
    .unwrap();
    let Some(ModelResponseChunk::ResponseEnd(response)) = chunks.pop() else {
        panic!("expected response end");
    };
    assert_matches!(chunks.first(), Some(ModelResponseChunk::TextStart(1)));
    assert_matches!(
        response.output.as_slice(),
        [
            ModelOutput::Opaque(_),
            ModelOutput::Text(_),
            ModelOutput::ProviderToolCall(_),
            ModelOutput::Opaque(_),
            ModelOutput::Opaque(_),
            ModelOutput::ToolCall(_),
        ]
    );
    let requests = http.requests();
    let request: Value = serde_json::from_slice(requests[0].body()).unwrap();
    let next: Value = serde_json::from_slice(requests[1].body()).unwrap();
    assert_eq!(
        request["reasoning"],
        json!({
            "summary": "auto",
            "experimental": { "persistent": { "deadline": "24h" } },
        })
    );
    assert_eq!(request["tools"][0]["type"], "function");
    assert_eq!(request["tools"][1]["type"], "web_search");
    assert_eq!(request["tools"][2], json!({ "type": "clock" }));
    assert_eq!(next["tools"], request["tools"]);
    assert_eq!(next["reasoning"], request["reasoning"]);
    assert_eq!(next["input"], json!(first));

    let history = [
        ModelInput::Assistant(response.provenance, response.output),
        ModelInput::ToolResult(result("run", "Done")),
    ];
    let provider = models(TestHttp::default());
    let (replay, _) = provider.request(&context, None, &history).unwrap();
    assert_eq!(
        replay.input[..6],
        [first.as_slice(), second.as_slice()].concat()
    );
    assert_eq!(replay.input[6]["type"], "function_call_output");

    context.model.config.clear();
    let (fixed, _) = provider.request(&context, None, &history).unwrap();
    assert_eq!(
        fixed.input,
        [first[1].clone(), second[3].clone(), replay.input[6].clone()]
    );
}

#[test]
fn persistent_requests_require_stateless_replay() {
    let context = astra();
    let http = TestHttp::new([response(
        &[deadline(), message("Done.", Some("final_answer"))],
        false,
    )]);
    let config = OpenAiConfig {
        store: true,
        ..Default::default()
    };
    let provider = OpenAiModels::new(http.clone(), HeaderMap::new(), config).unwrap();
    let continuation = ModelContinuation {
        provenance: provider.provenance(&context),
        token: "resp_previous".into(),
    };

    let generate = |continuation| {
        futures_executor::block_on(
            provider
                .generate(&context, continuation, &[])
                .try_collect::<Vec<_>>(),
        )
    };
    let error = generate(Some(&continuation)).unwrap_err();
    assert_eq!(error.kind(), ModelsErrorKind::InvalidContinuation);
    let chunks = generate(None).unwrap();
    let ModelResponseChunk::ResponseEnd(response) = chunks.last().unwrap() else {
        panic!("expected response end");
    };
    assert_eq!(response.continuation_token, None);
    let request: Value = serde_json::from_slice(http.requests()[0].body()).unwrap();
    assert_eq!(request["store"], false);
}

#[test]
fn persistent_checkpoints_require_persistent_replay() {
    let window = json!([
        { "type": "compaction", "encrypted_content": "saved" },
        deadline(),
    ]);
    let http = TestHttp::new([json_response(
        StatusCode::OK,
        &json!({
            "output": window,
            "usage": { "input_tokens": 30, "output_tokens": 10 },
        }),
    )]);
    let provider = models(http.clone());
    let mut context = astra();
    let checkpoint =
        futures_executor::block_on(provider.compact(&context, None, &[], None)).unwrap();
    let compact: Value = serde_json::from_slice(http.requests()[0].body()).unwrap();
    let (request, _) = provider.request(&context, None, &checkpoint.input).unwrap();
    let request = serde_json::to_value(request).unwrap();
    assert_eq!(request["input"], window);
    assert_eq!(request["tools"], compact["tools"]);
    assert_eq!(request["reasoning"], compact["reasoning"]);

    context.model.config.clear();
    let error = futures_executor::block_on(
        provider
            .generate(&context, None, &checkpoint.input)
            .try_collect::<Vec<_>>(),
    )
    .unwrap_err();
    assert_eq!(error.kind(), ModelsErrorKind::InvalidCompaction);
}

#[test]
fn only_explicit_deadline_errors_stall_the_agent() {
    let expired = || {
        sse(&[json!({
            "type": "response.incomplete",
            "response": { "incomplete_details": { "reason": "reasoning_deadline_exceeded" } },
        })])
    };
    let http = TestHttp::new([
        expired(),
        json_response(
            StatusCode::BAD_REQUEST,
            &json!({
                "error": { "code": "reasoning_deadline_exceeded" },
            }),
        ),
        json_response(
            StatusCode::BAD_REQUEST,
            &json!({
                "error": { "code": "validation_error" },
            }),
        ),
    ]);
    let provider = models(http);
    for expected in [Recovery::Never, Recovery::Never, Recovery::Unknown] {
        let error = futures_executor::block_on(
            provider
                .generate(&astra(), None, &[])
                .try_collect::<Vec<_>>(),
        )
        .unwrap_err();
        assert_eq!(error.recovery(), expected);
    }

    let provider = codex(TestHttp::new([expired()]));
    let error =
        futures_executor::block_on(provider.compact(&astra(), None, &[], None)).unwrap_err();
    assert_eq!(error.recovery(), Recovery::Never);
}

#[test]
fn only_replays_timing_from_the_same_provider() {
    let context = astra();
    let provider = models(TestHttp::default());
    let input = |source| {
        [ModelInput::Assistant(
            source,
            vec![
                ModelOutput::Text("Done".into()),
                ModelOutput::Opaque(
                    json!({ "type": "configuration_update", "id": "invalid" }).to_string(),
                ),
            ],
        )]
    };
    let mut source = provider.provenance(&context);
    let error = futures_executor::block_on(
        provider
            .generate(&context, None, &input(source.clone()))
            .try_collect::<Vec<_>>(),
    )
    .unwrap_err();
    assert_eq!(error.kind(), ModelsErrorKind::Other);

    source.provider_id = "other".into();
    let (request, _) = provider.request(&context, None, &input(source)).unwrap();
    assert_eq!(request.input, [message("Done", Some("final_answer"))]);
}

#[test]
fn codex_requests_persistent_reasoning_for_compaction_and_generation() {
    let checkpoint = json!({ "type": "compaction", "encrypted_content": "saved" });
    let http = TestHttp::new([
        response(core::slice::from_ref(&checkpoint), false),
        response(&[message("Done.", Some("final_answer"))], false),
    ]);
    let provider = codex(http.clone());
    let context = astra();
    let input = [ModelInput::Assistant(
        provider.provenance(&context),
        vec![ModelOutput::Opaque(deadline().to_string())],
    )];

    futures_executor::block_on(async {
        let compacted = provider
            .compact(&context, None, &input, None)
            .await
            .unwrap();
        provider
            .generate(&context, None, &compacted.input)
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
    });

    let requests = http.requests();
    let compact: Value = serde_json::from_slice(requests[0].body()).unwrap();
    let generate: Value = serde_json::from_slice(requests[1].body()).unwrap();
    assert_eq!(
        compact["input"],
        json!([deadline(), { "type": "compaction_trigger" }])
    );
    assert_eq!(generate["input"], json!([checkpoint]));
    for request in [compact, generate] {
        assert_eq!(
            request["reasoning"]["experimental"]["persistent"]["deadline"],
            "24h"
        );
        assert_eq!(request["tools"], json!([{ "type": "web_search" }]));
    }
}

#[test]
fn rejects_persistent_on_other_models() {
    let mut context = astra();
    context.model.name = "other".into();
    for provider in [models(TestHttp::default()), codex(TestHttp::default())] {
        let error = futures_executor::block_on(
            provider
                .generate(&context, None, &[])
                .try_collect::<Vec<_>>(),
        )
        .unwrap_err();
        assert_eq!(error.recovery(), Recovery::Never);
    }
}
