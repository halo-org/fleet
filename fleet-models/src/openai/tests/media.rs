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

use Decoder::{Samples, Unavailable};

#[derive(Debug)]
enum Decoder {
    Samples,
    Unavailable,
}

#[derive(Debug)]
struct NoDecoder;

impl core::fmt::Display for NoDecoder {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("no decoder")
    }
}

impl core::error::Error for NoDecoder {}

impl fleet_core::Error<fleet_kit::MediaErrorKind> for NoDecoder {
    fn kind(&self) -> fleet_kit::MediaErrorKind {
        fleet_kit::MediaErrorKind::Unavailable
    }
}

impl fleet_kit::Media for Decoder {
    type Error = NoDecoder;

    fn inspect(
        &self,
        _: fleet_core::BlobId,
    ) -> impl Future<Output = Result<fleet_kit::MediaInfo, NoDecoder>> + Send {
        if matches!(self, Unavailable) {
            return core::future::ready(Err(NoDecoder));
        }
        core::future::ready(Ok(fleet_kit::MediaInfo {
            duration: core::time::Duration::from_secs(2),
            video: Some(fleet_kit::VideoInfo {
                size: fleet_kit::ImageDimensions {
                    width: 16,
                    height: 16,
                },
                fps: Some(25.0),
            }),
            audio: None,
        }))
    }

    fn extract(
        &self,
        _: fleet_core::BlobId,
        request: fleet_kit::Extraction,
    ) -> impl Future<Output = Result<fleet_kit::ExtractedMedia, NoDecoder>> + Send {
        assert_matches!(request.output, fleet_kit::MediaOutput::Images(_));
        core::future::ready(Ok(fleet_kit::ExtractedMedia {
            images: vec![fleet_kit::TimedImage {
                timestamp: request.start,
                bytes: vec![1, 2, 3],
            }],
            audio: None,
        }))
    }
}

fn video(store: &Store) -> ContentBlock {
    media(
        store,
        "video/mp4",
        include_bytes!("../../../../fleet-store/tests/fixtures/video.mp4"),
    )
}

#[test]
fn read_preserves_the_tool_list_and_replays_native_observations() {
    let store = Store::memory().unwrap();
    let attachment = video(&store);
    let ContentBlock::Attachment(file) = &attachment else {
        unreachable!()
    };
    let source = fleet_kit::blob_uri(file.blob_id);
    let metadata = json!({
        "type": "video_metadata_call", "execution": "client", "video_id": source,
        "id": "vmc_1", "call_id": "metadata"
    });
    let read = json!({
        "type": "video_read_call", "execution": "client", "video_id": source,
        "id": "vrc_1", "call_id": "sample", "status": "completed",
        "start_seconds": 0.5, "end_seconds": 4, "compression": 0.05,
        "modalities": ["frames", "audio"], "frames": {"fps": 2}
    });
    let http = TestHttp::new([
        response(
            &[json!({"type":"function_call", "call_id":"read", "name":"read", "arguments":"{}"})],
            false,
        ),
        response(core::slice::from_ref(&metadata), false),
        response(core::slice::from_ref(&read), false),
        response(&[message("Blue", None)], false),
        response(&[message("Still blue", None)], false),
        response(&[message("Deleted", None)], false),
    ]);
    let models = codex(http.clone())
        .with_blobs(store.clone())
        .with_media(Samples);
    let mut context = context_with_prompt();
    context.model.name = "gpt-6.3-astra".into();
    context.tools.push(ModelTool {
        key: ToolKey::Tool("read".into()),
        description: None,
        input_schema: JsonObject::new(),
        is_async: false,
    });
    let mut input = vec![ModelInput::User(
        MessageOrigin::Client,
        vec![ContentBlock::Text("Inspect".into())],
    )];
    futures_executor::block_on(async {
        for turn in 0..4 {
            let chunks = models
                .generate(&context, None, &input)
                .try_collect::<Vec<_>>()
                .await
                .unwrap();
            let Some(ModelResponseChunk::ResponseEnd(response)) = chunks.last() else {
                panic!("expected response")
            };
            if turn == 1 {
                assert_eq!(response.usage.input, 24);
                assert_eq!(response.usage.context, 11);
                assert!(!format!("{:?}", response.output).contains("base64"));
            }
            input.push(ModelInput::Assistant(
                response.provenance.clone(),
                response.output.clone(),
            ));
            if turn == 0 {
                let mut tool = result("read", "clip.mp4");
                tool.output.content.push(attachment.clone());
                input.push(ModelInput::ToolResult(tool));
            } else if turn == 2 {
                store.delete_upload(1).await.unwrap();
            }
        }
    });
    let requests = http.requests();
    let body = |i: usize| serde_json::from_slice::<Value>(requests[i].body()).unwrap();
    assert_eq!(
        body(0)["tools"][1],
        json!({"type":"video_read","execution":"client"})
    );
    assert_eq!(body(0)["tools"], body(3)["tools"]);
    assert_eq!(body(1)["input"][3]["type"], "function_call_output");
    assert_eq!(body(1)["input"][4]["content"][0]["video_id"], source);
    let answer = body(3);
    assert_eq!(answer["input"][5], metadata);
    assert_eq!(answer["input"][6]["output"]["has_audio"], false);
    assert_eq!(answer["input"][7], read);
    assert_eq!(
        answer["input"][8],
        json!({
            "type":"video_read_call_output", "execution":"client", "call_id":"sample", "status":"completed",
            "output":{"frames":[{"timestamp_seconds":0.5,"image_url":"data:image/jpeg;base64,AQID"}]}
        })
    );
    let replay = body(4);
    assert!(
        replay["input"]
            .as_array()
            .unwrap()
            .starts_with(answer["input"].as_array().unwrap())
    );
    assert!(!body(5).to_string().contains("base64"));
}

