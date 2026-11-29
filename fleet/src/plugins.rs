use crate::{
    Config, ErrorChain, Fleet, PluginRoles, PluginToolCalls, ProviderCredentials, TaskHandles,
};
use core::{error::Error, time::Duration};
use fleet_core::JsonObject;
use fleet_wasm::{
    Wasm, WasmAgents, WasmBlobs, WasmCapabilities, WasmCommand, WasmComponent, WasmCredentials,
    WasmError, WasmMount, WasmOrigin, WasmProcessAccess, WasmProvider, WasmRegistry,
    WasmRequirements, WasmRoleAccess, WasmRoles, WasmToolCalls, WasmWorkspaceAccess,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    io::{self, Write as _},
    path::{Path, PathBuf},
    sync::Arc,
};

/// How long a plugin may take to describe its connections, configuration or requirements.
///
/// The limit applies while a call waits on the host, so a component that computes without
/// yielding is not interrupted.
pub const DESCRIBE_TIMEOUT: Duration = Duration::from_secs(10);

// === Configuration ===

/// A plugin source.
#[derive(Debug, Deserialize)]
#[serde(
    untagged,
    deny_unknown_fields,
    expecting = "a plugin takes either a path or a url"
)]
pub enum PluginConfig {
    /// A local component.
    Local {
        /// The component path.
        path: PathBuf,
    },
    /// A remote component pinned in the lockfile.
    Remote {
        /// The component URL, or an OCI reference prefixed with `oci://`.
        url: String,
    },
}

/// A provider of a bundled plugin and its approved capabilities.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderConfig {
    /// The plugin name.
    pub plugin: String,
    /// The configuration passed to the plugin.
    #[serde(default)]
    pub config: JsonObject,
    /// The approved capabilities.
    #[serde(default)]
    pub capabilities: ProviderCapabilities,
}

/// Access approved for a provider.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "capabilities are independently approved permissions"
)]
pub struct ProviderCapabilities {
    #[serde(default)]
    blobs: bool,
    #[serde(default)]
    http: Vec<String>,
    #[serde(default)]
    filesystem: Vec<PluginMount>,
    #[serde(default)]
    process: ProcessCapability,
    #[serde(default)]
    workers: bool,
    #[serde(default)]
    credentials: bool,
    #[serde(default)]
    workspaces: Vec<String>,
    #[serde(default)]
    roles: RoleCapability,
    #[serde(default)]
    agents: bool,
    #[serde(default)]
    tool_calls: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(untagged, expecting = "process takes a boolean or a list of commands")]
enum ProcessCapability {
    Enabled(bool),
    Commands(Vec<ProcessCommand>),
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct ProcessCommand {
    program: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: Vec<String>,
    #[serde(default)]
    inherit_env: bool,
    cwd: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(untagged)]
enum RoleCapability {
    Enabled(bool),
    Permission(RolePermission),
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum RolePermission {
    Read,
}

/// Access a provider config requires, in the shape of its capabilities.
///
/// Filesystem mounts have no host path, and workspace access names no providers.
#[derive(Debug, Serialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "requirements mirror independently approved permissions"
)]
pub struct ProviderRequirements {
    blobs: bool,
    http: Vec<String>,
    filesystem: Vec<RequiredMount>,
    process: ProcessCapability,
    workers: bool,
    credentials: bool,
    workspaces: bool,
    roles: RoleCapability,
    agents: bool,
    tool_calls: bool,
}

#[derive(Debug, Serialize)]
struct RequiredMount {
    guest_path: String,
    read_only: bool,
}

impl ProcessCapability {
    const fn grants(&self) -> bool {
        match self {
            Self::Enabled(enabled) => *enabled,
            Self::Commands(commands) => !commands.is_empty(),
        }
    }

    fn access(&self) -> io::Result<WasmProcessAccess> {
        match self {
            Self::Enabled(false) => Ok(WasmProcessAccess::None),
            Self::Enabled(true) => Ok(WasmProcessAccess::Any),
            Self::Commands(commands) => commands
                .iter()
                .map(ProcessCommand::command)
                .collect::<io::Result<_>>()
                .map(WasmProcessAccess::Commands),
        }
    }
}

