//! Tests for immutable blobs, upload publication, and attachment access.

#![cfg(feature = "blobs")]

use core::assert_matches;
use fleet_core::{
    Agent, ClientStore as _, Compaction, Configured, ContentBlock, EventPayload, JsonObject,
    Message, MessageMode, MessageOrigin, ModelInput, ModelUsage, RuntimeStore as _,
};
use fleet_kit::{Blobs as _, ImageDimensions};
use fleet_store::{StashChange, Store, StoreError};
use futures_util::TryStreamExt as _;

const IMAGE: &[u8] = include_bytes!("fixtures/image.png");

fn agent(id: u128) -> Agent {
    Agent {
        id: id.into(),
        role: Configured {
            name: "assistant".into(),
            config: JsonObject::new(),
        },
        extensions: JsonObject::new(),
    }
}

fn message(blob: u128) -> Message {
    Message {
        id: 1.into(),
        origin: MessageOrigin::Client,
        mode: MessageMode::Queue,
        content: vec![
            ContentBlock::Text("Describe this".into()),
            ContentBlock::Attachment(fleet_core::Attachment {
                blob_id: blob.into(),
                media_type: "image/png".into(),
                name: None,
            }),
        ],
    }
}

#[test]
fn blobs_are_immutable_and_reads_are_bounded() {
    let store = Store::memory().unwrap();

    futures_executor::block_on(async {
        store.create_agent("one", &agent(1), None).await.unwrap();
        store.create_agent("two", &agent(2), None).await.unwrap();
        let first = store.agent_blobs(1.into());
        let second = store.agent_blobs(2.into());
        let (id, metadata) = first.put("image/png", IMAGE).await.unwrap();
        assert_eq!(metadata.size, IMAGE.len() as u64);
        assert_eq!(
            metadata.image,
            Some(ImageDimensions {
                width: 2,
                height: 1
            })
        );
        let retry = first.put("image/png", IMAGE).await.unwrap();
        let other = second.put("image/png", IMAGE).await.unwrap();
        let binary = first.put("application/octet-stream", IMAGE).await.unwrap();
        assert_eq!(retry, (id, metadata.clone()));
        assert_ne!(other.0, id);
        assert_ne!(binary.0, id);
        assert_eq!(store.get(id).await.unwrap(), Some(metadata.clone()));
        assert_eq!(second.read(id, metadata.size).await.unwrap(), IMAGE);
        let error = store.read(id, metadata.size - 1).await.unwrap_err();
        assert_matches!(error, StoreError::BlobTooLarge);
        let error = first.put("image/jpeg", IMAGE).await.unwrap_err();
        assert_matches!(error, StoreError::InvalidBlob);
        let error = first.put("image/png", b"not an image").await.unwrap_err();
        assert_matches!(error, StoreError::InvalidBlob);
        assert_eq!(store.get(2.into()).await.unwrap(), None);
    });
}

#[test]
fn upload_offsets_and_publication_are_atomic() {
    let store = Store::memory().unwrap();
    let split = IMAGE.len().div_ceil(2);

    futures_executor::block_on(async {
        let upload = store
            .create_upload(1, "image/png", IMAGE.len() as u64)
            .await
            .unwrap();
        assert_eq!(
            store
                .create_upload(1, "image/png", upload.size)
                .await
                .unwrap(),
            upload
        );
        assert_matches!(
            store
                .create_upload(1, "image/jpeg", upload.size)
                .await
                .unwrap_err(),
            StoreError::UploadConflict
        );
        assert_matches!(
            store.complete_upload(1).await.unwrap_err(),
            StoreError::UploadConflict
        );
        assert_eq!(store.get(1.into()).await.unwrap(), None);

        let (first, second) = futures_util::future::join(
            store.append_upload(1, 0, &IMAGE[..split]),
            store.append_upload(1, 0, &IMAGE[..split]),
        )
        .await;
        assert_eq!(usize::from(first.is_ok()) + usize::from(second.is_ok()), 1);
        assert_matches!(
            first.err().or_else(|| second.err()).unwrap(),
            StoreError::UploadConflict
        );
        assert_eq!(store.upload(1).await.unwrap().offset, split as u64);
        assert_eq!(store.get(1.into()).await.unwrap(), None);

        store
            .append_upload(1, split as u64, &IMAGE[split..])
            .await
            .unwrap();
        let id = store.complete_upload(1).await.unwrap();
        assert_ne!(id, 1.into());
        assert_eq!(store.complete_upload(1).await.unwrap(), id);
        assert_eq!(store.upload(1).await.unwrap().blob, Some(id));
        assert_matches!(
            store
                .append_upload(1, IMAGE.len() as u64, b"x")
                .await
                .unwrap_err(),
            StoreError::UploadConflict
        );
        store
            .create_agent("create", &agent(1), Some(&message(id.into())))
            .await
            .unwrap();
        store.delete_upload(1).await.unwrap();
        assert_matches!(
            store.upload(1).await.unwrap_err(),
            StoreError::UploadNotFound
        );
        assert_eq!(store.read(id, u64::MAX).await.unwrap(), IMAGE);
    });
}

