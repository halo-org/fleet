#![expect(
    clippy::significant_drop_tightening,
    reason = "Fleet holds providers, which own WebAssembly handles for as long as it runs"
)]

//! An AI agent harness.

mod admin_auth;
#[cfg(test)]
mod agentic;
mod api;
mod api_types;
mod authentication;
mod authentication_api;
mod authentication_error;
mod blob_api;
mod config;
mod conventions;
mod credential_store;
mod directories;
mod error_chain;
mod error_handler;
mod fleet;
mod idle_handler;
mod notification_api;
mod notifications;
mod oauth;
mod oauth_api;
mod oauth_callback;
mod oauth_challenge;
mod oauth_client;
mod oauth_discovery;
mod oci;
mod plugin_registry;
mod plugin_roles;
mod plugin_skills;
mod plugin_tool_access;
mod plugin_tool_calls;
mod plugins;
mod provider_store;
mod providers;
mod registry;
mod roles;
mod sandbox;
mod sandbox_oauth;
mod server;
mod signals;
mod skill_api;
mod subscription;
mod task_models;
mod web_push;
mod workspace_locks;

pub(crate) use self::{
    admin_auth::AdminToken,
    api_types::{
        ApiAgent, ApiAgentActivity, ApiAgentUpdates, ApiEvent, ApiMessage, ApiMessageRecord,
        ApiPreview, ApiPreviewKind, ApiPreviewSelection, ApiProvider, ApiRole, ApiRoleDefinition,
        ApiToolCallRecord, CreateAgentRequest, ErrorDetails, ErrorResponse, EventsQuery,
        InterruptAgentRequest, InterruptToolCallsRequest, SinceQuery,
    },
    authentication::{Authentication, PreparedConnections, ProviderCredentials},
    authentication_error::AuthenticationError,
    config::Config,
    credential_store::CredentialStore,
    error_chain::ErrorChain,
    error_handler::ErrorHandler,
    fleet::{Fleet, FleetError},
    idle_handler::IdleHandler,
    notifications::Notifications,
    oauth_client::AutomaticClient,
    plugin_registry::PluginRegistry,
    plugin_roles::PluginRoles,
    plugin_skills::PluginSkills,
    plugin_tool_access::{NestedCalls, PluginToolAccess},
    plugin_tool_calls::PluginToolCalls,
    plugins::{
        PinnedPlugin, Plugin, PluginConfig, PluginEntry, PluginSource, Plugins, ProviderConfig,
        ProviderRequirements,
    },
    provider_store::{ProviderStore, StoredPlugin, StoredProvider},
    providers::{
        PluginPreview, ProviderEntry, ProviderReplacement, ProviderStatus, Providers,
        ProvidersError, WeakProviders,
    },
    roles::RoleDefinition,
    sandbox_oauth::SandboxOAuth,
    task_models::TaskModels,
    workspace_locks::WorkspaceLocks,
};

use core::{error::Error, net::SocketAddr, pin::pin, time::Duration};
use futures_util::future;
use std::{
    ffi::OsString,
    io,
    path::{Path, PathBuf},
    process::ExitCode,
};

const ADMIN_TOKEN_VARIABLE: &str = "FLEET_ADMIN_TOKEN";
const USAGE: &str = "usage: fleet [lock | sandbox <directory>]";

enum Command {
    Serve,
    Lock,
    Sandbox(PathBuf),
}

fn main() -> ExitCode {
    let admin_token = std::env::var_os(ADMIN_TOKEN_VARIABLE);
    // SAFETY: No other threads have started. Removal keeps the token from child processes.
    unsafe {
        std::env::remove_var(ADMIN_TOKEN_VARIABLE);
    }

    rustls::crypto::aws_lc_rs::default_provider()
        .install_default()
        .expect("can install TLS provider");

    let tokio_runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("can build tokio runtime");

    match tokio_runtime.block_on(start(admin_token)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Fleet failed: {}", ErrorChain(error.as_ref()));
            ExitCode::FAILURE
        }
    }
}