#[test]
fn a_video_id_is_not_authority_to_read_a_blob() {
    let store = Store::memory().unwrap();
    let ContentBlock::Attachment(file) = video(&store) else {
        unreachable!()
    };
    let source = fleet_kit::blob_uri(file.blob_id);
    let http = TestHttp::new([
        response(
            &[json!({
                "type": "video_metadata_call",
                "execution": "client",
                "id": "vmc_1",
                "call_id": "metadata",
                "video_id": source,
            })],
            false,
        ),
        response(&[message("Not attached", None)], false),
    ]);
    let models = models(http.clone()).with_blobs(store).with_media(Samples);
    let mut context = context();
    context.model.name = "gpt-6.3-astra".into();
    let input = [ModelInput::User(
        MessageOrigin::Client,
        vec![ContentBlock::Text(source)],
    )];
    futures_executor::block_on(
        models
            .generate(&context, None, &input)
            .try_collect::<Vec<_>>(),
    )
    .unwrap();
    let body: Value = serde_json::from_slice(http.requests()[1].body()).unwrap();
    assert!(body["input"][2]["output"].is_string());
}

#[test]
fn replay_skips_hosted_reads_and_preserves_client_diagnostics() {
    let http = TestHttp::new([response(&[message("ok", None)], false)]);
    let models = models(http.clone()).with_media(Samples);
    let mut context = context();
    context.model.name = "gpt-6.3-astra".into();
    let call = |id: &str, item: Value| {
        ModelOutput::ProviderToolCall(ModelProviderToolCall {
            call_id: id.into(),
            name: "video_read".into(),
            content: None,
            payload: item.to_string(),
        })
    };
    let input = [ModelInput::Assistant(
        models.provenance(&context),
        vec![
            call(
                "old",
                json!({"id": "old", "type": "video_read_call", "execution": "server", "file_id": "file"}),
            ),
            call(
                "out",
                json!({"id": "out", "type": "video_read_call_output", "execution": "server"}),
            ),
            call(
                "new",
                json!({
                    "id": "new", "type": "video_read_call", "execution": "client",
                    "call_id": "bad", "fleet_result": "Unknown video."
                }),
            ),
        ],
    )];
    futures_executor::block_on(
        models
            .generate(&context, None, &input)
            .try_collect::<Vec<_>>(),
    )
    .unwrap();
    let body: Value = serde_json::from_slice(http.requests()[0].body()).unwrap();
    assert_eq!(body["input"].as_array().unwrap().len(), 2);
    assert_eq!(body["input"][0]["id"], "new");
    assert_eq!(body["input"][1]["output"], "Unknown video.");
}