#[test]
fn stash_claims_uploads_on_save_and_edit_and_reuses_them_on_transfer() {
    let store = Store::memory().unwrap();
    let agent = agent(1);
    let id = agent.id;
    let upload = async |number| {
        store
            .create_upload(number, "image/png", IMAGE.len() as u64)
            .await
            .unwrap();
        store.append_upload(number, 0, IMAGE).await.unwrap();
        store.complete_upload(number).await.unwrap()
    };
    let send = |source: u128, destination: u128| StashChange::Send {
        source: source.into(),
        destination: destination.into(),
        mode: MessageMode::Queue,
    };

    futures_executor::block_on(async {
        store.create_agent("create", &agent, None).await.unwrap();
        let first = upload(1).await;
        let save = StashChange::Save(1.into(), message(first.into()).content);
        store.change_stash("save", id, save).await.unwrap();
        store.delete_upload(1).await.unwrap();
        assert_eq!(store.read(first, u64::MAX).await.unwrap(), IMAGE);

        let invalid = upload(2).await;
        let mut content = message(invalid.into()).content;
        content.extend(message(0).content);
        let edit = StashChange::Edit(1.into(), content);
        let error = store.change_stash("edit", id, edit).await.unwrap_err();
        assert_matches!(error, StoreError::BlobNotFound);
        store.delete_upload(2).await.unwrap();
        assert_eq!(store.get(invalid).await.unwrap(), None);

        let second = upload(3).await;
        let content = message(second.into()).content;
        let edit = StashChange::Edit(1.into(), content.clone());
        store.change_stash("edit", id, edit).await.unwrap();
        store.delete_upload(3).await.unwrap();
        store.change_stash("send", id, send(1, 2)).await.unwrap();
        let stash = StashChange::FromQueue {
            source: 2.into(),
            destination: 3.into(),
        };
        store.change_stash("stash", id, stash).await.unwrap();
        store.change_stash("again", id, send(3, 4)).await.unwrap();
        store.consume_messages(id, None, true).await.unwrap();
        let event = core::pin::pin!(store.events(id, 0.into(), None))
            .try_next()
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            event.payload,
            EventPayload::Input(4.into(), MessageOrigin::Client, content)
        );
        store.delete_agent(id).await.unwrap();
        assert_eq!(store.get(first).await.unwrap(), None);
        assert_eq!(store.get(second).await.unwrap(), None);
    });
}

#[test]
fn messages_keep_the_filename_and_check_the_stored_media_type() {
    let store = Store::memory().unwrap();
    let bytes = include_bytes!("fixtures/audio.wav");
    futures_executor::block_on(async {
        store
            .create_upload(1, "audio/wav", bytes.len() as u64)
            .await
            .unwrap();
        store.append_upload(1, 0, bytes).await.unwrap();
        let blob_id = store.complete_upload(1).await.unwrap();
        let mut message = message(blob_id.into());
        let wrong = store
            .create_agent("create", &agent(1), Some(&message))
            .await
            .unwrap_err();
        assert_matches!(wrong, StoreError::InvalidBlob);

        message.content = vec![ContentBlock::Attachment(fleet_core::Attachment {
            blob_id,
            media_type: "audio/wav".into(),
            name: Some("voice.wav".into()),
        })];
        for _ in 0..2 {
            store
                .create_agent("create", &agent(1), Some(&message))
                .await
                .unwrap();
        }
        store.delete_upload(1).await.unwrap();
        store.consume_messages(1.into(), None, true).await.unwrap();
        let event = core::pin::pin!(store.events(1.into(), 0.into(), None))
            .try_next()
            .await
            .unwrap()
            .unwrap();
        assert_matches!(event.payload, EventPayload::Input(_, _, content) if content == message.content);
        assert_eq!(store.read(blob_id, u64::MAX).await.unwrap(), bytes);
    });
}