impl Default for ProcessCapability {
    fn default() -> Self {
        Self::Enabled(false)
    }
}

impl ProcessCommand {
    fn command(&self) -> io::Result<WasmCommand> {
        if let Some(name) = self.env.iter().find(|name| !is_env_name(name)) {
            return Err(io::Error::other(format!(
                "invalid environment variable name {name:?}"
            )));
        }
        Ok(WasmCommand {
            program: self.program.clone(),
            args: self.args.clone(),
            cwd: self.cwd.clone(),
            inherit_env: self.inherit_env,
            env: self.env.clone(),
        })
    }
}

impl Default for RoleCapability {
    fn default() -> Self {
        Self::Enabled(false)
    }
}

fn is_env_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct PluginMount {
    host_path: PathBuf,
    guest_path: String,
    read_only: bool,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Lockfile {
    plugins: BTreeMap<String, LockedPlugin>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct LockedPlugin {
    url: String,
    sha256: String,
}

/// The bundled plugins, each compiled once for all of its providers.
pub struct Plugins {
    wasm: Wasm,
    plugins: BTreeMap<String, Result<Plugin, String>>,
}

/// A bundled plugin that is loaded.
pub struct Plugin {
    component: WasmComponent,
    schema: Option<JsonObject>,
}

// === Loading ===

impl Plugins {
    /// Compiles the bundled plugins and asks each for its config schema.
    ///
    /// A plugin that cannot be read or compiled is reported, and its providers fail to load.
    /// A plugin that cannot describe its config is reported and has no schema.
    pub async fn load(
        config: &Config,
        directory: &Path,
        cache: Option<&Path>,
    ) -> Result<Self, WasmError> {
        let wasm = Wasm::new()?;
        let lockfile = Lockfile::load(directory);
        let mut plugins = BTreeMap::new();
        for (name, plugin) in &config.plugins {
            let plugin =
                match compile(&wasm, name, plugin, directory, cache, lockfile.as_ref()).await {
                    Ok(component) => {
                        let schema = describe(name, "its config", wasm.schema(&component))
                            .await
                            .unwrap_or_else(|error| {
                                eprintln!(
                                    "Could not describe the config of plugin {name}: {}",
                                    ErrorChain(&*error)
                                );
                                None
                            });
                        Ok(Plugin { component, schema })
                    }
                    Err(error) => {
                        let error = ErrorChain(&*error).to_string();
                        eprintln!("Could not load plugin {name}: {error}");
                        Err(error)
                    }
                };
            plugins.insert(name.clone(), plugin);
        }
        Ok(Self { wasm, plugins })
    }

    /// Lists the bundled plugins, with why each one that is not loaded failed.
    pub const fn list(&self) -> &BTreeMap<String, Result<Plugin, String>> {
        &self.plugins
    }

    /// Returns the config schema of a loaded plugin, if it has one.
    pub fn schema(&self, plugin: &str) -> Option<&JsonObject> {
        self.plugins.get(plugin)?.as_ref().ok()?.schema()
    }

    /// Configures a provider of a bundled plugin.
    pub fn provider(
        &self,
        plugin: &str,
        config: &JsonObject,
        capabilities: WasmCapabilities,
    ) -> Result<WasmProvider, Box<dyn Error + Send + Sync>> {
        let component = &self.get(plugin)?.component;
        Ok(self.wasm.provider(component, config, capabilities)?)
    }

    /// Returns the access a provider config requires, if the plugin describes it.
    ///
    /// The plugin runs with nothing granted. Its requirements are checked like grants.
    pub async fn requirements(
        &self,
        plugin: &str,
        config: &JsonObject,
    ) -> Result<Option<ProviderRequirements>, Box<dyn Error + Send + Sync>> {
        let component = &self.get(plugin)?.component;
        let requirements = describe(
            plugin,
            "its requirements",
            self.wasm.requirements(component, config),
        )
        .await?;
        requirements
            .map(|requirements| {
                ProviderRequirements::new(requirements).map_err(|error| {
                    format!("plugin {plugin} returned invalid requirements: {error}").into()
                })
            })
            .transpose()
    }

    fn get(&self, plugin: &str) -> Result<&Plugin, Box<dyn Error + Send + Sync>> {
        Ok(self
            .plugins
            .get(plugin)
            .ok_or_else(|| format!("unknown plugin {plugin}"))?
            .as_ref()
            .map_err(|error| format!("plugin {plugin} could not be loaded: {error}"))?)
    }
}

impl Plugin {
    /// Returns the plugin's config schema, if it describes one.
    pub const fn schema(&self) -> Option<&JsonObject> {
        self.schema.as_ref()
    }
}

/// Waits up to [`DESCRIBE_TIMEOUT`] for a plugin to describe something.
async fn describe<T>(
    plugin: &str,
    what: &str,
    call: impl Future<Output = Result<T, WasmError>>,
) -> Result<T, Box<dyn Error + Send + Sync>> {
    Ok(tokio::time::timeout(DESCRIBE_TIMEOUT, call)
        .await
        .map_err(|_| format!("plugin {plugin} did not describe {what} within 10 seconds"))??)
}

async fn compile(
    wasm: &Wasm,
    name: &str,
    plugin: &PluginConfig,
    directory: &Path,
    cache: Option<&Path>,
    lockfile: Result<&Lockfile, &io::Error>,
) -> Result<WasmComponent, Box<dyn Error + Send + Sync>> {
    let bytes = match plugin {
        PluginConfig::Local { path } => {
            let path = directory.join(path);
            fs::read(&path).map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!("could not read {}: {error}", path.display()),
                )
            })?
        }
        PluginConfig::Remote { url } => {
            let cache = cache.ok_or("remote plugins need a cache directory")?;
            let locked = lockfile
                .map_err(|error| {
                    io::Error::new(
                        error.kind(),
                        format!("could not read plugins.lock: {error}"),
                    )
                })?
                .plugin(name, url)?;
            let path = cache.join(format!("{}.wasm", locked.sha256));
            let bytes = match fs::read(&path) {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    let bytes = download(&locked.url).await?;
                    locked.verify(&bytes)?;
                    write_file(&path, &bytes)?;
                    bytes
                }
                Err(error) => return Err(error.into()),
            };
            locked.verify(&bytes)?;
            bytes
        }
    };
    Ok(wasm.compile(&bytes)?)
}

