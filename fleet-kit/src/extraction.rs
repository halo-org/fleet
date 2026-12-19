use crate::ImageDimensions;
use alloc::vec::Vec;
use core::time::Duration;
use fleet_core::BlobId;

/// Inspects and samples immutable media without exposing the source bytes.
pub trait Media {
    /// The error returned by this processor.
    type Error: fleet_core::Error<MediaErrorKind> + Send + Sync + 'static;

    /// Returns metadata for the source's primary tracks.
    ///
    /// # Errors
    ///
    /// Returns an error if the source is inaccessible or cannot be inspected.
    fn inspect(
        &self,
        source: BlobId,
    ) -> impl Future<Output = Result<MediaInfo, Self::Error>> + Send;

    /// Extracts encoded samples from a source-relative interval.
    ///
    /// # Errors
    ///
    /// Returns an error for inaccessible sources, unavailable tracks, invalid requests,
    /// exceeded resource limits or processing failures.
    fn extract(
        &self,
        source: BlobId,
        request: Extraction,
    ) -> impl Future<Output = Result<ExtractedMedia, Self::Error>> + Send;
}

/// The primary tracks of a recording.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MediaInfo {
    /// Presentation duration.
    pub duration: Duration,
    /// The video track, if present.
    pub video: Option<VideoInfo>,
    /// The audio track, if present.
    pub audio: Option<AudioInfo>,
}

/// Video in display orientation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VideoInfo {
    /// Display dimensions.
    pub size: ImageDimensions,
    /// Average frames per second, when known.
    pub fps: Option<f64>,
}

/// Audio track metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioInfo {
    /// Samples per second.
    pub sample_rate: u32,
    /// Channel count.
    pub channels: u32,
}

/// A half-open interval on the source timeline.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Extraction {
    /// Inclusive start.
    pub start: Duration,
    /// Exclusive end. Processing stops at the end of the source if earlier.
    pub end: Duration,
    /// Tracks to extract.
    pub output: MediaOutput,
}

/// Encoded observations to produce in one extraction.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MediaOutput {
    /// Sample the video track.
    Images(ImageSampling),
    /// Extract an audio clip.
    Audio,
    /// Sample the video track and extract the corresponding audio clip.
    ImagesAndAudio(ImageSampling),
}

/// Selects images by presentation time, not frame number.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ImageSampling {
    /// Maximum sampling rate in frames per second. Must be finite and positive.
    pub fps: f64,
    /// Source rectangle before resizing. Defaults to the entire image.
    pub crop: Option<Crop>,
    /// Output dimensions. Defaults to the cropped dimensions.
    pub size: Option<ImageDimensions>,
}

/// A rectangle in display pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Crop {
    /// Left edge.
    pub x: u32,
    /// Top edge.
    pub y: u32,
    /// Rectangle dimensions.
    pub size: ImageDimensions,
}

/// Bounded encoded media from one extraction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedMedia {
    /// JPEG images in strictly increasing presentation order.
    pub images: Vec<TimedImage>,
    /// WAV clip if requested.
    pub audio: Option<AudioClip>,
}

/// An encoded image from a recording.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimedImage {
    /// Presentation time relative to the source.
    pub timestamp: Duration,
    /// JPEG bytes.
    pub bytes: Vec<u8>,
}

/// An encoded audio clip from a recording.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioClip {
    /// Start time relative to the source.
    pub start: Duration,
    /// WAV bytes.
    pub bytes: Vec<u8>,
}

/// The kind of media processing failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaErrorKind {
    /// The source no longer exists.
    NotFound,
    /// The recording or requested extraction is invalid or unsupported.
    Invalid,
    /// The request exceeds a processing limit.
    TooLarge,
    /// The processor cannot run on this host.
    Unavailable,
    /// Access, storage or other processor failure.
    Other,
}
