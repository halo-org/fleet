use crate::conventions::Name;
use crate::roles::RoleRequest;
use crate::{
    Authentication, AutomaticClient, Config, ErrorChain, Fleet, Plugins, ProviderConfig,
    ProviderStore, Providers, SandboxOAuth,
};
use core::{
    error::Error,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
};
use fleet_store::Store;
use std::{
    collections::BTreeMap,
    ffi::OsStr,
    fs, io,
    path::{Path, PathBuf},
};
use url::Url;

/// Opens a sandbox from its config and directory.
///
/// Stores are kept in memory. Plugins must be local, providers may use only
/// capabilities within Fleet, and sign-in reaches only the sandbox's OAuth
/// provider. Providers and roles are seeded from the directory's `providers`
/// and `roles` subdirectories.
pub async fn open(
    config: Config,
    directory: &Path,
) -> Result<(Fleet, Providers), Box<dyn Error + Send + Sync>> {
    open_store(config, directory, Store::memory()?).await
}

async fn open_store(
    config: Config,
    directory: &Path,
    store: Store,
) -> Result<(Fleet, Providers), Box<dyn Error + Send + Sync>> {
    for (name, plugin) in &config.plugins {
        if let Some(access) = plugin.outside_access() {
            return Err(
                format!("plugin {name} uses {access}, which the sandbox does not allow").into(),
            );
        }
    }
    let provider = SandboxOAuth::new(oauth_base(config.listen));
    let fleet = Fleet::new(store, None).with_sandbox(provider.clone());
    let client = config.public_url().map(|public_url| {
        AutomaticClient::new(public_url, config.oauth_client_metadata_url.as_ref())
    });
    let authentication =
        Authentication::sandbox(provider, client, fleet.idle_handler().clone()).await?;
    let plugins = Plugins::load(
        &config,
        directory,
        None,
        std::env::temp_dir(),
        BTreeMap::new(),
    )
    .await?;
    let store = ProviderStore::memory()?;
    seed_providers(&store, &directory.join("providers")).await?;
    let providers = Providers::open(
        store,
        plugins,
        directory,
        &authentication,
        &fleet,
        config.tool_access_budget_bytes,
    )
    .await?;
    let fleet = fleet
        .with_authentication(authentication)
        .with_providers(providers.clone())
        .with_configuration(config);
    seed_roles(&fleet, &directory.join("roles")).await?;
    Ok((fleet, providers))
}

fn oauth_base(listen: SocketAddr) -> Url {
    let ip = match listen.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => Ipv4Addr::LOCALHOST.into(),
        IpAddr::V6(ip) if ip.is_unspecified() => Ipv6Addr::LOCALHOST.into(),
        ip => ip,
    };
    let address = SocketAddr::new(ip, listen.port());
    format!("http://{address}/sandbox/oauth")
        .parse()
        .expect("a socket address forms a URL")
}

/// Stores providers from their files, reporting and skipping files that cannot be parsed.
async fn seed_providers(
    store: &ProviderStore,
    directory: &Path,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    for path in json_files(directory)? {
        match read_provider(&path) {
            Ok((name, mut provider)) => {
                provider.allocate_workspace()?;
                store.put(name.into(), provider, None).await?;
            }
            Err(error) => eprintln!("Could not load {}: {}", path.display(), ErrorChain(&*error)),
        }
    }
    Ok(())
}

fn read_provider(path: &Path) -> Result<(Name, ProviderConfig), Box<dyn Error + Send + Sync>> {
    let name = path
        .file_stem()
        .and_then(OsStr::to_str)
        .ok_or("invalid provider name")?
        .parse()?;
    Ok((name, serde_json::from_slice(&fs::read(path)?)?))
}

async fn seed_roles(fleet: &Fleet, directory: &Path) -> Result<(), Box<dyn Error + Send + Sync>> {
    for path in json_files(directory)? {
        let name: Name = path
            .file_stem()
            .and_then(OsStr::to_str)
            .and_then(|name| name.parse().ok())
            .ok_or_else(|| format!("invalid role name: {}", path.display()))?;
        let key = format!("sandbox:{name}");
        let request: RoleRequest = serde_json::from_slice(&fs::read(&path)?)
            .map_err(|error| format!("could not load {}: {error}", path.display()))?;
        let role = request
            .into_role(name)
            .map_err(|error| format!("could not load {}: {error}", path.display()))?;
        fleet.put_role(key, role, None).await?;
    }
    Ok(())
}

/// Lists a directory's JSON files in order, or nothing if it does not exist.
fn json_files(directory: &Path) -> io::Result<Vec<PathBuf>> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut paths = entries
        .map(|entry| entry.map(|entry| entry.path()))
        .filter(|path| {
            path.as_ref()
                .map_or(true, |path| path.extension() == Some(OsStr::new("json")))
        })
        .collect::<Result<Vec<_>, _>>()?;
    paths.sort();
    Ok(paths)
}

#[cfg(test)]
mod tests;
