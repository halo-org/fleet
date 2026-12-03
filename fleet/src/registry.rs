//! Plugin and provider operations as the API presents them.
//!
//! The HTTP routes and the registry interface of plugins share these, so both validate, change
//! and describe plugins and providers in the same way.

use crate::api::ApiError;
use crate::api_types::{
    ApiPlugin, ApiPluginPreview, ApiProviderPreview, ApiProviderTools, PluginPreviewRequest,
    PluginRequest, ProviderPreviewRequest,
};
use crate::{
    ApiProvider, ErrorChain, PinnedPlugin, ProviderConfig, ProviderReplacement, ProviderStatus,
    Providers, ProvidersError,
};

/// Lists the plugins, as `GET /plugins` does.
pub fn plugins(providers: &Providers) -> Vec<ApiPlugin> {
    providers
        .plugins()
        .list()
        .into_iter()
        .map(|(name, entry)| ApiPlugin::new(name, entry))
        .collect()
}

/// Describes the component at a URL, as `POST /plugin-previews` does.
pub async fn preview_plugin(
    providers: &Providers,
    request: PluginPreviewRequest,
) -> Result<ApiPluginPreview, ApiError> {
    let preview = providers
        .preview_plugin(request.url, request.name)
        .await
        .map_err(|error| plugin_error("preview", error))?;
    Ok(ApiPluginPreview::new(preview))
}

/// Installs or upgrades a plugin, as `PUT /plugins/{name}` does.
pub async fn put_plugin(
    providers: &Providers,
    name: &str,
    request: PluginRequest,
    expected: Option<u128>,
) -> Result<(), ApiError> {
    let plugin = PinnedPlugin {
        url: request.url,
        sha256: request.sha256,
    };
    let replacements = request
        .providers
        .into_iter()
        .map(|(provider, replacement)| {
            let replacement = ProviderReplacement {
                version: replacement.version,
                config: replacement.config,
                capabilities: replacement.capabilities,
            };
            (provider, replacement)
        })
        .collect();
    let action = if expected.is_some() {
        "upgrade"
    } else {
        "install"
    };
    providers
        .put_plugin(name.into(), plugin, replacements, expected)
        .await
        .map_err(|error| plugin_error(action, error))
}

/// Removes an installed plugin, as `DELETE /plugins/{name}` does.
pub async fn delete_plugin(
    providers: &Providers,
    name: &str,
    expected: u128,
) -> Result<(), ApiError> {
    providers
        .delete_plugin(name.into(), expected)
        .await
        .map_err(|error| plugin_error("delete", error))
}

/// Lists the providers, as `GET /providers` does.
pub fn providers(providers: &Providers) -> Vec<ApiProvider> {
    providers
        .list()
        .into_iter()
        .map(|(name, (entry, plugin))| ApiProvider::new(name, entry, plugin.as_deref()))
        .collect()
}

/// Lists a provider's tools and toolkits, as `GET /providers/{name}/tools` does.
pub async fn provider_tools(
    providers: &Providers,
    name: &str,
) -> Result<ApiProviderTools, ApiError> {
    if !crate::roles::valid_name(name) {
        return Err(ProvidersError::InvalidName.into());
    }
    let tool_list = async || {
        providers
            .registry()
            .tool_list(name)
            .await
            .map_err(|error| ApiError::ProviderFailed(ErrorChain(&error).to_string()))
    };
    let list = match tool_list().await? {
        Some(list) => list,
        None => match providers.status(name).await {
            Some(ProviderStatus::Loaded) => tool_list().await?.ok_or(ApiError::ProviderNotFound)?,
            Some(ProviderStatus::Failed(reason)) => {
                return Err(ApiError::ProviderFailed(format!(
                    "provider {name} is not loaded: {reason}"
                )));
            }
            None => return Err(ApiError::ProviderNotFound),
        },
    };
    Ok(ApiProviderTools::from(&*list))
}

/// Returns the access a provider config requires, as `POST /provider-previews` does.
pub async fn preview_provider(
    providers: &Providers,
    request: ProviderPreviewRequest,
) -> Result<ApiProviderPreview, ApiError> {
    let requirements = providers
        .preview(request.plugin, request.config, request.name)
        .await
        .map_err(|error| match error {
            ProvidersError::Load(source) => ApiError::BadRequest(format!(
                "Could not preview provider: {}",
                ErrorChain(source.as_ref())
            )),
            error => error.into(),
        })?;
    Ok(ApiProviderPreview { requirements })
}

/// Creates or replaces a provider, as `PUT /providers/{name}` does.
pub async fn put_provider(
    providers: &Providers,
    name: &str,
    provider: ProviderConfig,
    expected: Option<u128>,
) -> Result<(), ApiError> {
    providers
        .put(name.into(), provider, expected)
        .await
        .map_err(ApiError::from)
}

/// Deletes a provider, as `DELETE /providers/{name}` does.
pub async fn delete_provider(
    providers: &Providers,
    name: &str,
    expected: u128,
) -> Result<(), ApiError> {
    providers
        .delete(name.into(), expected)
        .await
        .map_err(ApiError::from)
}

fn plugin_error(action: &str, error: ProvidersError) -> ApiError {
    match error {
        ProvidersError::InvalidName => ApiError::BadRequest(
            "Plugin names may contain only ASCII letters, digits, - and _".into(),
        ),
        ProvidersError::Load(source) => ApiError::BadRequest(format!(
            "Could not {action} plugin: {}",
            ErrorChain(source.as_ref())
        )),
        error => error.into(),
    }
}
