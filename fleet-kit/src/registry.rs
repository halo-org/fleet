use alloc::vec::Vec;
use core::fmt;
use fleet_core::JsonObject;

/// Manages a host's plugins and providers.
///
/// Values are JSON objects in the shapes of the host's own API. Versions are unique within the
/// host, so a recreated plugin or provider has a new version.
///
/// A write rejected with [`PreconditionFailed`](RegistryErrorKind::PreconditionFailed) or
/// [`InvalidRequest`](RegistryErrorKind::InvalidRequest) changes nothing. Writing a plugin or
/// provider identical to the stored one succeeds without changing its version, so retrying a
/// write that succeeded also succeeds.
pub trait Registry {
    /// The error type returned by this provider.
    type Error: fleet_core::Error<RegistryErrorKind> + Send + 'static;

    /// Lists the plugins.
    fn plugins(&self) -> impl Future<Output = Result<Vec<JsonObject>, Self::Error>> + Send;

    /// Describes the component at a URL, and how the providers of the named plugin would change.
    fn preview_plugin(
        &self,
        url: &str,
        name: Option<&str>,
    ) -> impl Future<Output = Result<JsonObject, Self::Error>> + Send;

    /// Installs or upgrades a plugin if its version matches.
    ///
    /// An `expected` version of `None` installs the plugin only if it is not installed.
    fn put_plugin(
        &self,
        name: &str,
        plugin: &JsonObject,
        expected: Option<u128>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// Removes an installed plugin if its version matches.
    fn delete_plugin(
        &self,
        name: &str,
        expected: u128,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// Lists the providers, without the secrets in their configs.
    fn providers(&self) -> impl Future<Output = Result<Vec<JsonObject>, Self::Error>> + Send;

    /// Returns the access a provider config requires.
    ///
    /// With the name of a stored provider of the same plugin, secrets the config omits are taken
    /// from that provider.
    fn preview_provider(
        &self,
        plugin: &str,
        config: &JsonObject,
        name: Option<&str>,
    ) -> impl Future<Output = Result<JsonObject, Self::Error>> + Send;

    /// Creates or replaces a provider if its version matches.
    ///
    /// An `expected` version of `None` creates the provider only if it does not exist. A
    /// replacement with the same plugin keeps the stored secrets its config omits.
    fn put_provider(
        &self,
        name: &str,
        provider: &JsonObject,
        expected: Option<u128>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// Deletes a provider if its version matches.
    fn delete_provider(
        &self,
        name: &str,
        expected: u128,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;
}

/// The kind of error returned by a registry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RegistryErrorKind {
    /// The plugin's or provider's version does not match the expected version.
    PreconditionFailed,
    /// The host rejects the request.
    InvalidRequest,
    /// An error not covered by any other kind.
    Other,
}

impl fmt::Display for RegistryErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::PreconditionFailed => "version does not match",
            Self::InvalidRequest => "invalid request",
            Self::Other => "other error",
        })
    }
}
