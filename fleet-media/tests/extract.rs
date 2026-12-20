//! End-to-end checks for sandboxed `FFmpeg`.

use core::time::Duration;
use fleet_core::{BlobId, Error as _};
use fleet_kit::{
    Crop, Extraction, ImageDimensions, ImageSampling, Media as _, MediaErrorKind, MediaOutput,
};
use fleet_media::Ffmpeg;
use fleet_store::Store;

async fn recording() -> (Store, BlobId) {
    let store = Store::memory().expect("open test store");
    let data = include_bytes!("clip.mp4");
    store
        .create_upload(1, "video/mp4", data.len() as u64)
        .await
        .expect("create video upload");
    store.append_upload(1, 0, data).await.expect("write video");
    let id = store.complete_upload(1).await.expect("finish video upload");
    (store, id)
}

#[tokio::test]
async fn an_unusable_cache_fails_before_starting_the_decoder() {
    let (store, id) = recording().await;
    let path = std::env::current_exe().unwrap();
    let media = Ffmpeg::new(store, path.clone());

    let error = media.inspect(id).await.unwrap_err();
    assert_eq!(error.kind(), MediaErrorKind::Other);
    assert!(error.to_string().contains(&path.display().to_string()));
}

#[tokio::test]
#[ignore = "requires Linux with FFmpeg, prlimit, and Bubblewrap"]
async fn samples_an_interval_and_checks_access_before_reuse() {
    let (store, id) = recording().await;
    let cache = tempfile::tempdir_in(".").unwrap();
    let directory = cache.path().join("media");
    let media = Ffmpeg::new(store.clone(), directory.clone());
    let info = media.inspect(id).await.unwrap();
    assert_eq!(info.duration, Duration::from_secs(2));
    assert_eq!(info.video.unwrap().size.width, 48);
    assert_eq!(info.audio.unwrap().channels, 1);
    let request = Extraction {
        start: Duration::from_millis(500),
        end: Duration::from_millis(1500),
        output: MediaOutput::ImagesAndAudio(ImageSampling {
            fps: 2.0,
            crop: Some(Crop {
                x: 4,
                y: 2,
                size: ImageDimensions {
                    width: 32,
                    height: 24,
                },
            }),
            size: Some(ImageDimensions {
                width: 16,
                height: 12,
            }),
        }),
    };
    let output = media.extract(id, request).await.unwrap();
    assert_eq!(
        output
            .images
            .iter()
            .map(|i| i.timestamp.as_millis())
            .collect::<Vec<_>>(),
        [500, 1000]
    );
    assert!(
        output
            .images
            .iter()
            .all(|i| i.bytes.starts_with(&[0xff, 0xd8]))
    );
    assert!(output.audio.as_ref().unwrap().bytes.starts_with(b"RIFF"));
    let replay = media.extract(id, request).await.unwrap();
    assert_eq!(replay, output);
    store.delete_upload(1).await.unwrap();
    let error = media.extract(id, request).await.unwrap_err();
    assert_eq!(error.kind(), MediaErrorKind::NotFound);
    assert_eq!(directory.read_dir().unwrap().count(), 1);
    drop(media);
    assert_eq!(directory.read_dir().unwrap().count(), 0);
}
