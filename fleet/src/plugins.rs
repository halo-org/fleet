use crate::{
    Config, ErrorChain, Fleet, NestedCalls, PluginRegistry, PluginRoles, PluginSkills,
    PluginToolAccess, PluginToolCalls, ProviderCredentials, StoredPlugin, WeakProviders,
};
use core::{error::Error, time::Duration};
use fleet_core::{ContentBlock, JsonObject, ToolOutput};
use fleet_store::{DatabaseRequest, DatabaseResult, StoreError};
use fleet_wasm::{
    DatabaseOperation, Wasm, WasmAgents, WasmBlobs, WasmCallState, WasmCapabilities, WasmCommand,
    WasmComponent, WasmCredentials, WasmDatabases, WasmDiscovery, WasmError, WasmMount, WasmOrigin,
    WasmPluginRegistry, WasmProcessAccess, WasmProvider, WasmRegistry, WasmRegistryAccess,
    WasmRequirements, WasmRoleAccess, WasmRoles, WasmSkillAccess, WasmSkills, WasmToolAccess,
    WasmToolCalls, WasmWebSocketOrigin, WasmWorkspaceAccess,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    io::{self, Write as _},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use url::Url;

/// How long a plugin may take to describe its connections, configuration or requirements.
///
/// The limit is wall-clock time, including time the call waits on the host.
pub const DESCRIBE_TIMEOUT: Duration = Duration::from_secs(10);

/// How long each request of a download may take.
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(120);

/// The largest response a download reads.
const MAX_DOWNLOAD_BYTES: usize = 128 * 1024 * 1024;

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

/// A provider of a plugin and its approved capabilities.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderConfig {
    /// The plugin name.
    pub plugin: String,
    /// The configuration passed to the plugin.
    #[serde(default)]
    pub config: JsonObject,
    /// The host allocation, stored separately from the API request.
    #[serde(skip)]
    pub workspace_id: Option<fleet_kit::WorkspaceId>,
    /// The approved capabilities.
    #[serde(default)]
    pub capabilities: ProviderCapabilities,
}