#[test]
fn mismatched_media_never_becomes_available() {
    let store = Store::memory().unwrap();
    let video = include_bytes!("fixtures/video.mp4");
    futures_executor::block_on(async {
        for (media_type, bytes) in [
            ("audio/mp4", video.as_slice()),
            ("video/mp4", &video[..32]),
            ("audio/wav", IMAGE),
            ("audio/mpeg", IMAGE),
        ] {
            store
                .create_upload(1, media_type, bytes.len() as u64)
                .await
                .unwrap();
            store.append_upload(1, 0, bytes).await.unwrap();
            let error = store.complete_upload(1).await.unwrap_err();
            assert_matches!(error, StoreError::InvalidBlob);
            store.delete_upload(1).await.unwrap();
        }
    });
}

#[test]
fn invalid_images_never_become_readable_blobs() {
    let store = Store::memory().unwrap();

    futures_executor::block_on(async {
        store.create_upload(1, "image/png", 3).await.unwrap();
        assert_matches!(
            store.append_upload(1, 0, b"long").await.unwrap_err(),
            StoreError::BlobTooLarge
        );
        assert_eq!(store.upload(1).await.unwrap().offset, 0);
        store.append_upload(1, 0, b"bad").await.unwrap();
        assert_matches!(
            store.complete_upload(1).await.unwrap_err(),
            StoreError::InvalidBlob
        );
        assert_eq!(store.get(1.into()).await.unwrap(), None);
        store.delete_upload(1).await.unwrap();
        store.delete_upload(1).await.unwrap();
    });
}

#[test]
fn first_successful_attachment_owns_the_blob_even_when_shared() {
    let store = Store::memory().unwrap();
    futures_executor::block_on(async {
        store
            .create_upload(1, "image/png", IMAGE.len() as u64)
            .await
            .unwrap();
        store.append_upload(1, 0, IMAGE).await.unwrap();
        let id = store.complete_upload(1).await.unwrap();
        let message = message(id.into());
        let mut invalid = message.clone();
        invalid
            .content
            .push(ContentBlock::Attachment(fleet_core::Attachment {
                blob_id: 10.into(),
                media_type: "image/png".into(),
                name: None,
            }));
        let error = store
            .create_agent("bad", &agent(1), Some(&invalid))
            .await
            .unwrap_err();
        assert_matches!(error, StoreError::BlobNotFound);
        assert_eq!(store.agent(1.into()).await.unwrap(), None);
        store
            .create_agent("owner", &agent(2), Some(&message))
            .await
            .unwrap();
        store
            .create_agent("other", &agent(1), Some(&message))
            .await
            .unwrap();
        store.delete_agent(2.into()).await.unwrap();
        assert_eq!(store.get(id).await.unwrap(), None);
        assert_matches!(
            store.complete_upload(1).await.unwrap_err(),
            StoreError::UploadNotFound
        );
        store.consume_messages(1.into(), None, true).await.unwrap();
        let compaction = Compaction {
            last_event: 0.into(),
            input: vec![ModelInput::User(
                MessageOrigin::Client,
                message.content.clone(),
            )],
            pending_tool_calls: Vec::new(),
            usage: ModelUsage {
                input: 0,
                output: 0,
                cache_read: 0,
                cache_write: 0,
                context: 0,
            },
        };
        store
            .append_compaction(1.into(), 0.into(), &compaction)
            .await
            .unwrap();
        let event = core::pin::pin!(store.events(1.into(), 0.into(), None))
            .try_next()
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            event.payload,
            EventPayload::Input(message.id, message.origin, message.content)
        );
    });
}

#[test]
fn uploads_resume_after_reopening_the_database() {
    let path = std::env::temp_dir().join(format!(
        "fleet-upload-{}-{}.db",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let split = IMAGE.len().div_ceil(2);

    futures_executor::block_on(async {
        {
            let store = Store::open(&path).unwrap();
            store
                .create_upload(1, "image/png", IMAGE.len() as u64)
                .await
                .unwrap();
            store.append_upload(1, 0, &IMAGE[..split]).await.unwrap();
        }
        let id = {
            let store = Store::open(&path).unwrap();
            assert_eq!(store.upload(1).await.unwrap().offset, split as u64);
            store
                .append_upload(1, split as u64, &IMAGE[split..])
                .await
                .unwrap();
            store.complete_upload(1).await.unwrap()
        };
        let store = Store::open(&path).unwrap();
        assert_eq!(store.complete_upload(1).await.unwrap(), id);
        assert_eq!(store.read(id, u64::MAX).await.unwrap(), IMAGE);
    });

    std::fs::remove_file(path).unwrap();
}
