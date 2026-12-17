use super::{ContentBlock, WasmBlobs, WasmState, blobs};
use crate::WasmEnvironment;
use core::assert_matches;
use fleet_core::ClientStore as _;
use fleet_core::{Agent, Configured, JsonObject};
use fleet_store::Store as BlobStore;
use wasmtime::{Config, Engine, Store, component::HasSelf};

const IMAGE: &[u8] = include_bytes!("../../../fleet-store/tests/fixtures/image.png");

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

fn state(blobs: Option<WasmBlobs>) -> Store<WasmState> {
    let mut config = Config::new();
    config.wasm_component_model_async(true);
    Store::new(
        &Engine::new(&config).unwrap(),
        WasmState::new(WasmEnvironment::default(), None).with_blobs(blobs),
    )
}

#[test]
fn remote_references_are_shared_only_within_one_model_provider() {
    use blobs::Host as _;

    let host = WasmBlobs::new(fleet_kit::NoBlobs);
    let model = host.clone().for_model();
    let id = fleet_core::BlobId::from(1);
    state(Some(model.clone()))
        .data_mut()
        .cache_reference(id.into(), "file-one".into());
    let cached = |host| state(Some(host)).data_mut().cached_reference(id.into());
    assert_eq!(cached(model).as_deref(), Some("file-one"));
    assert_eq!(cached(host.clone().for_model()), None);
    assert_eq!(cached(host), None);
}

#[test]
fn model_host_reads_existing_blobs_but_cannot_write() {
    runtime().block_on(async {
        let blobs = BlobStore::memory().unwrap();
        blobs
            .create_upload(1, "image/png", IMAGE.len() as u64)
            .await
            .unwrap();
        blobs.append_upload(1, 0, IMAGE).await.unwrap();
        let id = blobs.complete_upload(1).await.unwrap();
        let host = WasmBlobs::new(blobs);
        let mut store = state(Some(host.for_model()));

        store
            .run_concurrent(async |accessor| {
                let bytes = <HasSelf<WasmState> as blobs::HostWithStore<WasmState>>::read(
                    accessor,
                    id.into(),
                    1024,
                )
                .await
                .unwrap();
                assert_eq!(bytes, IMAGE);

                let error = <HasSelf<WasmState> as blobs::HostWithStore<WasmState>>::put(
                    accessor,
                    "image/png".into(),
                    IMAGE.to_vec(),
                )
                .await
                .unwrap_err();
                assert_matches!(error.kind, blobs::BlobsErrorKind::Denied);
            })
            .await
            .unwrap();
    });
}

#[test]
fn tool_host_uses_agent_authority_and_validates_output_references() {
    runtime().block_on(async {
        let blobs = BlobStore::memory().unwrap();
        for id in [1_u128, 2] {
            blobs
                .create_agent(
                    &id.to_string(),
                    &Agent {
                        id: id.into(),
                        role: Configured {
                            name: "assistant".into(),
                            config: JsonObject::new(),
                        },
                        extensions: JsonObject::new(),
                    },
                    None,
                )
                .await
                .unwrap();
        }
        let host = WasmBlobs::new(blobs.clone()).with_agents(move |id, _| blobs.agent_blobs(id));
        let first = host.for_call(1.into(), "read".into()).unwrap();
        let (id, _) = first
            .provider
            .put("image/png".into(), IMAGE.to_vec())
            .await
            .unwrap();
        let content = [ContentBlock::Attachment(fleet_core::Attachment {
            blob_id: id.into(),
            media_type: "image/png".into(),
            name: None,
        })];

        first.validate_content(&content).await.unwrap();

        host.for_call(2.into(), "read".into())
            .unwrap()
            .validate_content(&content)
            .await
            .unwrap();
    });
}
