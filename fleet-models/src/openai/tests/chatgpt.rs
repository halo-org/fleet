use super::*;

#[test]
fn generation_and_compaction_share_the_stateless_responses_contract() {
    let reasoning = json!({
        "type": "reasoning",
        "id": "rs_1",
        "summary": [],
        "encrypted_content": "thought",
    });
    let call = json!({
        "type": "function_call",
        "name": "read",
        "call_id": "call_1",
        "arguments": "{}",
        "status": "completed",
    });
    let checkpoint = json!({
        "type": "compaction",
        "id": "cmp_1",
        "encrypted_content": "checkpoint",
    });
    let http = TestHttp::new([
        response(&[reasoning.clone(), call.clone()], false),
        response(core::slice::from_ref(&checkpoint), false),
        response(&[message("Done.", None)], false),
    ]);
    let mut credentials = HeaderMap::new();
    credentials.insert(
        header::AUTHORIZATION,
        HeaderValue::from_static("Bearer test-token"),
    );
    credentials.insert("chatgpt-account-id", HeaderValue::from_static("workspace"));
    credentials.insert("session-id", HeaderValue::from_static("stale"));
    let models = OpenAiModels::chatgpt(http.clone(), credentials, "openai", Vec::new()).unwrap();
    let context = astra();
    let user =
        |text: &str| ModelInput::User(MessageOrigin::Client, vec![ContentBlock::Text(text.into())]);
    let mut input = vec![user("Read it.")];
    futures_executor::block_on(async {
        let chunks = models
            .generate(&context, None, &input)
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        let ModelResponseChunk::ResponseEnd(response) = chunks.last().unwrap() else {
            panic!()
        };
        assert_eq!(response.provenance.provider_id, "chatgpt:openai");
        assert!(response.continuation_token.is_none());
        assert_eq!(response.usage.cache_read, 4);
        input.push(ModelInput::Assistant(
            response.provenance.clone(),
            response.output.clone(),
        ));
        input.push(user("Just the title."));
        input.push(ModelInput::ToolResult(result("call_1", "Title")));
        let compacted = models
            .compact(&context, None, &input, Some("Keep the title."))
            .await
            .unwrap();
        assert_eq!(compacted.usage, response.usage);
        models
            .generate(&context, None, &compacted.input)
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
    });

    let developer = json!({ "type": "message", "role": "developer", "content": "Be helpful." });
    let message = |text: &str| {
        json!({
            "type": "message",
            "role": "user",
            "content": [{ "type": "input_text", "text": text }],
        })
    };
    let inputs = [
        json!([developer, message("Read it.")]),
        json!([
            developer, message("Read it."), reasoning, call, message("Just the title."),
            {
                "type": "function_call_output",
                "call_id": "call_1",
                "output": [{ "type": "input_text", "text": "Title" }],
            },
            { "type": "message", "role": "developer", "content": "Keep the title." },
            { "type": "compaction_trigger" },
        ]),
        json!([checkpoint, developer]),
    ];
    let requests = http.requests();
    assert_eq!(requests.len(), inputs.len());
    for (request, input) in requests.iter().zip(inputs) {
        assert_request(request, "Bearer test-token", "1", &input);
    }
}

fn astra() -> ModelContext {
    let mut context = context_with_prompt();
    context.model.name = "gpt-6.3-astra".into();
    context.model.config = serde_json::from_value(json!({
        "effort": "high",
        "speed": null,
        "tools": [{ "type": "web_search" }],
    }))
    .unwrap();
    context.tools.push(ModelTool {
        key: ToolKey::Tool("read".into()),
        description: None,
        input_schema: JsonObject::new(),
        is_async: false,
    });
    context
}