async fn start(admin_token: Option<OsString>) -> Result<(), Box<dyn Error + Send + Sync>> {
    let command = {
        let mut arguments = std::env::args_os().skip(1);
        let command = match arguments.next() {
            None => Command::Serve,
            Some(command) if command == "lock" => Command::Lock,
            Some(command) if command == "sandbox" => {
                Command::Sandbox(arguments.next().ok_or(USAGE)?.into())
            }
            _ => return Err(USAGE.into()),
        };
        if arguments.next().is_some() {
            return Err(USAGE.into());
        }
        command
    };
    if let Command::Sandbox(directory) = command {
        return sandbox(&directory, admin_token).await;
    }

    let config_dir = directories::create_config_dir()?;
    let config = load_config(&config_dir)?;
    let cache_dir = directories::create_cache_dir()?;
    if matches!(command, Command::Lock) {
        crate::plugins::lock(&config, &config_dir, &cache_dir).await?;
        eprintln!("Updated {}", config_dir.join("plugins.lock").display());
        return Ok(());
    }

    let admin_token = admin_token.ok_or_else(|| format!("{ADMIN_TOKEN_VARIABLE} must be set"))?;
    let admin_token = AdminToken::new(&admin_token)?;

    let data_dir = directories::create_data_dir()?;
    let address = config.listen;
    let (fleet, providers) = open(config, &config_dir, &cache_dir, &data_dir).await?;
    serve(admin_token, fleet, providers, address).await
}

/// Opens Fleet with its stores in `data_dir`.
///
/// Plugins and providers that cannot be loaded are reported instead of failing.
async fn open(
    config: Config,
    config_dir: &Path,
    cache_dir: &Path,
    data_dir: &Path,
) -> Result<(Fleet, Providers), Box<dyn Error + Send + Sync>> {
    let store = fleet_store::Store::open(data_dir.join("fleet.db"))?;
    let fleet = Fleet::new(store, None);
    let authentication = Authentication::open(
        &data_dir.join("authentication"),
        config.public_url().map(|public_url| {
            AutomaticClient::new(public_url, config.oauth_client_metadata_url.as_ref())
        }),
        fleet.idle_handler().clone(),
    )
    .await?;
    let notifications = Notifications::open(&data_dir.join("notifications")).await?;
    let provider_store = ProviderStore::open(&data_dir.join("providers"))?;
    let installed = provider_store.plugins()?;
    let media_dir = directories::reset_media_cache(cache_dir, data_dir);
    let plugins = Plugins::load(&config, config_dir, Some(cache_dir), media_dir, installed).await?;
    let providers = Providers::open(
        provider_store,
        plugins,
        config_dir,
        &authentication,
        &fleet,
        config.tool_access_budget_bytes,
    )
    .await?;
    let fleet = fleet
        .with_authentication(authentication)
        .with_notifications(notifications)
        .with_providers(providers.clone())
        .with_configuration(config);
    Ok((fleet, providers))
}

async fn sandbox(
    directory: &Path,
    admin_token: Option<OsString>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let config = load_config(directory)?;
    let address = config.listen;
    let admin_token = if let Some(token) = admin_token {
        AdminToken::new(&token)?
    } else {
        let token = crate::oauth::random_value()?;
        eprintln!("Admin token: {token}");
        AdminToken::new(token.as_ref())?
    };
    let (fleet, providers) = crate::sandbox::open(config, directory).await?;
    serve(admin_token, fleet, providers, address).await
}

fn load_config(directory: &Path) -> io::Result<Config> {
    Config::load(directory).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!(
                "could not load {}: {error}",
                directory.join("config.json").display(),
            ),
        )
    })
}

async fn serve(
    admin_token: AdminToken,
    fleet: Fleet,
    providers: Providers,
    address: SocketAddr,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let registry = providers.registry();
    let agents = fleet.run(registry, registry, registry);
    let result = run(
        admin_token,
        fleet.clone(),
        agents,
        address,
        Some(Duration::from_secs(10)),
    )
    .await;
    providers.shutdown().await;
    result?;
    Ok(())
}

async fn run(
    admin_token: AdminToken,
    fleet: Fleet,
    agents: impl Future<Output = ()> + Send,
    address: SocketAddr,
    shutdown_timeout: Option<Duration>,
) -> io::Result<()> {
    let shutdown = async {
        future::select(
            pin!(signals::wait_for_shutdown()),
            pin!(fleet.wait_for_shutdown()),
        )
        .await;
        fleet.shutdown();
    };

    let server = async {
        let result = server::run(
            shutdown,
            admin_token,
            fleet.clone(),
            address,
            shutdown_timeout,
        )
        .await;
        fleet.shutdown();
        result
    };

    let (result, ()) = future::join(server, agents).await;

    result
}