/// A concrete workspace selected by the administrator.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderWorkspace {
    pub name: fleet_kit::WorkspaceName,
    #[serde(default)]
    pub config: JsonObject,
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
    databases: bool,
    #[serde(default, skip_serializing_if = "core::ops::Not::not")]
    list_databases: bool,
    #[serde(default, skip_serializing_if = "core::ops::Not::not")]
    list_tasks: bool,
    #[serde(default)]
    http: Vec<String>,
    #[serde(default)]
    websockets: Vec<String>,
    #[serde(default)]
    filesystem: Vec<PluginMount>,
    #[serde(default)]
    process: ProcessCapability,
    #[serde(default)]
    workers: bool,
    #[serde(default)]
    credentials: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    workspace: Option<ProviderWorkspace>,
    #[serde(default)]
    workspaces: Vec<String>,
    #[serde(default)]
    roles: RoleCapability,
    #[serde(default)]
    skills: SkillCapability,
    #[serde(default)]
    agents: bool,
    #[serde(default)]
    agent_tasks: bool,
    #[serde(default)]
    tool_calls: bool,
    #[serde(default)]
    tool_access: bool,
    #[serde(default)]
    registry: RegistryCapability,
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

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(untagged)]
enum SkillCapability {
    Enabled(bool),
    Permission(SkillPermission),
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum SkillPermission {
    Read,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(untagged)]
enum RegistryCapability {
    Enabled(bool),
    Permission(RegistryPermission),
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum RegistryPermission {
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
    databases: bool,
    http: Vec<String>,
    websockets: Vec<String>,
    filesystem: Vec<RequiredMount>,
    process: ProcessCapability,
    workers: bool,
    credentials: bool,
    workspace: bool,
    workspaces: bool,
    roles: RoleCapability,
    skills: SkillCapability,
    agents: bool,
    agent_tasks: bool,
    tool_calls: bool,
    tool_access: bool,
    registry: RegistryCapability,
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

impl Default for SkillCapability {
    fn default() -> Self {
        Self::Enabled(false)
    }
}

impl Default for RegistryCapability {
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
    plugins: BTreeMap<String, PinnedPlugin>,
}

/// A remote component pinned by its SHA-256.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PinnedPlugin {
    /// The component URL, or an OCI reference prefixed with `oci://`.
    pub url: String,
    /// The SHA-256 of the component bytes in lowercase hexadecimal.
    pub sha256: String,
}

/// The bundled and installed plugins, each compiled once for all of its providers.
///
/// Bundled plugins come from `config.json` and do not change. Installed plugins change while
/// Fleet runs. A bundled plugin shadows an installed one of the same name.
pub struct Plugins {
    wasm: Arc<Wasm>,
    cache: Option<PathBuf>,
    media_dir: PathBuf,
    bundled: BTreeMap<String, PluginEntry>,
    installed: Mutex<BTreeMap<String, PluginEntry>>,
}

/// A plugin, where it comes from and whether it is loaded.
#[derive(Clone)]
pub struct PluginEntry {
    /// Where the plugin comes from.
    pub source: PluginSource,
    /// The loaded plugin, or why it could not be loaded.
    pub plugin: Result<Arc<Plugin>, String>,
}

/// Where a plugin comes from.
#[derive(Clone)]
pub enum PluginSource {
    /// `config.json`.
    Bundled {
        /// The URL of a remote component.
        url: Option<String>,
        /// The SHA-256 locked for a remote component.
        sha256: Option<String>,
    },
    /// The API, which stored this record.
    Installed(StoredPlugin),
}

/// A plugin that is loaded.
pub struct Plugin {
    component: WasmComponent,
    schema: Option<JsonObject>,
}

// === Loading ===

impl Plugins {
    /// Compiles the bundled and installed plugins and asks each for its config schema.
    ///
    /// A plugin that cannot be read, downloaded, verified or compiled is reported, and its
    /// providers fail to load. A plugin that cannot describe its config is reported and has
    /// no schema. An installed plugin shadowed by a bundled one, or whose record cannot be read,
    /// is reported and not loaded.
    pub async fn load(
        config: &Config,
        directory: &Path,
        cache: Option<&Path>,
        media_dir: PathBuf,
        installed: BTreeMap<String, StoredPlugin>,
    ) -> Result<Self, WasmError> {
        let mut plugins = Self {
            wasm: Arc::new(Wasm::new()?),
            cache: cache.map(Into::into),
            media_dir,
            bundled: BTreeMap::new(),
            installed: Mutex::default(),
        };
        let lockfile = Lockfile::load(directory);
        for (name, plugin) in &config.plugins {
            let name = name.as_ref();
            let source = match plugin {
                PluginConfig::Local { .. } => PluginSource::Bundled {
                    url: None,
                    sha256: None,
                },
                PluginConfig::Remote { url } => PluginSource::Bundled {
                    url: Some(url.clone()),
                    sha256: lockfile
                        .as_ref()
                        .ok()
                        .and_then(|lockfile| lockfile.plugin(name, url).ok())
                        .map(|locked| locked.sha256.clone()),
                },
            };
            let bytes = read(name, plugin, directory, cache, lockfile.as_ref()).await;
            let plugin = match bytes {
                Ok(bytes) => plugins.compile(name, bytes).await,
                Err(error) => Err(error),
            };
            plugins
                .bundled
                .insert(name.into(), PluginEntry::new(name, source, plugin));
        }
        for (name, stored) in installed {
            let plugin = if plugins.bundled.contains_key(&name) {
                Err("shadowed by a bundled plugin of the same name".into())
            } else if let Some(pinned) = &stored.plugin {
                plugins.load_pinned(&name, pinned).await
            } else {
                Err(crate::providers::INVALID_RECORD.into())
            };
            let entry = PluginEntry::new(&name, PluginSource::Installed(stored), plugin);
            plugins.installed().insert(name, entry);
        }
        Ok(plugins)
    }

    /// Lists the plugins by name, with a bundled plugin before an installed one it shadows.
    pub fn list(&self) -> Vec<(String, PluginEntry)> {
        let mut plugins: Vec<_> = self
            .bundled
            .iter()
            .chain(self.installed().iter())
            .map(|(name, entry)| (name.clone(), entry.clone()))
            .collect();
        plugins.sort_by(|(a, _), (b, _)| a.cmp(b));
        plugins
    }

