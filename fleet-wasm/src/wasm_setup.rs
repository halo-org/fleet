use crate::{WasmCommand, WasmProcessAccess, bindings::setup::exports::fleet::providers::setup};

/// Access a provider configuration requires, as its component reports it.
///
/// Requirements grant nothing. Fields mirror [`crate::WasmCapabilities`], without what only
/// an administrator chooses. Values are not validated.
#[derive(Clone, Debug, Default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "requirements mirror independently approved permissions"
)]
pub struct WasmRequirements {
    /// Whether model and tool calls need blobs.
    pub blobs: bool,
    /// Whether tools need database access.
    pub databases: bool,
    /// Origins that outgoing HTTP requests use, as written.
    pub http: Vec<String>,
    /// Origins that outgoing WebSocket connections use, as written.
    pub websockets: Vec<String>,
    /// Directories the provider needs.
    pub filesystem: Vec<WasmRequiredMount>,
    /// Programs the provider needs to run.
    pub process: WasmProcessAccess,
    /// Whether the provider needs private workers.
    pub workers: bool,
    /// Whether the provider needs its saved credentials.
    pub credentials: bool,
    /// Whether models and workers need a provider workspace.
    pub workspace: bool,
    /// Whether tool calls need workspace access.
    pub workspaces: bool,
    /// Role access tool calls need.
    pub roles: WasmRoleAccess,
    /// Skill access tool calls need.
    pub skills: WasmSkillAccess,
    /// Whether the provider needs agent access.
    pub agents: bool,
    /// Whether tools need to publish and message named children.
    pub agent_tasks: bool,
    /// Whether tools need read-only inspection.
    pub inspection: bool,
    /// Whether tool calls need to read or interrupt their agent's tool calls.
    pub tool_calls: bool,
    /// Whether tool calls need access to the tools of their agent's role.
    pub tool_access: bool,
    /// Registry access tool calls need.
    pub registry: WasmRegistryAccess,
}

/// A directory a provider needs, mounted at a host path an administrator chooses.
#[derive(Clone, Debug)]
pub struct WasmRequiredMount {
    /// The path visible to the provider.
    pub guest_path: String,
    /// Whether the directory and its contents can be read-only.
    pub read_only: bool,
}

/// Role access a provider needs.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum WasmRoleAccess {
    /// No role access.
    #[default]
    None,
    /// Reading roles.
    Read,
    /// Reading, writing and deleting roles.
    Write,
}

/// Skill access a provider needs.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum WasmSkillAccess {
    /// No skill access.
    #[default]
    None,
    /// Reading skills.
    Read,
    /// Reading, writing and deleting skills.
    Write,
}

/// Registry access a provider needs.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum WasmRegistryAccess {
    /// No registry access.
    #[default]
    None,
    /// Listing plugins and providers and previewing provider configs.
    Read,
    /// Also previewing plugins and writing and deleting plugins and providers.
    Write,
}

impl From<setup::RequiredAccess> for WasmRequirements {
    fn from(requirements: setup::RequiredAccess) -> Self {
        Self {
            blobs: requirements.blobs,
            databases: requirements.databases,
            http: requirements.http,
            websockets: requirements.websockets,
            filesystem: requirements
                .filesystem
                .into_iter()
                .map(|mount| WasmRequiredMount {
                    guest_path: mount.guest_path,
                    read_only: mount.read_only,
                })
                .collect(),
            process: match requirements.process {
                setup::ProcessAccess::None => WasmProcessAccess::None,
                setup::ProcessAccess::Any => WasmProcessAccess::Any,
                setup::ProcessAccess::Commands(commands) => WasmProcessAccess::Commands(
                    commands
                        .into_iter()
                        .map(|command| WasmCommand {
                            program: command.program,
                            args: command.args,
                            cwd: command.cwd,
                            inherit_env: command.inherit_env,
                            env: command.env,
                        })
                        .collect(),
                ),
            },
            workers: requirements.workers,
            credentials: requirements.credentials,
            workspace: requirements.workspace,
            workspaces: requirements.workspaces,
            roles: match requirements.roles {
                setup::RoleAccess::None => WasmRoleAccess::None,
                setup::RoleAccess::Read => WasmRoleAccess::Read,
                setup::RoleAccess::Write => WasmRoleAccess::Write,
            },
            skills: match requirements.skills {
                setup::SkillAccess::None => WasmSkillAccess::None,
                setup::SkillAccess::Read => WasmSkillAccess::Read,
                setup::SkillAccess::Write => WasmSkillAccess::Write,
            },
            agents: requirements.agents,
            agent_tasks: requirements.agent_tasks,
            inspection: requirements.inspection,
            tool_calls: requirements.tool_calls,
            tool_access: requirements.tool_access,
            registry: match requirements.registry {
                setup::RegistryAccess::None => WasmRegistryAccess::None,
                setup::RegistryAccess::Read => WasmRegistryAccess::Read,
                setup::RegistryAccess::Write => WasmRegistryAccess::Write,
            },
        }
    }
}
