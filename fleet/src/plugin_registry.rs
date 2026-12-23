use crate::api::ApiError;
use crate::api_types::{PluginPreviewRequest, ProviderPreviewRequest};
use crate::{Providers, ProvidersError, WeakProviders};
use core::{error::Error, fmt};
use fleet_core::JsonObject;
use fleet_kit::{Registry, RegistryErrorKind};
use hyper::StatusCode;
use serde::{Serialize, de::DeserializeOwned};

/// Plugins and providers that a plugin provider's tool calls can manage.
///
/// Each operation is the API's, with its validation, effects and error messages. Values have the
/// JSON shapes of the API.
pub struct PluginRegistry(WeakProviders);

/// An error returned by [`PluginRegistry`], with the message the API gives.
#[derive(Debug)]
pub struct PluginRegistryError {
    kind: RegistryErrorKind,
    message: String,
}

impl PluginRegistry {
    /// Creates registry access that does not keep the providers alive.
    pub const fn new(providers: WeakProviders) -> Self {
        Self(providers)
    }

    fn providers(&self) -> Result<Providers, PluginRegistryError> {
        self.0
            .upgrade()
            .ok_or_else(|| ApiError::from(ProvidersError::ShuttingDown).into())
    }
}

impl Registry for PluginRegistry {
    type Error = PluginRegistryError;

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "listings are read from memory"
    )]
    async fn plugins(&self) -> Result<Vec<JsonObject>, PluginRegistryError> {
        Ok(crate::registry::plugins(&self.providers()?)
            .iter()
            .map(object)
            .collect())
    }

    async fn preview_plugin(
        &self,
        url: &str,
        name: Option<&str>,
    ) -> Result<JsonObject, PluginRegistryError> {
        let request = PluginPreviewRequest {
            url: url.into(),
            name: name
                .map(|name| crate::api::parse_name(name, "plugin"))
                .transpose()?,
        };
        let preview = crate::registry::preview_plugin(&self.providers()?, request).await?;
        Ok(object(&preview))
    }

    async fn put_plugin(
        &self,
        name: &str,
        plugin: &JsonObject,
        expected: Option<u128>,
    ) -> Result<(), PluginRegistryError> {
        let name = crate::api::parse_name(name, "plugin")?;
        let request = request(plugin)?;
        crate::registry::put_plugin(&self.providers()?, name, request, expected).await?;
        Ok(())
    }

    async fn delete_plugin(&self, name: &str, expected: u128) -> Result<(), PluginRegistryError> {
        crate::registry::delete_plugin(&self.providers()?, name, expected).await?;
        Ok(())
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "listings are read from memory"
    )]
    async fn providers(&self) -> Result<Vec<JsonObject>, PluginRegistryError> {
        Ok(crate::registry::providers(&self.providers()?)
            .iter()
            .map(object)
            .collect())
    }

    async fn preview_provider(
        &self,
        plugin: &str,
        config: &JsonObject,
        name: Option<&str>,
    ) -> Result<JsonObject, PluginRegistryError> {
        let request = ProviderPreviewRequest {
            plugin: plugin.into(),
            config: config.clone(),
            name: name.map(Into::into),
        };
        let preview = crate::registry::preview_provider(&self.providers()?, request).await?;
        Ok(object(&preview))
    }

    async fn put_provider(
        &self,
        name: &str,
        provider: &JsonObject,
        expected: Option<u128>,
    ) -> Result<(), PluginRegistryError> {
        let name = crate::api::parse_name(name, "provider")?;
        let provider = request(provider)?;
        crate::registry::put_provider(&self.providers()?, name, provider, expected).await?;
        Ok(())
    }

    async fn delete_provider(&self, name: &str, expected: u128) -> Result<(), PluginRegistryError> {
        crate::registry::delete_provider(
            &self.providers()?,
            name,
            expected,
            crate::WorkspaceCleanup::Release,
        )
        .await?;
        Ok(())
    }
}

/// Reads a request body from a JSON object, as the API reads it from a request.
fn request<T: DeserializeOwned>(object: &JsonObject) -> Result<T, PluginRegistryError> {
    serde_json::from_value(object.clone().into())
        .map_err(|error| ApiError::BadRequest(error.to_string()).into())
}

fn object(value: &impl Serialize) -> JsonObject {
    serde_json::to_value(value)
        .and_then(serde_json::from_value)
        .expect("API responses are JSON objects")
}

impl From<ApiError> for PluginRegistryError {
    fn from(error: ApiError) -> Self {
        let (status, _, message) = error.details();
        let kind = match status {
            StatusCode::PRECONDITION_FAILED => RegistryErrorKind::PreconditionFailed,
            StatusCode::BAD_REQUEST => RegistryErrorKind::InvalidRequest,
            _ => RegistryErrorKind::Other,
        };
        let message = message.into();
        if status == StatusCode::INTERNAL_SERVER_ERROR {
            error.log();
        }
        Self { kind, message }
    }
}

impl fmt::Display for PluginRegistryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl Error for PluginRegistryError {}

impl fleet_core::Error<RegistryErrorKind> for PluginRegistryError {
    fn kind(&self) -> RegistryErrorKind {
        self.kind
    }
}
