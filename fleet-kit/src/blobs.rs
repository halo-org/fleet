use alloc::{boxed::Box, collections::VecDeque, rc::Rc, string::String, sync::Arc, vec::Vec};
use core::fmt;
use fleet_core::BlobId;

/// Formats a model-facing blob reference.
#[must_use]
pub fn blob_uri(id: BlobId) -> String {
    alloc::format!("fleet://blob/{id}")
}

/// Parses a canonical blob URI, not a bare ID.
#[must_use]
pub fn parse_blob_uri(value: &str) -> Option<BlobId> {
    let decimal = value.strip_prefix("fleet://blob/")?;
    if decimal.starts_with('+') || (decimal.starts_with('0') && decimal.len() > 1) {
        return None;
    }
    decimal.parse::<u128>().ok().map(Into::into)
}

/// A bounded cache of remote file references for one model provider.
///
/// References are hints. Check access to the source and availability of the remote file before reuse.
#[derive(Default)]
pub struct BlobReferences(VecDeque<(BlobId, String)>);

impl BlobReferences {
    /// Looks up a previously uploaded blob.
    #[must_use]
    pub fn get(&self, id: BlobId) -> Option<&str> {
        self.0
            .iter()
            .find(|(key, _)| *key == id)
            .map(|(_, value)| value.as_str())
    }

    /// Remembers up to 128 references of at most 256 bytes each.
    pub fn insert(&mut self, id: BlobId, reference: String) {
        if reference.len() <= 256 {
            self.0.retain(|(key, _)| *key != id);
            self.0.push_front((id, reference));
            self.0.truncate(128);
        }
    }
}

/// The metadata of an immutable blob.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct BlobMetadata {
    /// The media type of the stored bytes.
    pub media_type: String,
    /// The length of the stored bytes.
    pub size: u64,
    /// Validated image dimensions, when this blob is an image.
    pub image: Option<ImageDimensions>,
}

/// The dimensions of an image.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ImageDimensions {
    /// The width in pixels.
    pub width: u32,
    /// The height in pixels.
    pub height: u32,
}

/// Provides access to immutable blobs.
///
/// Implementations control access. Writes must complete before their references are published.
/// Model-facing references use [`blob_uri`]. An image may become unavailable if its owner is deleted.
pub trait Blobs {
    /// The error type returned by this provider.
    type Error: fleet_core::Error<BlobsErrorKind> + 'static;

    /// Returns metadata without reading the payload.
    ///
    /// # Errors
    ///
    /// Returns an error when access is denied or the provider cannot perform the lookup.
    fn get(
        &self,
        id: BlobId,
    ) -> impl Future<Output = Result<Option<BlobMetadata>, Self::Error>> + Send;

    /// Reads a blob within the given byte limit.
    ///
    /// Rejects larger blobs before allocating their content. Providers may enforce a smaller limit.
    ///
    /// # Errors
    ///
    /// Returns [`NotFound`](BlobsErrorKind::NotFound) for an absent blob and
    /// [`TooLarge`](BlobsErrorKind::TooLarge) when the read exceeds a limit.
    /// Returns other errors when access or storage fails.
    fn read(
        &self,
        id: BlobId,
        limit: u64,
    ) -> impl Future<Output = Result<Vec<u8>, Self::Error>> + Send;

    /// Publishes immutable content and returns the assigned ID and metadata.
    ///
    /// Retry with the same media type and bytes. Within an owner this returns the same ID.
    ///
    /// # Errors
    ///
    /// Returns an error for denied writes, invalid content, exceeded limits or storage failures.
    fn put(
        &self,
        media_type: &str,
        content: &[u8],
    ) -> impl Future<Output = Result<(BlobId, BlobMetadata), Self::Error>> + Send;
}

/// The kind of error returned by a blob provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum BlobsErrorKind {
    /// The blob does not exist.
    NotFound,
    /// The caller cannot access the blob or perform this operation.
    Denied,
    /// A size or resource limit was exceeded.
    TooLarge,
    /// The content is invalid or corrupt.
    InvalidData,
    /// The ID already names different content.
    Conflict,
    /// A storage failure not covered by another kind.
    Other,
}

/// A blob provider that denies all access.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoBlobs;

macro_rules! impl_blobs_for_pointer {
    ($t:ty) => {
        #[warn(clippy::missing_trait_methods)]
        impl<T: Blobs + ?Sized> Blobs for $t {
            type Error = T::Error;

            fn get(
                &self,
                id: BlobId,
            ) -> impl Future<Output = Result<Option<BlobMetadata>, Self::Error>> + Send {
                (**self).get(id)
            }

            fn read(
                &self,
                id: BlobId,
                limit: u64,
            ) -> impl Future<Output = Result<Vec<u8>, Self::Error>> + Send {
                (**self).read(id, limit)
            }

            fn put(
                &self,
                media_type: &str,
                content: &[u8],
            ) -> impl Future<Output = Result<(BlobId, BlobMetadata), Self::Error>> + Send {
                (**self).put(media_type, content)
            }
        }
    };
}

impl_blobs_for_pointer!(&T);
impl_blobs_for_pointer!(&mut T);
impl_blobs_for_pointer!(Box<T>);
impl_blobs_for_pointer!(Rc<T>);
impl_blobs_for_pointer!(Arc<T>);

impl fmt::Display for BlobsErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound => f.write_str("blob not found"),
            Self::Denied => f.write_str("blob access denied"),
            Self::TooLarge => f.write_str("blob limit exceeded"),
            Self::InvalidData => f.write_str("invalid blob data"),
            Self::Conflict => f.write_str("blob conflict"),
            Self::Other => f.write_str("blob storage failed"),
        }
    }
}

impl core::error::Error for BlobsErrorKind {}

impl fleet_core::Error<Self> for BlobsErrorKind {
    fn kind(&self) -> Self {
        *self
    }
}

impl Blobs for NoBlobs {
    type Error = BlobsErrorKind;

    fn get(
        &self,
        _id: BlobId,
    ) -> impl Future<Output = Result<Option<BlobMetadata>, Self::Error>> + Send {
        core::future::ready(Err(BlobsErrorKind::Denied))
    }

    fn read(
        &self,
        _id: BlobId,
        _limit: u64,
    ) -> impl Future<Output = Result<Vec<u8>, Self::Error>> + Send {
        core::future::ready(Err(BlobsErrorKind::Denied))
    }

    fn put(
        &self,
        _media_type: &str,
        _content: &[u8],
    ) -> impl Future<Output = Result<(BlobId, BlobMetadata), Self::Error>> + Send {
        core::future::ready(Err(BlobsErrorKind::Denied))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_canonical_blob_uris_round_trip() {
        for id in [0, 123, u128::MAX] {
            let uri = blob_uri(id.into());
            assert_eq!(parse_blob_uri(&uri), Some(id.into()));
        }
        for value in [
            "1",
            "fleet-blob:1",
            "fleet://blob/",
            "fleet://blob/+1",
            "fleet://blob/01",
            "fleet://blob/1#x",
            "fleet://blob/1?x",
            "fleet://blob/1/",
            "fleet://blob/1\n",
            "fleet://blob/340282366920938463463374607431768211456",
        ] {
            assert_eq!(parse_blob_uri(value), None);
        }
    }
}