/// Returns the capabilities approved for a provider.
///
/// Workspace providers are looked up by name in the registry for each call.
pub fn capabilities_for(
    capabilities: &ProviderCapabilities,
    registry: &Arc<WasmRegistry>,
    task_handles: &Arc<TaskHandles<WasmRegistry>>,
    fleet: &Fleet,
    name: &str,
    directory: &Path,
    credentials: &ProviderCredentials,
) -> Result<WasmCapabilities, Box<dyn Error + Send + Sync>> {
    let http = capabilities
        .http
        .iter()
        .map(|origin| origin.parse::<WasmOrigin>())
        .collect::<Result<_, _>>()?;
    let workspace_access = (!capabilities.workspaces.is_empty()).then(|| {
        let store = fleet.blob_store().clone();
        let locks = fleet.workspace_locks().clone();
        let names = capabilities.workspaces.clone();
        let registry = Arc::downgrade(registry);
        WasmWorkspaceAccess::new(move |agent| {
            let workspaces = WasmRegistry::new();
            for name in &names {
                if let Some(provider) = registry.upgrade().and_then(|registry| registry.get(name)) {
                    workspaces
                        .insert(name, provider)
                        .expect("registered namespaces are valid");
                }
            }
            fleet_workspaces::AgentWorkspaces::new(
                agent,
                store.agent_access(agent),
                store.clone(),
                locks.wrap(workspaces),
            )
        })
    });
    let blob_store = fleet.blob_store().clone();
    Ok(WasmCapabilities {
        blobs: capabilities.blobs.then(|| {
            WasmBlobs::new(blob_store.clone())
                .with_agents(move |id, call| blob_store.agent_blobs(id).for_call(call))
        }),
        http,
        filesystem: capabilities
            .filesystem
            .iter()
            .map(|mount| WasmMount {
                host_path: directory.join(&mount.host_path),
                guest_path: mount.guest_path.clone(),
                read_only: mount.read_only,
            })
            .collect(),
        process: capabilities.process.access()?,
        workers: capabilities.workers,
        credentials: capabilities
            .credentials
            .then(|| WasmCredentials::new(credentials.clone())),
        workspace_access,
        roles: match capabilities.roles {
            RoleCapability::Enabled(false) => None,
            RoleCapability::Enabled(true) => Some(roles(fleet, name)),
            RoleCapability::Permission(RolePermission::Read) => {
                Some(roles(fleet, name).read_only())
            }
        },
        agents: capabilities.agents.then(|| agents(fleet)),
        tool_calls: capabilities
            .tool_calls
            .then(|| tool_calls(fleet, task_handles)),
    })
}