fn assert_request(request: &Request<Bytes>, authorization: &str, session: &str, input: &Value) {
    assert_eq!(request.method(), http::Method::POST);
    assert_eq!(request.uri(), "https://api.openai.com/v1/responses");
    let headers = request.headers();
    assert_eq!(headers.len(), 4);
    assert_eq!(headers[header::AUTHORIZATION], authorization);
    assert_eq!(headers["session-id"], session);
    assert_eq!(headers[header::CONTENT_TYPE], "application/json");
    assert_eq!(headers[header::ACCEPT], "text/event-stream");
    let body: Value = serde_json::from_slice(request.body()).unwrap();
    assert_eq!(
        body,
        json!({
            "model": "gpt-6.3-astra",
            "input": input,
            "tools": [
                { "type": "function", "name": "read", "parameters": {}, "strict": false },
                { "type": "web_search" },
            ],
            "reasoning": { "effort": "high", "summary": "auto" },
            "include": ["reasoning.encrypted_content"],
            "store": false,
            "stream": true,
        })
    );
}

#[test]
fn rejects_speed_and_stored_responses_before_sending() {
    let models = chatgpt(TestHttp::default());
    let mut context = astra();
    let continuation = ModelContinuation {
        token: "resp_1".into(),
        provenance: models.provenance(&context),
    };
    let error =
        futures_executor::block_on(models.compact(&context, Some(&continuation), &[], None))
            .unwrap_err();
    assert_eq!(error.kind(), ModelsErrorKind::InvalidContinuation);

    context
        .model
        .config
        .insert("speed".into(), json!("priority"));
    let error =
        futures_executor::block_on(models.generate(&context, None, &[]).try_collect::<Vec<_>>())
            .unwrap_err();
    assert_eq!(error.recovery(), Recovery::Never);
    let error = futures_executor::block_on(models.compact(&context, None, &[], None)).unwrap_err();
    assert_eq!(error.recovery(), Recovery::Never);
}

#[test]
fn incomplete_generation_cannot_commit_a_function_call() {
    let call = json!({
        "type": "function_call",
        "name": "read",
        "call_id": "call_1",
        "arguments": "{}",
        "status": "completed",
    });
    let models = chatgpt(TestHttp::new([response(&[call], true)]));
    let error =
        futures_executor::block_on(models.generate(&astra(), None, &[]).try_collect::<Vec<_>>())
            .unwrap_err();
    assert_eq!(error.kind(), ModelsErrorKind::Other);
}

#[test]
fn an_ineligible_plan_does_not_trigger_renewal() {
    let mut denied = json_response(
        StatusCode::FORBIDDEN,
        &json!({
            "error": { "code": "subscription_sharing_user_not_eligible" },
        }),
    );
    denied
        .headers_mut()
        .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    let credentials = RefreshingCredentials::new(true);
    let models =
        OpenAiModels::chatgpt(TestHttp::new([denied]), &credentials, "work", Vec::new()).unwrap();
    let error = futures_executor::block_on(
        models
            .generate(&context(), None, &[])
            .try_collect::<Vec<_>>(),
    )
    .unwrap_err();
    assert_eq!(error.recovery(), Recovery::Never);
    assert_eq!(credentials.challenges(), []);
}

#[test]
fn generation_keeps_the_agent_session_across_refresh_but_not_between_agents() {
    let http = TestHttp::new([
        rejection(StatusCode::UNAUTHORIZED, &[]),
        response(&[message("Done.", None)], false),
        response(&[message("Hi.", None)], false),
    ]);
    let credentials = RefreshingCredentials::new(true);
    let models = OpenAiModels::chatgpt(http.clone(), &credentials, "work", Vec::new()).unwrap();
    let mut context = astra();
    context.system_prompt.clear();
    for id in [42, 73] {
        context.agent_id = id.into();
        futures_executor::block_on(models.generate(&context, None, &[]).try_collect::<Vec<_>>())
            .unwrap();
    }

    let requests = http.requests();
    assert_eq!(requests.len(), 3);
    assert_request(&requests[0], "Bearer old", "42", &json!([]));
    assert_request(&requests[1], "Bearer new", "42", &json!([]));
    assert_request(&requests[2], "Bearer new", "73", &json!([]));
}

