//! End-to-end checks for sandboxed `FFmpeg`.

use core::time::Duration;
use fleet_core::Error as _;
use fleet_kit::{
    Crop, Extraction, ImageDimensions, ImageSampling, Media as _, MediaErrorKind, MediaOutput,
};
use fleet_media::Ffmpeg;
use fleet_store::Store;

#[tokio::test]
#[ignore = "requires Linux with FFmpeg, prlimit, and Bubblewrap"]
async fn samples_an_interval_and_checks_access_before_reuse() {
    let store = Store::memory().unwrap();
    let data = include_bytes!("clip.mp4");
    store
        .create_upload(1, "video/mp4", data.len() as u64)
        .await
        .unwrap();
    store.append_upload(1, 0, data).await.unwrap();
    let id = store.complete_upload(1).await.unwrap();
    let media = Ffmpeg::new(store.clone());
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
}