impl PluginConfig {
    /// Returns access beyond Fleet that the plugin source requires, if any.
    pub const fn outside_access(&self) -> Option<&'static str> {
        match self {
            Self::Remote { .. } => Some("a remote URL"),
            Self::Local { .. } => None,
        }
    }
}

impl ProviderRequirements {
    fn new(requirements: WasmRequirements) -> Result<Self, Box<dyn Error + Send + Sync>> {
        for origin in &requirements.http {
            origin.parse::<WasmOrigin>()?;
        }
        let process = match requirements.process {
            WasmProcessAccess::None => ProcessCapability::Enabled(false),
            WasmProcessAccess::Any => ProcessCapability::Enabled(true),
            WasmProcessAccess::Commands(commands) => ProcessCapability::Commands(
                commands
                    .into_iter()
                    .map(|command| {
                        let command = ProcessCommand {
                            program: command.program,
                            args: command.args,
                            env: command.env,
                            inherit_env: command.inherit_env,
                            cwd: command.cwd,
                        };
                        command.command().map(|_| command)
                    })
                    .collect::<io::Result<_>>()?,
            ),
        };
        Ok(Self {
            blobs: requirements.blobs,
            http: requirements.http,
            filesystem: requirements
                .filesystem
                .into_iter()
                .map(|mount| RequiredMount {
                    guest_path: mount.guest_path,
                    read_only: mount.read_only,
                })
                .collect(),
            process,
            workers: requirements.workers,
            credentials: requirements.credentials,
            workspaces: requirements.workspaces,
            roles: match requirements.roles {
                WasmRoleAccess::None => RoleCapability::Enabled(false),
                WasmRoleAccess::Read => RoleCapability::Permission(RolePermission::Read),
                WasmRoleAccess::Write => RoleCapability::Enabled(true),
            },
            agents: requirements.agents,
            tool_calls: requirements.tool_calls,
        })
    }
}

/// Returns a config without the top-level properties its schema marks write-only.
pub fn withhold_secrets(schema: &JsonObject, config: &JsonObject) -> JsonObject {
    config
        .iter()
        .filter(|(name, _)| !is_secret(schema, name))
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}

/// Keeps the stored values of write-only top-level properties a config omits.
///
/// A write-only property the config gives as `null` is removed.
pub fn keep_secrets(schema: &JsonObject, stored: &JsonObject, config: &mut JsonObject) {
    let kept: Vec<_> = stored
        .iter()
        .filter(|(name, _)| is_secret(schema, name) && !config.contains_key(*name))
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    config.retain(|name, value| !(value.is_null() && is_secret(schema, name)));
    config.extend(kept);
}

fn is_secret(schema: &JsonObject, name: &str) -> bool {
    schema
        .get("properties")
        .and_then(|properties| properties.get(name))
        .and_then(|property| property.get("writeOnly"))
        == Some(&true.into())
}

impl ProviderConfig {
    /// Returns access beyond Fleet that the provider is approved for, if any.
    pub const fn outside_access(&self) -> Option<&'static str> {
        if !self.capabilities.http.is_empty() {
            Some("HTTP")
        } else if !self.capabilities.filesystem.is_empty() {
            Some("filesystem")
        } else if self.capabilities.process.grants() {
            Some("process")
        } else {
            None
        }
    }
}