    /// Returns a loaded plugin, preferring a bundled one.
    pub fn get(&self, plugin: &str) -> Result<Arc<Plugin>, Box<dyn Error + Send + Sync>> {
        let installed = self.installed();
        Ok(self
            .bundled
            .get(plugin)
            .or_else(|| installed.get(plugin))
            .ok_or_else(|| format!("unknown plugin {plugin}"))?
            .plugin
            .clone()
            .map_err(|error| format!("plugin {plugin} could not be loaded: {error}"))?)
    }

    /// Returns whether a plugin is bundled.
    pub fn is_bundled(&self, plugin: &str) -> bool {
        self.bundled.contains_key(plugin)
    }

    /// Returns an installed plugin.
    pub fn installed_plugin(&self, plugin: &str) -> Option<PluginEntry> {
        self.installed().get(plugin).cloned()
    }

    /// Puts a loaded plugin in place of any installed plugin of the same name.
    pub fn install(&self, name: &str, stored: StoredPlugin, plugin: Arc<Plugin>) {
        let entry = PluginEntry {
            source: PluginSource::Installed(stored),
            plugin: Ok(plugin),
        };
        self.installed().insert(name.into(), entry);
    }

    /// Removes an installed plugin.
    pub fn uninstall(&self, name: &str) {
        self.installed().remove(name);
    }

    /// Reads a pinned component from the cache, or downloads it into the cache, and loads it.
    pub async fn load_pinned(
        &self,
        name: &str,
        pinned: &PinnedPlugin,
    ) -> Result<Plugin, Box<dyn Error + Send + Sync>> {
        let cache = self
            .cache
            .as_deref()
            .ok_or("remote plugins need a cache directory")?;
        let bytes = pinned.read(cache).await?;
        self.compile(name, bytes).await
    }

    /// Downloads and loads a component, returning its SHA-256, and caches it if it loads.
    pub async fn fetch(
        &self,
        name: &str,
        url: &str,
    ) -> Result<(String, Plugin), Box<dyn Error + Send + Sync>> {
        let cache = self
            .cache
            .as_deref()
            .ok_or("remote plugins need a cache directory")?;
        let bytes = download(url).await?;
        let sha256 = format!("{:x}", Sha256::digest(&bytes));
        let path = cache.join(format!("{sha256}.wasm"));
        let plugin = self.compile(name, bytes.clone()).await?;
        write_file(&path, &bytes)?;
        Ok((sha256, plugin))
    }

    /// Configures a provider of a plugin.
    pub fn provider(
        &self,
        plugin: &Plugin,
        config: &JsonObject,
        capabilities: WasmCapabilities,
    ) -> Result<WasmProvider, WasmError> {
        self.wasm.provider(&plugin.component, config, capabilities)
    }

    /// Returns the access a provider config requires, if the plugin describes it.
    ///
    /// The plugin runs with nothing granted. Its requirements are checked like grants.
    pub async fn requirements(
        &self,
        name: &str,
        plugin: &Plugin,
        config: &JsonObject,
    ) -> Result<Option<ProviderRequirements>, Box<dyn Error + Send + Sync>> {
        let requirements = describe(
            name,
            "its requirements",
            self.wasm.requirements(&plugin.component, config),
        )
        .await?;
        requirements
            .map(|requirements| {
                ProviderRequirements::new(requirements).map_err(|error| {
                    format!("plugin {name} returned invalid requirements: {error}").into()
                })
            })
            .transpose()
    }

