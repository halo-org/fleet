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

struct Samples;

impl fleet_kit::Media for Samples {
    type Error = Infallible;

    fn inspect(
        &self,
        _: fleet_core::BlobId,
    ) -> impl Future<Output = Result<fleet_kit::MediaInfo, Infallible>> + Send {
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
    ) -> impl Future<Output = Result<fleet_kit::ExtractedMedia, Infallible>> + Send {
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
    let models = models(http.clone())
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
fn native_video_disables_stored_continuations() {
    let store = Store::memory().unwrap();
    let input = [ModelInput::User(MessageOrigin::Client, vec![video(&store)])];
    let http = TestHttp::new([response(&[message("ok", None)], false)]);
    let mut models = models(http.clone()).with_blobs(store).with_media(Samples);
    models.config.store = true;
    let mut context = context();
    context.model.name = "gpt-6.3-astra".into();
    let chunks = futures_executor::block_on(
        models
            .generate(&context, None, &input)
            .try_collect::<Vec<_>>(),
    )
    .unwrap();
    let Some(ModelResponseChunk::ResponseEnd(response)) = chunks.last() else {
        panic!("expected response")
    };
    assert_eq!(response.continuation_token, None);
    let body: Value = serde_json::from_slice(http.requests()[0].body()).unwrap();
    assert_eq!(body["store"], false);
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
fn chatgpt_sends_images_but_keeps_recordings_by_reference() {
    let store = Store::memory().unwrap();
    let image = media(
        &store,
        "image/png",
        include_bytes!("../../../../fleet-store/tests/fixtures/image.png"),
    );
    let recording = |media_type: &str| {
        ContentBlock::Attachment(Attachment {
            blob_id: 42.into(),
            media_type: media_type.into(),
            name: Some("clip".into()),
        })
    };
    let mut tool = result("read", "Recording");
    tool.output.content.push(recording("audio/wav"));
    let input = [
        ModelInput::User(MessageOrigin::Client, vec![image, recording("video/mp4")]),
        ModelInput::ToolResult(tool),
    ];
    let http = TestHttp::new([
        response(&[message("Hi", None)], false),
        response(
            &[json!({"type": "compaction", "encrypted_content": "checkpoint"})],
            false,
        ),
    ]);
    let models = chatgpt(http.clone()).with_media(Samples).with_blobs(store);
    let mut context = context();
    context.model.name = "gpt-6.3-astra".into();
    futures_executor::block_on(async {
        models
            .generate(&context, None, &input)
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        models.compact(&context, None, &input, None).await.unwrap();
    });

    for request in http.requests() {
        let body: Value = serde_json::from_slice(request.body()).unwrap();
        assert!(body.get("tools").is_none());
        let user = body["input"][0]["content"].as_array().unwrap();
        assert_eq!(user.len(), 3);
        assert!(
            user[1]["image_url"]
                .as_str()
                .unwrap()
                .starts_with("data:image/png;base64,")
        );
        assert_eq!(
            user[2],
            json!({
                "type": "input_text",
                "text": "Video attachment: clip\nReference: fleet://blob/42\nMedia type: video/mp4\nThis model does not support direct video input.",
            })
        );
        assert_eq!(
            body["input"][1]["output"][1],
            json!({
                "type": "input_text",
                "text": "Audio attachment: clip\nReference: fleet://blob/42\nMedia type: audio/wav\nThis model does not support direct audio input.",
            })
        );
    }
}

#[test]
fn codex_astra_omits_video_read_and_compacts_references_only() {
    let http = TestHttp::new([
        response(&[message("Hi", None)], false),
        response(
            &[json!({"type": "compaction", "encrypted_content": "checkpoint"})],
            false,
        ),
    ]);
    let models = codex(http.clone()).with_media(Samples);
    let mut context = context();
    context.model.name = "gpt-6.3-astra".into();
    let mut input = vec![ModelInput::User(
        MessageOrigin::Client,
        vec![ContentBlock::Text("Hello".into())],
    )];
    futures_executor::block_on(async {
        models
            .generate(&context, None, &input)
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        input.push(ModelInput::User(
            MessageOrigin::Client,
            vec![ContentBlock::Attachment(Attachment {
                blob_id: 42.into(),
                media_type: "video/mp4".into(),
                name: Some("recording.mp4".into()),
            })],
        ));
        models.compact(&context, None, &input, None).await.unwrap();
    });
    let requests = http.requests();
    let text: Value = serde_json::from_slice(requests[0].body()).unwrap();
    let compact: Value = serde_json::from_slice(requests[1].body()).unwrap();
    assert!(text.get("tools").is_none());
    assert!(compact.get("tools").is_none());
    assert_eq!(
        compact["input"][1]["content"],
        json!([{
            "type": "input_text",
            "text": "Video attachment: recording.mp4\nReference: fleet://blob/42\nMedia type: video/mp4\nThis model does not support direct video input."
        }])
    );
}

#[test]
fn unsupported_video_stays_in_the_tool_output() {
    let mut tool = result("read", "Recording");
    tool.output
        .content
        .push(ContentBlock::Attachment(Attachment {
            blob_id: 42.into(),
            media_type: "video/mp4".into(),
            name: None,
        }));
    let input = [ModelInput::ToolResult(tool)];
    let http = TestHttp::new((0..3).map(|_| response(&[message("ok", None)], false)));
    for (models, name) in [
        (
            codex(http.clone()).with_media(Samples),
            "gpt-6.3-astra-test",
        ),
        (models(http.clone()).with_media(Samples), "other"),
        (models(http.clone()), "gpt-6.3-astra"),
    ] {
        let mut context = context();
        context.model.name = name.into();
        futures_executor::block_on(
            models
                .generate(&context, None, &input)
                .try_collect::<Vec<_>>(),
        )
        .unwrap();
    }
    for request in http.requests() {
        let body: Value = serde_json::from_slice(request.body()).unwrap();
        assert!(body.get("tools").is_none());
        assert_eq!(body["input"].as_array().unwrap().len(), 1);
        let output = &body["input"][0];
        assert_eq!(output["type"], "function_call_output");
        assert_eq!(output["output"].as_array().unwrap().len(), 2);
        assert_eq!(
            output["output"][1],
            json!({
                "type": "input_text",
                "text": "Video attachment: (unnamed)\nReference: fleet://blob/42\nMedia type: video/mp4\nThis model does not support direct video input."
            })
        );
    }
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
    for provider in [models, codex] {
        let http = TestHttp::new([
            response(&[message("OK", None)], false),
            response(&[message("OK", None)], false),
        ]);
        let models = provider(http.clone()).with_blobs(store.clone());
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
        let parts = fallback["input"][0]["content"].as_array().unwrap();
        assert_eq!(parts.len(), 1);
        let text = parts[0]["text"].as_str().unwrap();
        assert!(text.contains("fleet://blob/"));
        assert!(text.contains("clip"));
        assert!(text.contains("This model does not support direct audio input."));
    }
}