fn roles(fleet: &Fleet, provider: &str) -> WasmRoles {
    let fleet = fleet.clone();
    let provider = provider.to_owned();
    WasmRoles::new(move |id| PluginRoles::new(fleet.clone(), &provider, id))
}

fn agents(fleet: &Fleet) -> WasmAgents {
    let store = fleet.blob_store().clone();
    WasmAgents::new(move |agent, call| {
        let access = store.agent_access(agent);
        match call {
            Some(call) => access.for_call(call),
            None => access,
        }
    })
}

fn tool_calls(fleet: &Fleet, task_handles: &Arc<TaskHandles<WasmRegistry>>) -> WasmToolCalls {
    let store = fleet.blob_store().clone();
    let task_handles = task_handles.clone();
    WasmToolCalls::new(move |agent, call| {
        PluginToolCalls::new(store.clone(), agent, call, task_handles.clone())
    })
}

// === Locking ===

/// Resolves remote plugins and writes the lockfile.
pub async fn lock(
    config: &Config,
    directory: &Path,
    cache: &Path,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let wasm = Wasm::new()?;
    let mut lockfile = Lockfile::default();

    for (name, plugin) in &config.plugins {
        let PluginConfig::Remote { url, .. } = plugin else {
            continue;
        };
        let bytes = download(url).await?;
        wasm.compile(&bytes)?;
        let sha256 = format!("{:x}", Sha256::digest(&bytes));
        write_file(&cache.join(format!("{sha256}.wasm")), &bytes)?;
        lockfile.plugins.insert(
            name.clone(),
            LockedPlugin {
                url: url.clone(),
                sha256,
            },
        );
    }

    let mut bytes = serde_json::to_vec_pretty(&lockfile)?;
    bytes.push(b'\n');
    write_file(&directory.join("plugins.lock"), &bytes)?;
    Ok(())
}

impl Lockfile {
    fn load(directory: &Path) -> io::Result<Self> {
        match fs::read(directory.join("plugins.lock")) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error),
        }
    }

    fn plugin(&self, name: &str, url: &str) -> io::Result<&LockedPlugin> {
        let plugin = self
            .plugins
            .get(name)
            .filter(|plugin| plugin.url == url)
            .ok_or_else(|| {
                io::Error::other(format!(
                    "plugin {name} is not locked for {url}; run fleet lock",
                ))
            })?;
        if plugin.sha256.len() != 64
            || !plugin
                .sha256
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid SHA-256 for plugin {name}"),
            ));
        }
        Ok(plugin)
    }
}

impl LockedPlugin {
    fn verify(&self, bytes: &[u8]) -> io::Result<()> {
        if format!("{:x}", Sha256::digest(bytes)) != self.sha256 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("plugin hash does not match the lockfile for {}", self.url),
            ));
        }
        Ok(())
    }
}

// === Files ===

async fn download(url: &str) -> Result<Vec<u8>, Box<dyn Error + Send + Sync>> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(120))
        .build()?;
    if let Some(reference) = url.strip_prefix("oci://") {
        return crate::oci::pull(&client, reference).await;
    }
    Ok(client
        .get(url)
        .send()
        .await?
        .error_for_status()?
        .bytes()
        .await?
        .to_vec())
}

