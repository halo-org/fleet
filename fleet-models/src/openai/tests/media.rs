use super::*;
use fleet_core::Attachment;
use fleet_store::Store;

fn media(store: &Store, media_type: &str, bytes: &[u8]) -> ContentBlock {
    let blob_id = futures_executor::block_on(async {
        store
            .create_upload(1, media_type, bytes.len() as u64)
            .await
            .unwrap();
        store.append_upload(1, 0, bytes).await.unwrap();
        store.complete_upload(1).await.unwrap()
    });
    ContentBlock::Attachment(Attachment {
        blob_id,
        media_type: media_type.into(),
        name: Some("clip".into()),
    })
}

fn hosted_reads() -> [Value; 4] {
    let call = json!({
        "type": "video_metadata_call",
        "execution": "server",
        "id": "vmc_1",
        "call_id": "meta",
        "file_id": "file-one",
    });
    let output = json!({
        "type": "video_metadata_call_output",
        "execution": "server",
        "id": "vmco_1",
        "call_id": "meta",
        "output": {"duration_seconds": 0.2, "width": 16, "height": 16, "has_audio": false},
    });
    let read = json!({
        "type": "video_read_call",
        "execution": "server",
        "id": "vrc_1",
        "call_id": "read",
        "file_id": "file-one",
    });
    let samples = json!({
        "type": "video_read_call_output",
        "execution": "server",
        "id": "vrco_1",
        "call_id": "read",
        "output": [{"type": "input_image", "image_url": "data:image/jpeg;base64,AAAA"}],
    });
    [call, output, read, samples]
}

#[test]
fn hosted_video_coexists_with_functions_and_replaces_expired_files() {
    let store = Store::memory().unwrap();
    let bytes = include_bytes!("../../../../fleet-store/tests/fixtures/video.mp4");
    let video = media(&store, "video/mp4", bytes);
    let input = ModelInput::User(MessageOrigin::Client, vec![video.clone(), video]);
    let [call, output, read, samples] = hosted_reads();
    let answer = || response(&[message("OK", None)], false);
    let http = TestHttp::new([
        json_response(StatusCode::OK, &json!({"id":"file-one"})),
        response(
            &[
                call.clone(),
                output.clone(),
                read.clone(),
                samples,
                message("Blue.", None),
            ],
            false,
        ),
        json_response(StatusCode::OK, &json!({"id":"file-one"})),
        answer(),
        json_response(StatusCode::NOT_FOUND, &json!({})),
        json_response(StatusCode::OK, &json!({"id":"file-two"})),
        answer(),
        answer(),
    ]);
    let models = codex(http.clone()).with_blobs(store.clone());
    let mut context = context();
    context.model.name = "gpt-6.3-astra".into();
    context.tools.push(ModelTool {
        key: ToolKey::Tool("read".into()),
        description: None,
        is_async: false,
        input_schema: JsonObject::new(),
    });
    futures_executor::block_on(async {
        let chunks = models
            .generate(&context, None, core::slice::from_ref(&input))
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        let Some(ModelResponseChunk::ResponseEnd(response)) = chunks.last() else {
            panic!("expected response")
        };
        let history = [
            input,
            ModelInput::Assistant(response.provenance.clone(), response.output.clone()),
        ];
        for _ in 0..2 {
            models
                .generate(&context, None, &history)
                .try_collect::<Vec<_>>()
                .await
                .unwrap();
        }
        store.delete_upload(1).await.unwrap();
        models
            .generate(&context, None, &history)
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
    });
    let requests = http.requests();
    let body = |i: usize| serde_json::from_slice::<Value>(requests[i].body()).unwrap();
    assert_eq!(requests[0].uri().path(), "/backend-api/codex/files");
    assert!(
        requests[0]
            .body()
            .windows(bytes.len())
            .any(|window| window == bytes)
    );
    assert_eq!(body(1)["tools"][0]["type"], "function");
    assert_eq!(
        body(1)["tools"][1],
        json!({"type":"video_read","execution":"server"})
    );
    assert!(body(1).get("parallel_tool_calls").is_none());
    assert_eq!(requests[2].method(), http::Method::GET);
    assert_eq!(body(3)["input"][2], call);
    assert_eq!(body(3)["input"][3], output);
    assert_eq!(body(3)["input"][4], read);
    assert!(body(3)["input"][5]["output"].is_string());
    assert!(!body(3).to_string().contains("base64"));
    assert_eq!(body(6)["input"][1]["content"][1]["file_id"], "file-two");
    assert_eq!(body(6)["input"][2]["file_id"], "file-two");
    assert!(!body(7).to_string().contains("file-"));
    assert_eq!(body(7)["tools"].as_array().unwrap().len(), 1);
}