#[test]
fn refresh_retries_the_same_trigger_with_the_new_bearer() {
    let challenge = "Bearer error=\"invalid_token\"";
    let http = TestHttp::new([
        rejection(StatusCode::UNAUTHORIZED, &[challenge.as_bytes()]),
        response(
            &[json!({"type": "compaction", "encrypted_content": "saved"})],
            false,
        ),
    ]);
    let credentials = RefreshingCredentials::new(true);
    let models = OpenAiModels::chatgpt(http.clone(), &credentials, "work", Vec::new()).unwrap();
    let mut context = astra();
    context.system_prompt.clear();
    context.agent_id = 42.into();
    futures_executor::block_on(models.compact(&context, None, &[], None)).unwrap();

    let requests = http.requests();
    assert_eq!(credentials.challenges(), [Some(challenge.into())]);
    assert_eq!(requests.len(), 2);
    let input = json!([{ "type": "compaction_trigger" }]);
    assert_request(&requests[0], "Bearer old", "42", &input);
    assert_request(&requests[1], "Bearer new", "42", &input);
}

#[test]
fn plan_limits_honor_retry_after_and_capability_errors_name_the_parameter() {
    let mut limit = json_response(
        StatusCode::TOO_MANY_REQUESTS,
        &json!({
            "error": { "code": "subscription_sharing_usage_limit_exceeded" },
        }),
    );
    limit
        .headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from_static("30"));
    let unsupported = json_response(
        StatusCode::BAD_REQUEST,
        &json!({
            "error": {
                "code": "subscription_sharing_unsupported_capability",
                "param": "tools[1]",
                "message": "Not supported",
            },
        }),
    );
    let models =
        chatgpt(TestHttp::new([limit, unsupported])).with_clock(|| Timestamp::from(1_000_000));
    let error =
        futures_executor::block_on(models.compact(&context(), None, &[], None)).unwrap_err();
    assert_eq!(error.recovery(), Recovery::At(1_030_000.into()));
    let error =
        futures_executor::block_on(models.compact(&context(), None, &[], None)).unwrap_err();
    assert_eq!(error.recovery(), Recovery::Never);
    assert!(error.to_string().contains("tools[1]: Not supported"));
}

#[test]
fn subscription_errors_survive_admission_and_streaming() {
    for (code, status, recovery) in [
        (
            "subscription_sharing_user_not_eligible",
            StatusCode::FORBIDDEN,
            Recovery::Never,
        ),
        (
            "subscription_sharing_usage_limit_exceeded",
            StatusCode::TOO_MANY_REQUESTS,
            Recovery::Never,
        ),
        (
            "subscription_sharing_usage_unavailable",
            StatusCode::SERVICE_UNAVAILABLE,
            Recovery::Unknown,
        ),
    ] {
        let failure = json!({ "error": { "code": code, "message": "Plan error" } });
        let failed = json!({ "type": "response.failed", "response": failure });
        let http = TestHttp::new([
            json_response(status, &failure),
            sse(&[
                json!({
                    "type": "response.output_item.added",
                    "output_index": 0,
                    "item": message("Partial", None),
                }),
                failed.clone(),
            ]),
            sse(&[
                json!({
                    "type": "response.output_item.done",
                    "output_index": 0,
                    "item": {
                        "type": "compaction",
                        "status": "incomplete",
                        "encrypted_content": "partial",
                    },
                }),
                failed,
            ]),
        ]);
        let models = chatgpt(http);
        let generate = || {
            futures_executor::block_on(
                models
                    .generate(&context(), None, &[])
                    .try_collect::<Vec<_>>(),
            )
            .unwrap_err()
        };
        let admission = generate();
        assert!(admission.to_string().contains("request-test"));
        assert!(admission.to_string().contains(&status.to_string()));
        let stream = generate();
        let compact =
            futures_executor::block_on(models.compact(&context(), None, &[], None)).unwrap_err();
        for error in [admission, stream, compact] {
            assert_eq!(error.recovery(), recovery);
            assert!(error.to_string().contains(code));
            assert!(error.to_string().contains("Plan error"));
        }
    }
}