    /// Compiles a component on a blocking thread and asks it for its config schema.
    async fn compile(
        &self,
        name: &str,
        bytes: Vec<u8>,
    ) -> Result<Plugin, Box<dyn Error + Send + Sync>> {
        let wasm = self.wasm.clone();
        let component = tokio::task::spawn_blocking(move || wasm.compile(&bytes))
            .await
            .expect("compilation completes")?;
        let schema = describe(name, "its config", self.wasm.schema(&component))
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

    fn installed(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, PluginEntry>> {
        self.installed.lock().expect("plugin lock is not poisoned")
    }
}

impl PluginEntry {
    /// Records whether a plugin loaded, reporting why it did not.
    fn new(
        name: &str,
        source: PluginSource,
        plugin: Result<Plugin, Box<dyn Error + Send + Sync>>,
    ) -> Self {
        let plugin = plugin.map(Arc::new).map_err(|error| {
            let error = ErrorChain(&*error).to_string();
            eprintln!("Could not load plugin {name}: {error}");
            error
        });
        Self { source, plugin }
    }
}

impl Plugin {
    /// Returns the plugin's config schema, if it describes one.
    pub const fn schema(&self) -> Option<&JsonObject> {
        self.schema.as_ref()
    }

    /// Returns the names of the imported interfaces that contain functions, in order.
    pub fn imports(&self) -> Vec<String> {
        self.component.imports()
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

async fn read(
    name: &str,
    plugin: &PluginConfig,
    directory: &Path,
    cache: Option<&Path>,
    lockfile: Result<&Lockfile, &io::Error>,
) -> Result<Vec<u8>, Box<dyn Error + Send + Sync>> {
    Ok(match plugin {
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
            lockfile
                .map_err(|error| {
                    io::Error::new(
                        error.kind(),
                        format!("could not read plugins.lock: {error}"),
                    )
                })?
                .plugin(name, url)?
                .read(cache)
                .await?
        }
    })
}

/// Returns the capabilities approved for a provider.
///
/// Workspace providers are looked up by name in the registry for each call.
#[expect(
    clippy::too_many_arguments,
    reason = "capabilities draw on each part of Fleet"
)]
pub fn capabilities_for(
    plugins: &Plugins,
    capabilities: &ProviderCapabilities,
    registry: &Arc<WasmRegistry>,
    nested_calls: &Arc<NestedCalls<WasmRegistry>>,
    providers: &WeakProviders,
    fleet: &Fleet,
    name: &str,
    directory: &Path,
    credentials: &ProviderCredentials,
) -> Result<WasmCapabilities, Box<dyn Error + Send + Sync>> {
    if capabilities.agent_tasks && !capabilities.agents {
        return Err("agent_tasks requires agents".into());
    }
    let blob_store = fleet.blob_store().clone();
    Ok(WasmCapabilities {
        databases: capabilities
            .databases
            .then(|| databases(fleet, nested_calls)),
        discovery: discovery(fleet, nested_calls, capabilities),
        blobs: capabilities.blobs.then(|| {
            WasmBlobs::new(blob_store.clone())
                .with_media(fleet_media::Ffmpeg::new(
                    blob_store.clone(),
                    plugins.media_dir.clone(),
                ))
                .with_agents(move |id, _| blob_store.agent_blobs(id))
        }),
        http: capabilities
            .http
            .iter()
            .map(|origin| origin.parse::<WasmOrigin>())
            .collect::<Result<_, _>>()?,
        websockets: capabilities
            .websockets
            .iter()
            .map(|origin| origin.parse::<WasmWebSocketOrigin>())
            .collect::<Result<_, _>>()?,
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
        workspace: None,
        workspace_access: tool_workspaces(&capabilities.workspaces, registry, fleet),
        roles: match capabilities.roles {
            RoleCapability::Enabled(false) => None,
            RoleCapability::Enabled(true) => Some(roles(fleet, name)),
            RoleCapability::Permission(RolePermission::Read) => {
                Some(roles(fleet, name).read_only())
            }
        },
        skills: match capabilities.skills {
            SkillCapability::Enabled(false) => None,
            SkillCapability::Enabled(true) => Some(skills(fleet, name)),
            SkillCapability::Permission(SkillPermission::Read) => {
                Some(skills(fleet, name).read_only())
            }
        },
        agents: capabilities
            .agents
            .then(|| agents(fleet, registry, nested_calls, capabilities.agent_tasks)),
        tool_calls: Some(if capabilities.tool_calls {
            tool_calls(fleet, registry, nested_calls)
        } else {
            tool_calls(fleet, registry, nested_calls).bind_only()
        }),
        call_state: Some({
            let store = fleet.blob_store().clone();
            let calls = nested_calls.clone();
            WasmCallState::new(move |agent, call| {
                PluginToolAccess::new(store.clone(), agent, call, calls.clone())
            })
        }),
        tool_access: capabilities
            .tool_access
            .then(|| tool_access(fleet, nested_calls)),
        registry: match capabilities.registry {
            RegistryCapability::Enabled(false) => None,
            RegistryCapability::Enabled(true) => Some(registry_access(providers)),
            RegistryCapability::Permission(RegistryPermission::Read) => {
                Some(registry_access(providers).read_only())
            }
        },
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
        if requirements.agent_tasks && !requirements.agents {
            return Err("agent_tasks requires agents".into());
        }
        for origin in &requirements.http {
            origin.parse::<WasmOrigin>()?;
        }
        for origin in &requirements.websockets {
            origin.parse::<WasmWebSocketOrigin>()?;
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
            databases: requirements.databases,
            http: requirements.http,
            websockets: requirements.websockets,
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
            workspace: requirements.workspace,
            workspaces: requirements.workspaces,
            roles: match requirements.roles {
                WasmRoleAccess::None => RoleCapability::Enabled(false),
                WasmRoleAccess::Read => RoleCapability::Permission(RolePermission::Read),
                WasmRoleAccess::Write => RoleCapability::Enabled(true),
            },
            skills: match requirements.skills {
                WasmSkillAccess::None => SkillCapability::Enabled(false),
                WasmSkillAccess::Read => SkillCapability::Permission(SkillPermission::Read),
                WasmSkillAccess::Write => SkillCapability::Enabled(true),
            },
            agents: requirements.agents,
            agent_tasks: requirements.agent_tasks,
            tool_calls: requirements.tool_calls,
            tool_access: requirements.tool_access,
            registry: match requirements.registry {
                WasmRegistryAccess::None => RegistryCapability::Enabled(false),
                WasmRegistryAccess::Read => {
                    RegistryCapability::Permission(RegistryPermission::Read)
                }
                WasmRegistryAccess::Write => RegistryCapability::Enabled(true),
            },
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

fn tool_workspaces(
    names: &[String],
    registry: &Arc<WasmRegistry>,
    fleet: &Fleet,
) -> Option<WasmWorkspaceAccess> {
    (!names.is_empty()).then(|| {
        let store = fleet.blob_store().clone();
        let locks = fleet.workspace_locks().clone();
        let names = names.to_vec();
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
    })
}

impl ProviderConfig {
    pub const fn workspace(&self) -> Option<&ProviderWorkspace> {
        self.capabilities.workspace.as_ref()
    }

    pub fn allocate_workspace(&mut self) -> Result<(), crate::ProvidersError> {
        if self.capabilities.workspace.is_some() && self.workspace_id.is_none() {
            let mut bytes = [0; 16];
            getrandom::fill(&mut bytes)
                .map_err(|error| crate::ProvidersError::Load(error.to_string().into()))?;
            self.workspace_id = Some(u128::from_le_bytes(bytes).into());
        }
        Ok(())
    }

    pub fn backend(&self) -> Option<&str> {
        self.capabilities
            .workspace
            .as_ref()?
            .name
            .as_ref()
            .split_once(':')
            .map(|(name, _)| name)
    }

    pub fn same_backend(&self, other: &Self) -> bool {
        self.plugin == other.plugin
            && self.config == other.config
            && self.capabilities.filesystem == other.capabilities.filesystem
    }

    /// Returns access beyond Fleet that the provider is approved for, if any.
    pub const fn outside_access(&self) -> Option<&'static str> {
        if !self.capabilities.http.is_empty() {
            Some("HTTP")
        } else if !self.capabilities.websockets.is_empty() {
            Some("WebSockets")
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

fn skills(fleet: &Fleet, provider: &str) -> WasmSkills {
    let fleet = fleet.clone();
    let provider = provider.to_owned();
    WasmSkills::new(move |id| PluginSkills::new(fleet.clone(), &provider, id))
}

fn registry_access(providers: &WeakProviders) -> WasmPluginRegistry {
    WasmPluginRegistry::new(PluginRegistry::new(providers.clone()))
}

fn discovery(
    fleet: &Fleet,
    calls: &Arc<NestedCalls<WasmRegistry>>,
    capabilities: &ProviderCapabilities,
) -> BTreeMap<String, WasmDiscovery> {
    let mut grants = BTreeMap::new();
    if capabilities.list_databases {
        let store = fleet.blob_store().clone();
        let calls = calls.clone();
        grants.insert(
            "list_databases".into(),
            WasmDiscovery::new(move |agent, call| {
                let driver = calls.scope(agent, call).call;
                let store = store.clone();
                async move { store.list_databases(agent, driver).await }
            }),
        );
    }
    if capabilities.list_tasks {
        let store = fleet.blob_store().clone();
        let calls = calls.clone();
        grants.insert(
            "list_tasks".into(),
            WasmDiscovery::new(move |agent, call| {
                let driver = calls.scope(agent, call).call;
                let access = store.tool_call_access(agent, driver);
                async move { access.list_tasks().await }
            }),
        );
    }
    grants
}

fn databases(fleet: &Fleet, calls: &Arc<NestedCalls<WasmRegistry>>) -> WasmDatabases {
    let store = fleet.blob_store().clone();
    let calls = calls.clone();
    WasmDatabases::new(move |agent, call, operation| {
        let store = store.clone();
        let scope = calls.scope(agent, call);
        async move {
            let request = match operation {
                DatabaseOperation::Create => DatabaseRequest::Create,
                DatabaseOperation::Sql(input) => DatabaseRequest::Sql(input),
            };
            let result = store
                .database(agent, scope.call, &scope.keys, request)
                .await?;
            let (text, structured_content, is_error) = match result {
                DatabaseResult::Created(uri) => (uri, None, false),
                DatabaseResult::Rows(text) => {
                    let rows = serde_json::from_str(&text)?;
                    (text, Some(rows), false)
                }
                DatabaseResult::Rejected(message) => (message, None, true),
            };
            Ok::<_, StoreError>(ToolOutput {
                content: vec![ContentBlock::Text(text)],
                structured_content,
                is_error,
            })
        }
    })
}

fn agents(
    fleet: &Fleet,
    registry: &Arc<WasmRegistry>,
    nested_calls: &Arc<NestedCalls<WasmRegistry>>,
    agent_tasks: bool,
) -> WasmAgents {
    let store = fleet.blob_store().clone();
    let calls = nested_calls.clone();
    let agents = WasmAgents::new(move |agent, call| {
        let access = store.agent_access(agent);
        match call {
            Some(call) => {
                let scope = calls.scope(agent, call);
                access.for_call(scope.call).nested(scope.keys)
            }
            None => access,
        }
    });
    if !agent_tasks {
        return agents;
    }
    let store = fleet.blob_store().clone();
    let registry = Arc::downgrade(registry);
    let nested_calls = nested_calls.clone();
    agents.with_tasks(move |agent, call| {
        let scope = nested_calls.scope(agent, call);
        let agents = store
            .agent_task_access(agent, scope.call.clone())
            .nested(scope.keys);
        let access = store.tool_call_access(agent, scope.call);
        crate::plugin_tool_calls::PluginAgentTasks {
            agents,
            calls: PluginToolCalls::new(store.clone(), agent, access, registry.clone()),
        }
    })
}

fn tool_calls(
    fleet: &Fleet,
    registry: &Arc<WasmRegistry>,
    nested_calls: &Arc<NestedCalls<WasmRegistry>>,
) -> WasmToolCalls {
    let store = fleet.blob_store().clone();
    let registry = Arc::downgrade(registry);
    let nested_calls = nested_calls.clone();
    WasmToolCalls::new(move |agent, call| {
        let scope = nested_calls.scope(agent, call);
        let access = store.tool_call_access(agent, scope.call).nested(scope.keys);
        PluginToolCalls::new(store.clone(), agent, access, registry.clone())
    })
}

fn tool_access(fleet: &Fleet, nested_calls: &Arc<NestedCalls<WasmRegistry>>) -> WasmToolAccess {
    let store = fleet.blob_store().clone();
    let nested_calls = nested_calls.clone();
    WasmToolAccess::new(move |agent, call| {
        PluginToolAccess::new(store.clone(), agent, call, nested_calls.clone())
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
            name.to_string(),
            PinnedPlugin {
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

    fn plugin(&self, name: &str, url: &str) -> io::Result<&PinnedPlugin> {
        let plugin = self
            .plugins
            .get(name)
            .filter(|plugin| plugin.url == url)
            .ok_or_else(|| {
                io::Error::other(format!(
                    "plugin {name} is not locked for {url}; run fleet lock",
                ))
            })?;
        if !is_sha256(&plugin.sha256) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid SHA-256 for plugin {name}"),
            ));
        }
        Ok(plugin)
    }
}

impl PinnedPlugin {
    /// Checks that the URL and SHA-256 have valid forms.
    pub fn check(&self) -> io::Result<()> {
        check_url(&self.url)?;
        if !is_sha256(&self.sha256) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "sha256 must be 64 lowercase hexadecimal digits",
            ));
        }
        Ok(())
    }

    /// Reads the component from the cache, or downloads it into the cache if it is missing.
    ///
    /// The component is verified either way.
    async fn read(&self, cache: &Path) -> Result<Vec<u8>, Box<dyn Error + Send + Sync>> {
        self.check()?;
        let path = cache.join(format!("{}.wasm", self.sha256));
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let bytes = download(&self.url).await?;
                self.verify(&bytes)?;
                write_file(&path, &bytes)?;
                return Ok(bytes);
            }
            Err(error) => return Err(error.into()),
        };
        self.verify(&bytes)?;
        Ok(bytes)
    }

    fn verify(&self, bytes: &[u8]) -> io::Result<()> {
        let sha256 = format!("{:x}", Sha256::digest(bytes));
        if sha256 != self.sha256 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "the component from {} has SHA-256 {sha256}, not {}",
                    self.url, self.sha256
                ),
            ));
        }
        Ok(())
    }
}