#[test]
fn unread_videos_reuse_the_latest_upload() {
    let store = Store::memory().unwrap();
    let mut bytes = include_bytes!("../../../../fleet-store/tests/fixtures/video.mp4").to_vec();
    let atom = b"free\r\n--fleet-multipart-video\r\n";
    bytes.extend_from_slice(&u32::try_from(4 + atom.len()).unwrap().to_be_bytes());
    bytes.extend_from_slice(atom);
    let video = media(&store, "video/mp4", &bytes);
    let input = [ModelInput::User(MessageOrigin::Client, vec![video])];
    let answer = || response(&[message("OK", None)], false);
    let http = TestHttp::new([
        json_response(StatusCode::OK, &json!({"id": "file-one"})),
        answer(),
        json_response(StatusCode::NOT_FOUND, &json!({})),
        json_response(StatusCode::OK, &json!({"id": "file-two"})),
        answer(),
        json_response(StatusCode::OK, &json!({"id": "file-two"})),
        answer(),
    ]);
    let models = models(http.clone()).with_blobs(store);
    let mut context = context();
    context.model.name = "gpt-6.3-astra".into();
    futures_executor::block_on(async {
        for _ in 0..3 {
            models
                .generate(&context, None, &input)
                .try_collect::<Vec<_>>()
                .await
                .unwrap();
        }
    });
    let requests = http.requests();
    let content_type = requests[0].headers()["content-type"].to_str().unwrap();
    let (_, boundary) = content_type.split_once("boundary=").unwrap();
    assert!(
        !bytes
            .windows(boundary.len())
            .any(|part| part == boundary.as_bytes())
    );
    assert_eq!(requests[2].uri().path(), "/v1/files/file-one");
    assert_eq!(requests[5].method(), http::Method::GET);
    assert_eq!(requests[5].uri().path(), "/v1/files/file-two");
}

#[test]
fn codex_without_a_files_endpoint_keeps_the_reference() {
    let store = Store::memory().unwrap();
    let bytes = include_bytes!("../../../../fleet-store/tests/fixtures/video.mp4");
    let video = media(&store, "video/mp4", bytes);
    let input = [ModelInput::User(MessageOrigin::Client, vec![video])];
    let http = TestHttp::new([
        json_response(StatusCode::NOT_FOUND, &json!({})),
        response(&[message("OK", None)], false),
    ]);
    let models = codex(http.clone()).with_blobs(store);
    let mut context = context();
    context.model.name = "gpt-6.3-astra".into();
    futures_executor::block_on(
        models
            .generate(&context, None, &input)
            .try_collect::<Vec<_>>(),
    )
    .unwrap();
    let requests = http.requests();
    let body = core::str::from_utf8(requests[1].body()).unwrap();
    assert!(body.contains("fleet://blob/"));
    assert!(body.contains("by reference only"));
    assert!(!body.contains("video_read"));
    assert!(!body.contains("input_video_reference"));
}

#[test]
fn compacted_tool_audio_reloads_the_original_blob() {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    let bytes = include_bytes!("../../../../fleet-store/tests/fixtures/audio.wav");
    let store = Store::memory().unwrap();
    let mut tool = result("read", "Recording");
    tool.output.content.push(media(&store, "audio/wav", bytes));
    let input = [ModelInput::ToolResult(tool)];
    let audio = json!({
        "type": "input_audio",
        "audio_url": format!("data:audio/wav;base64,{}", STANDARD.encode(bytes)),
    });
    let http = TestHttp::new([
        json_response(
            StatusCode::OK,
            &json!({
                "output": [{"type": "message", "role": "user", "content": [audio]}],
                "usage": {"input_tokens": 10, "output_tokens": 5},
            }),
        ),
        response(&[message("OK", None)], false),
    ]);
    let models = models(http.clone()).with_blobs(store);
    let mut context = context();
    context.model.name = "gpt-6.3-astra".into();
    futures_executor::block_on(async {
        let compacted = models.compact(&context, None, &input, None).await.unwrap();
        let ModelInput::Compaction(_, state) = &compacted.input[0] else {
            panic!("expected compaction")
        };
        let state = state.redacted_content.as_ref().unwrap();
        assert!(state.contains("fleet://blob/"));
        assert!(!state.contains("base64"));
        models
            .generate(&context, None, &compacted.input)
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
    });
    let requests = http.requests();
    let compact: Value = serde_json::from_slice(requests[0].body()).unwrap();
    let replay: Value = serde_json::from_slice(requests[1].body()).unwrap();
    assert_eq!(compact["input"][0]["type"], "function_call_output");
    assert_eq!(compact["input"][1]["content"][0], audio);
    assert_eq!(replay["input"][0]["content"][0], audio);
}

#[test]
fn audio_is_inline_for_astra_but_a_reference_after_a_model_switch() {
    let store = Store::memory().unwrap();
    let audio = media(
        &store,
        "audio/wav",
        include_bytes!("../../../../fleet-store/tests/fixtures/audio.wav"),
    );
    let input = [ModelInput::User(MessageOrigin::Client, vec![audio])];
    let http = TestHttp::new([
        response(&[message("OK", None)], false),
        response(&[message("OK", None)], false),
    ]);
    let models = models(http.clone()).with_blobs(store);
    let mut context = context();
    for model in ["gpt-6.3-astra", "other"] {
        context.model.name = model.into();
        futures_executor::block_on(
            models
                .generate(&context, None, &input)
                .try_collect::<Vec<_>>(),
        )
        .unwrap();
    }
    let requests = http.requests();
    let native: Value = serde_json::from_slice(requests[0].body()).unwrap();
    let fallback: Value = serde_json::from_slice(requests[1].body()).unwrap();
    let part = &native["input"][0]["content"][1];
    assert_eq!(part["type"], "input_audio");
    assert!(
        part["audio_url"]
            .as_str()
            .unwrap()
            .starts_with("data:audio/wav;base64,")
    );
    assert!(fallback.to_string().contains("fleet://blob/"));
    assert!(fallback.to_string().contains("clip"));
    assert!(!fallback.to_string().contains("base64"));
}
