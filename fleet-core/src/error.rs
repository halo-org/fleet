use crate::Timestamp;
use alloc::boxed::Box;
use core::convert::Infallible;

/// An error that can be classified.
///
/// Classifying an error into a [`kind`](Self::kind) lets callers respond to it programmatically
/// without knowing the concrete error type. The kind is usually an enum with each variant being a
/// high-level classification that may be acted on.
pub trait Error<K>: core::error::Error {
    /// Returns the kind of this error.
    fn kind(&self) -> K;

    /// Returns when retrying the failed call may succeed.
    ///
    /// Report [`Never`](Recovery::Never) when retrying fails until something else changes. Report
    /// [`At`](Recovery::At) only with a time the provider explicitly gave that is in the future,
    /// and never infer a time. Report [`Unknown`](Recovery::Unknown) otherwise, which is the
    /// default.
    fn recovery(&self) -> Recovery {
        Recovery::Unknown
    }
}

/// When retrying a failed call may succeed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Recovery {
    /// Retrying fails again until something else changes, such as configuration.
    Never,
    /// Retrying may succeed at an unknown time.
    Unknown,
    /// Retrying fails again until the given time.
    At(Timestamp),
}

impl<K> Error<K> for Infallible {
    fn kind(&self) -> K {
        #[expect(
            clippy::uninhabited_references,
            reason = "a reference to Infallible can never be constructed, so the dereference is unreachable"
        )]
        match *self {}
    }
}

impl<E, K> Error<K> for Box<E>
where
    E: Error<K>,
{
    fn kind(&self) -> K {
        (**self).kind()
    }

    fn recovery(&self) -> Recovery {
        (**self).recovery()
    }
}