#[test]
fn incompatible_video_references_request_recompaction() {
    let models = models(TestHttp::default()).with_media(Samples);
    let context = context();
    let state = json!({
        "version": 1,
        "output": [{
            "type": "message", "role": "user",
            "content": [{"type": "input_video_reference", "file_id": "file"}]
        }]
    });
    let input = [ModelInput::Compaction(
        models.provenance(&context),
        ModelCompaction {
            content: None,
            redacted_content: Some(state.to_string()),
            attestation: None,
        },
    )];
    let error = futures_executor::block_on(
        models
            .generate(&context, None, &input)
            .try_collect::<Vec<_>>(),
    )
    .unwrap_err();
    assert_eq!(error.kind(), ModelsErrorKind::InvalidCompaction);
}

#[test]
fn an_unavailable_decoder_leaves_the_video_reference_and_a_note() {
    let store = Store::memory().unwrap();
    let input = [ModelInput::User(MessageOrigin::Client, vec![video(&store)])];
    let http = TestHttp::new([response(&[message("ok", None)], false)]);
    let mut models = models(http.clone())
        .with_blobs(store)
        .with_media(Unavailable);
    models.config.store = true;
    let chunks = futures_executor::block_on(
        models
            .generate(&context(), None, &input)
            .try_collect::<Vec<_>>(),
    )
    .unwrap();
    let Some(ModelResponseChunk::ResponseEnd(response)) = chunks.last() else {
        panic!("expected response")
    };
    assert_eq!(response.continuation_token, None);
    let body: Value = serde_json::from_slice(http.requests()[0].body()).unwrap();
    assert_eq!(body["store"], false);
    let content = &body["input"][0]["content"];
    assert!(
        content[0]["text"]
            .as_str()
            .unwrap()
            .contains("fleet://blob/")
    );
    assert_eq!(content[1]["text"], "[Video processing unavailable.]");
}

#[test]
fn compaction_reintroduces_the_attached_video_after_a_checkpoint() {
    let store = Store::memory().unwrap();
    let input = [ModelInput::User(MessageOrigin::Client, vec![video(&store)])];
    let http = TestHttp::new([
        json_response(
            StatusCode::OK,
            &json!({
                "output": [{"type": "compaction", "encrypted_content": "checkpoint"}],
                "usage": {"input_tokens": 10, "output_tokens": 5},
            }),
        ),
        response(&[message("OK", None)], false),
    ]);
    let models = models(http.clone()).with_blobs(store).with_media(Samples);
    let mut context = context();
    context.model.name = "gpt-6.3-astra".into();
    futures_executor::block_on(async {
        let compacted = models.compact(&context, None, &input, None).await.unwrap();
        models
            .generate(&context, None, &compacted.input)
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
    });
    let requests = http.requests();
    let compact: Value = serde_json::from_slice(requests[0].body()).unwrap();
    let replay: Value = serde_json::from_slice(requests[1].body()).unwrap();
    let reference = &compact["input"][0]["content"][1];
    assert_eq!(reference["type"], "input_video_reference");
    assert_eq!(replay["input"][1]["content"][0], *reference);
}

#[test]
fn other_models_receive_timestamped_images() {
    let store = Store::memory().unwrap();
    let input = [ModelInput::User(MessageOrigin::Client, vec![video(&store)])];
    let http = TestHttp::new([response(&[message("ok", None)], false)]);
    let models = models(http.clone()).with_blobs(store).with_media(Samples);
    futures_executor::block_on(
        models
            .generate(&context(), None, &input)
            .try_collect::<Vec<_>>(),
    )
    .unwrap();
    let body: Value = serde_json::from_slice(http.requests()[0].body()).unwrap();
    assert!(body.get("tools").is_none());
    let content = &body["input"][0]["content"];
    assert_eq!(content[2]["text"], "0.000s");
    assert_eq!(content[3]["image_url"], "data:image/jpeg;base64,AQID");

    http.0.lock().unwrap().responses.push_back(json_response(
        StatusCode::OK,
        &json!({
            "output": body["input"],
            "usage": {"input_tokens": 10, "output_tokens": 5},
        }),
    ));
    let compacted =
        futures_executor::block_on(models.compact(&context(), None, &input, None)).unwrap();
    let ModelInput::Compaction(_, state) = &compacted.input[0] else {
        panic!("expected compaction")
    };
    let state = state.redacted_content.as_ref().unwrap();
    assert!(state.contains("input_video_reference"));
    assert!(!state.contains("base64"));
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
