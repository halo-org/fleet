use crate::bindings::fleet::providers::{blobs, media};
use core::time::Duration;
use fleet_core::BlobId;
use fleet_kit::{
    AudioClip, AudioInfo, ExtractedMedia, Extraction, ImageDimensions, ImageSampling, Media,
    MediaErrorKind, MediaInfo, MediaOutput, TimedImage, VideoInfo,
};

pub struct HostMedia;

fn sampling(images: ImageSampling) -> media::ImageSampling {
    let size = |dimensions: ImageDimensions| blobs::ImageDimensions {
        width: dimensions.width,
        height: dimensions.height,
    };
    media::ImageSampling {
        fps: images.fps,
        size: images.size.map(size),
        crop: images.crop.map(|crop| media::Crop {
            x: crop.x,
            y: crop.y,
            size: size(crop.size),
        }),
    }
}

impl Media for HostMedia {
    type Error = media::MediaError;

    async fn inspect(&self, source: BlobId) -> Result<MediaInfo, Self::Error> {
        let info = media::inspect(source.into()).await?;
        Ok(MediaInfo {
            duration: Duration::from_micros(info.duration),
            video: info.video.map(|video| VideoInfo {
                size: ImageDimensions {
                    width: video.size.width,
                    height: video.size.height,
                },
                fps: video.fps,
            }),
            audio: info.audio.map(|audio| AudioInfo {
                sample_rate: audio.sample_rate,
                channels: audio.channels,
            }),
        })
    }

    async fn extract(
        &self,
        source: BlobId,
        request: Extraction,
    ) -> Result<ExtractedMedia, Self::Error> {
        let output = match request.output {
            MediaOutput::Images(images) => media::MediaOutput::Images(sampling(images)),
            MediaOutput::ImagesAndAudio(images) => {
                media::MediaOutput::ImagesAndAudio(sampling(images))
            }
            MediaOutput::Audio => media::MediaOutput::Audio,
        };
        let micros = |duration: Duration| u64::try_from(duration.as_micros()).unwrap_or(u64::MAX);
        let result = media::extract(
            source.into(),
            micros(request.start),
            micros(request.end),
            output,
        )
        .await?;
        Ok(ExtractedMedia {
            images: result
                .images
                .into_iter()
                .map(|image| TimedImage {
                    timestamp: Duration::from_micros(image.timestamp),
                    bytes: image.bytes,
                })
                .collect(),
            audio: result.audio.map(|audio| AudioClip {
                start: Duration::from_micros(audio.start),
                bytes: audio.bytes,
            }),
        })
    }
}

impl fleet_core::Error<MediaErrorKind> for media::MediaError {
    fn kind(&self) -> MediaErrorKind {
        match self.kind {
            media::MediaErrorKind::NotFound => MediaErrorKind::NotFound,
            media::MediaErrorKind::TooLarge => MediaErrorKind::TooLarge,
            media::MediaErrorKind::Invalid => MediaErrorKind::Invalid,
            media::MediaErrorKind::Unavailable => MediaErrorKind::Unavailable,
            media::MediaErrorKind::Other => MediaErrorKind::Other,
        }
    }
}