fn is_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

// === Files ===

/// Downloads a component from a URL or an OCI reference.
///
/// Each request has [`DOWNLOAD_TIMEOUT`], and each response at most [`MAX_DOWNLOAD_BYTES`].
async fn download(url: &str) -> Result<Vec<u8>, Box<dyn Error + Send + Sync>> {
    check_url(url)?;
    let client = reqwest::Client::builder()
        .timeout(DOWNLOAD_TIMEOUT)
        .build()?;
    if let Some(reference) = url.strip_prefix("oci://") {
        return crate::oci::pull(&client, reference).await;
    }
    body(client.get(url).send().await?.error_for_status()?).await
}

/// Reads a response body of at most [`MAX_DOWNLOAD_BYTES`].
pub async fn body(
    mut response: reqwest::Response,
) -> Result<Vec<u8>, Box<dyn Error + Send + Sync>> {
    let too_large = || format!("the response exceeds {MAX_DOWNLOAD_BYTES} bytes");
    if response.content_length().is_some_and(|length| {
        usize::try_from(length).map_or(true, |length| length > MAX_DOWNLOAD_BYTES)
    }) {
        return Err(too_large().into());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if bytes.len().saturating_add(chunk.len()) > MAX_DOWNLOAD_BYTES {
            return Err(too_large().into());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn check_url(url: &str) -> io::Result<()> {
    let valid = url.strip_prefix("oci://").map_or_else(
        || Url::parse(url).is_ok_and(|url| matches!(url.scheme(), "http" | "https")),
        crate::oci::is_reference,
    );
    if !valid {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{url:?} is not an HTTP or HTTPS URL or a valid oci:// reference"),
        ));
    }
    Ok(())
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
    fn skills_can_be_read_only() {
        let provider: ProviderConfig = serde_json::from_value(json!({
            "plugin": "skills",
            "capabilities": { "skills": "read" },
        }))
        .unwrap();
        assert_eq!(
            provider.capabilities.skills,
            SkillCapability::Permission(SkillPermission::Read)
        );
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
                PinnedPlugin {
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
