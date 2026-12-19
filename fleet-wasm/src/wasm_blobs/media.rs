use super::{Accessor, Arc, BlobId, BoxFuture, HasSelf, WasmState, blobs, types};
use crate::bindings::media;
use core::time::Duration;
use fleet_kit::{Extraction, ImageDimensions, ImageSampling, Media, MediaErrorKind, MediaOutput};

pub(super) trait MediaObject: Send + Sync {
    fn inspect(&self, id: BlobId) -> BoxFuture<'_, Result<media::MediaInfo, media::MediaError>>;
    fn extract(
        &self,
        id: BlobId,
        request: Extraction,
    ) -> BoxFuture<'_, Result<media::ExtractedMedia, media::MediaError>>;
}

fn error(error: &impl fleet_core::Error<MediaErrorKind>) -> media::MediaError {
    let mut message = error.to_string();
    let mut source = error.source();
    while let Some(error) = source {
        message.push_str(": ");
        message.push_str(&error.to_string());
        source = error.source();
    }
    media::MediaError {
        kind: match error.kind() {
            MediaErrorKind::Invalid => media::MediaErrorKind::Invalid,
            MediaErrorKind::TooLarge => media::MediaErrorKind::TooLarge,
            MediaErrorKind::NotFound => media::MediaErrorKind::NotFound,
            MediaErrorKind::Unavailable => media::MediaErrorKind::Unavailable,
            MediaErrorKind::Other => media::MediaErrorKind::Other,
        },
        message,
    }
}

fn micros(duration: Duration) -> u64 {
    duration.as_micros().try_into().unwrap_or(u64::MAX)
}

impl<M: Media + Send + Sync> MediaObject for M {
    fn inspect(&self, id: BlobId) -> BoxFuture<'_, Result<media::MediaInfo, media::MediaError>> {
        Box::pin(async move {
            let info = Media::inspect(self, id)
                .await
                .map_err(|cause| error(&cause))?;
            Ok(media::MediaInfo {
                duration: micros(info.duration),
                video: info.video.map(|video| media::VideoInfo {
                    size: blobs::ImageDimensions {
                        width: video.size.width,
                        height: video.size.height,
                    },
                    fps: video.fps,
                }),
                audio: info.audio.map(|audio| media::AudioInfo {
                    sample_rate: audio.sample_rate,
                    channels: audio.channels,
                }),
            })
        })
    }

    fn extract(
        &self,
        id: BlobId,
        request: Extraction,
    ) -> BoxFuture<'_, Result<media::ExtractedMedia, media::MediaError>> {
        Box::pin(async move {
            let result = Media::extract(self, id, request)
                .await
                .map_err(|cause| error(&cause))?;
            Ok(media::ExtractedMedia {
                images: result
                    .images
                    .into_iter()
                    .map(|image| media::TimedImage {
                        timestamp: micros(image.timestamp),
                        bytes: image.bytes,
                    })
                    .collect(),
                audio: result.audio.map(|audio| media::AudioClip {
                    start: micros(audio.start),
                    bytes: audio.bytes,
                }),
            })
        })
    }
}

fn sampling(images: media::ImageSampling) -> ImageSampling {
    let size = |dimensions: blobs::ImageDimensions| ImageDimensions {
        width: dimensions.width,
        height: dimensions.height,
    };
    ImageSampling {
        fps: images.fps,
        size: images.size.map(size),
        crop: images.crop.map(|crop| fleet_kit::Crop {
            x: crop.x,
            y: crop.y,
            size: size(crop.size),
        }),
    }
}

fn host(
    store: &Accessor<WasmState, HasSelf<WasmState>>,
) -> Result<Arc<dyn MediaObject>, media::MediaError> {
    store
        .with(|mut access| {
            access
                .get()
                .blobs()
                .filter(|host| !host.writable)
                .and_then(|host| host.media)
        })
        .ok_or_else(|| media::MediaError {
            kind: media::MediaErrorKind::Unavailable,
            message: "media processing requires model blob access and audio processor".into(),
        })
}

impl media::Host for WasmState {}
impl media::HostWithStore<WasmState> for HasSelf<WasmState> {
    async fn inspect(
        store: &Accessor<WasmState, Self>,
        source: types::BlobId,
    ) -> Result<media::MediaInfo, media::MediaError> {
        host(store)?.inspect(source.into()).await
    }
    async fn extract(
        store: &Accessor<WasmState, Self>,
        source: types::BlobId,
        start: u64,
        end: u64,
        output: media::MediaOutput,
    ) -> Result<media::ExtractedMedia, media::MediaError> {
        let output = match output {
            media::MediaOutput::Images(images) => MediaOutput::Images(sampling(images)),
            media::MediaOutput::ImagesAndAudio(images) => {
                MediaOutput::ImagesAndAudio(sampling(images))
            }
            media::MediaOutput::Audio => MediaOutput::Audio,
        };
        host(store)?
            .extract(
                source.into(),
                Extraction {
                    start: Duration::from_micros(start),
                    end: Duration::from_micros(end),
                    output,
                },
            )
            .await
    }
}