fn write_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut random = [0; 8];
    getrandom::fill(&mut random).map_err(|error| io::Error::other(error.to_string()))?;
    let temporary = path.with_extension(format!("{:016x}.tmp", u64::from_ne_bytes(random)));
    let result = (|| {
        let mut file = fs::File::create_new(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, path)
    })();
    if result.is_err() {
        drop(fs::remove_file(&temporary));
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::assert_matches;
    use serde_json::json;

    #[test]
    fn roles_can_be_read_only() {
        let provider: ProviderConfig = serde_json::from_value(json!({
            "plugin": "agents",
            "capabilities": { "roles": "read", "agents": true },
        }))
        .unwrap();
        assert!(matches!(
            provider.capabilities.roles,
            RoleCapability::Permission(RolePermission::Read)
        ));
        let error = serde_json::from_value::<ProviderConfig>(json!({
            "plugin": "agents",
            "capabilities": { "roles": "write" },
        }))
        .err()
        .unwrap();
        assert!(error.is_data());
    }

    #[test]
    fn process_takes_a_boolean_or_exact_commands() {
        let process = |capabilities| {
            serde_json::from_value::<ProviderConfig>(json!({
                "plugin": "host",
                "capabilities": capabilities,
            }))
            .map(|provider| provider.capabilities.process)
        };

        assert_eq!(
            process(json!({})).unwrap(),
            ProcessCapability::Enabled(false)
        );
        assert_eq!(
            process(json!({ "process": false })).unwrap(),
            ProcessCapability::Enabled(false)
        );
        assert_eq!(
            process(json!({ "process": true })).unwrap(),
            ProcessCapability::Enabled(true)
        );
        assert_eq!(
            process(json!({
                "process": [
                    {
                        "program": "npx",
                    },
                    {
                        "program": "npx",
                        "args": ["-y", "@example/mcp-server"],
                        "env": ["EXAMPLE_API_KEY"],
                        "inherit_env": true,
                        "cwd": "/srv/example",
                    },
                ],
            }))
            .unwrap(),
            ProcessCapability::Commands(vec![
                ProcessCommand {
                    program: "npx".into(),
                    args: Vec::new(),
                    env: Vec::new(),
                    inherit_env: false,
                    cwd: None,
                },
                ProcessCommand {
                    program: "npx".into(),
                    args: vec!["-y".into(), "@example/mcp-server".into()],
                    env: vec!["EXAMPLE_API_KEY".into()],
                    inherit_env: true,
                    cwd: Some("/srv/example".into()),
                },
            ])
        );
        for command in [
            json!({ "args": [] }),
            json!({ "program": "npx", "envs": [] }),
        ] {
            let error = process(json!({ "process": [command] })).unwrap_err();
            assert_eq!(
                error.to_string(),
                "process takes a boolean or a list of commands"
            );
        }
    }

    #[test]
    fn process_env_names_are_letters_digits_and_underscores() {
        let access = |name| {
            serde_json::from_value::<ProviderConfig>(json!({
                "plugin": "host",
                "capabilities": {
                    "process": [
                        {
                            "program": "npx",
                            "env": [name],
                        },
                    ],
                },
            }))
            .unwrap()
            .capabilities
            .process
            .access()
        };

        for name in ["A", "_A", "API_KEY", "a1"] {
            let process = access(name).unwrap();
            assert_matches!(
                process,
                WasmProcessAccess::Commands(commands) if commands[0].env == [name]
            );
        }
        for name in ["DEMO=prefix", "", "1ABC", "A-B", "A.B", "A B", "Ä"] {
            let error = access(name).unwrap_err();
            assert_eq!(
                error.to_string(),
                format!("invalid environment variable name {name:?}")
            );
        }
        assert_eq!(
            access("A\0B").unwrap_err().to_string(),
            r#"invalid environment variable name "A\0B""#
        );
    }

    #[test]
    fn plugin_config_takes_only_one_source() {
        for value in [
            json!({}),
            json!({
                "path": "plugin.wasm",
                "url": "https://example.com/plugin.wasm",
            }),
            json!({
                "path": "plugin.wasm",
                "capabilities": {
                    "blobs": true,
                },
            }),
        ] {
            let error = serde_json::from_value::<PluginConfig>(value).unwrap_err();
            assert_eq!(error.to_string(), "a plugin takes either a path or a url");
        }
    }

    #[test]
    fn lockfile_requires_matching_source_and_digest() {
        let bytes = b"plugin";
        let lockfile = Lockfile {
            plugins: BTreeMap::from([(
                "example".into(),
                LockedPlugin {
                    url: "https://example.com/plugin.wasm".into(),
                    sha256: format!("{:x}", Sha256::digest(bytes)),
                },
            )]),
        };

        let plugin = lockfile
            .plugin("example", "https://example.com/plugin.wasm")
            .unwrap();
        plugin.verify(bytes).unwrap();
        let error = plugin.verify(b"changed").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);

        let error = lockfile
            .plugin("example", "https://example.com/other.wasm")
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Other);

        let error = lockfile
            .plugin("missing", "https://example.com/plugin.wasm")
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Other);
    }
}
