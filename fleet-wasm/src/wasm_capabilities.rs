use crate::{
    WasmAgents, WasmBlobs, WasmCredentials, WasmError, WasmOrigin, WasmPluginRegistry,
    WasmProcessAccess, WasmRoles, WasmSkills, WasmToolAccess, WasmToolCalls, WasmWebSocketOrigin,
    WasmWorkspaceAccess,
};
use core::{fmt, mem};
use std::{path::PathBuf, sync::Arc};
use wasmtime_wasi::{FsPerms, WasiCtx, filesystem::WasiFilesystemCtx};

/// Access granted to a WebAssembly provider.
///
/// Defaults to no access. Components may import every host interface regardless.
/// Fleet interface calls without the matching grant are denied, except binding task
/// handles and signaling detach timers. HTTP requests are denied unless an origin is
/// listed, and only mounted directories are visible.
#[derive(Clone, Debug, Default)]
pub struct WasmCapabilities {
    /// Blobs available to model and tool calls.
    pub blobs: Option<WasmBlobs>,
    /// Database operations available to tools.
    pub databases: Option<crate::WasmDatabases>,
    /// Whether private workers may outlive individual provider calls.
    pub workers: bool,
    /// Origins that outgoing HTTP requests may use.
    pub http: Vec<WasmOrigin>,
    /// Origins that outgoing WebSocket connections may use. Independent of HTTP.
    pub websockets: Vec<WasmWebSocketOrigin>,
    /// Directories available to the provider.
    pub filesystem: Vec<WasmMount>,
    /// Programs that can run with host permissions outside the WASI sandbox.
    pub process: WasmProcessAccess,
    /// Credentials available to this provider.
    pub credentials: Option<WasmCredentials>,
    /// Roles available to tool calls.
    pub roles: Option<WasmRoles>,
    /// Skills available to tool calls.
    pub skills: Option<WasmSkills>,
    /// The workspace for generation, compaction and their private workers.
    pub workspace: Option<WasmWorkspaceAccess>,
    /// Role-driven workspaces available to tool calls.
    pub workspace_access: Option<WasmWorkspaceAccess>,
    /// Agents available within tool calls and workspace resolution.
    pub agents: Option<WasmAgents>,
    /// Read-only inspection within tool calls.
    pub inspection: Option<crate::WasmInspection>,
    /// Access to the calling agent's own tool calls, available within tool calls.
    ///
    /// Access restricted to binding handles and signaling detach timers is not a grant.
    pub tool_calls: Option<WasmToolCalls>,
    /// Private checkpoints for tool calls. This is not a capability grant.
    pub call_state: Option<crate::WasmCallState>,
    /// The tools of the calling agent's role, available within tool calls.
    pub tool_access: Option<WasmToolAccess>,
    /// Plugins and providers that tool calls can manage.
    pub registry: Option<WasmPluginRegistry>,
}

/// A Fleet capability that calls are denied without.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WasmCapability {
    Blobs,
    Databases,
    Workers,
    Process,
    Credentials,
    Roles,
    Skills,
    WorkspaceAccess,
    Agents,
    Inspection,
    ToolCalls,
    ToolAccess,
    Registry,
}

/// A host directory exposed to a WebAssembly provider.
#[derive(Clone, Debug)]
pub struct WasmMount {
    /// The directory on the host.
    pub host_path: PathBuf,
    /// The path visible to the provider.
    pub guest_path: String,
    /// Whether the directory and its contents are read-only.
    pub read_only: bool,
}

impl WasmCapabilities {
    pub(crate) fn granted(&self) -> Arc<[WasmCapability]> {
        WasmCapability::ALL
            .into_iter()
            .filter(|capability| self.grants(*capability))
            .collect()
    }

    const fn grants(&self, capability: WasmCapability) -> bool {
        match capability {
            WasmCapability::Blobs => self.blobs.is_some(),
            WasmCapability::Databases => self.databases.is_some(),
            WasmCapability::Workers => self.workers,
            WasmCapability::Process => self.process.grants(),
            WasmCapability::Credentials => self.credentials.is_some(),
            WasmCapability::Roles => self.roles.is_some(),
            WasmCapability::Skills => self.skills.is_some(),
            WasmCapability::WorkspaceAccess => {
                self.workspace_access.is_some() || self.workspace.is_some()
            }
            WasmCapability::Agents => self.agents.is_some(),
            WasmCapability::Inspection => self.inspection.is_some(),
            WasmCapability::ToolCalls => match &self.tool_calls {
                Some(tool_calls) => tool_calls.grants(),
                None => false,
            },
            WasmCapability::ToolAccess => self.tool_access.is_some(),
            WasmCapability::Registry => self.registry.is_some(),
        }
    }

    pub(crate) fn open_filesystem(&self) -> Result<WasiFilesystemCtx, WasmError> {
        let mut builder = WasiCtx::builder();
        for mount in &self.filesystem {
            let permissions = if mount.read_only {
                FsPerms::ReadOnly
            } else {
                FsPerms::ReadWrite
            };
            builder
                .preopened_dir(&mount.host_path, &mount.guest_path, permissions)
                .map_err(|error| {
                    WasmError::runtime(error.context(format!(
                        "failed to mount {} at {}",
                        mount.host_path.display(),
                        mount.guest_path,
                    )))
                })?;
        }

        Ok(mem::take(builder.build().filesystem()))
    }
}

impl WasmCapability {
    const ALL: [Self; 13] = [
        Self::Blobs,
        Self::Databases,
        Self::Workers,
        Self::Process,
        Self::Credentials,
        Self::Roles,
        Self::Skills,
        Self::WorkspaceAccess,
        Self::Agents,
        Self::Inspection,
        Self::ToolCalls,
        Self::ToolAccess,
        Self::Registry,
    ];

    pub(crate) fn denial(self) -> String {
        format!("this provider was not granted {self}")
    }
}

impl fmt::Display for WasmCapability {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Blobs => "blobs",
            Self::Databases => "databases",
            Self::Workers => "workers",
            Self::Process => "process",
            Self::Credentials => "credentials",
            Self::Roles => "roles",
            Self::Skills => "skills",
            Self::WorkspaceAccess => "workspace access",
            Self::Agents => "agents",
            Self::Inspection => "inspection",
            Self::ToolCalls => "tool calls",
            Self::ToolAccess => "tool access",
            Self::Registry => "registry",
        })
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        WasmAgents, WasmCapability, WasmEnvironment, WasmState,
        bindings::{
            agents, blobs, credentials, registry, roles, skills, tool_access, tool_calls, types,
            workers, workspace_access,
        },
    };
    use core::assert_matches;
    use fleet_core::{AgentId, BlobId, MessageId};
    use fleet_kit::WorkspaceId;
    use wasmtime::{
        Config, Engine, Store,
        component::{Accessor, HasSelf},
    };

    type Host = HasSelf<WasmState>;

    fn run(test: impl AsyncFnOnce(&Accessor<WasmState>)) {
        run_with(WasmEnvironment::default(), test);
    }

    fn run_with(environment: WasmEnvironment, test: impl AsyncFnOnce(&Accessor<WasmState>)) {
        let mut config = Config::new();
        config.wasm_component_model_async(true);
        let state = WasmState::new(environment, None);
        let mut store = Store::new(&Engine::new(&config).unwrap(), state);
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(store.run_concurrent(async |accessor| test(accessor).await))
            .unwrap();
    }

    fn agent() -> types::AgentId {
        AgentId::from(1).into()
    }

    fn configured() -> types::Configured {
        types::Configured {
            name: "example".into(),
            config: "{}".into(),
        }
    }

    #[test]
    fn ungranted_credentials_and_workers_are_denied() {
        run(async |accessor| {
            let errors = [
                <Host as credentials::HostWithStore<WasmState>>::get(accessor, "key".into())
                    .await
                    .map(drop),
                <Host as credentials::HostWithStore<WasmState>>::reject(
                    accessor,
                    "key".into(),
                    Some("token".into()),
                    None,
                )
                .await
                .map(drop),
                <Host as workers::HostWithStore<WasmState>>::connect(
                    accessor,
                    "key".into(),
                    Vec::new(),
                )
                .await
                .unwrap()
                .map(drop),
            ];

            assert_eq!(
                errors.map(Result::unwrap_err),
                [
                    "this provider was not granted credentials",
                    "this provider was not granted credentials",
                    "this provider was not granted workers",
                ]
            );
        });
    }

    #[test]
    fn ungranted_blobs_are_denied() {
        let blob = || BlobId::from(1).into();
        run(async |accessor| {
            for error in [
                <Host as blobs::HostWithStore<WasmState>>::get(accessor, blob())
                    .await
                    .map(drop),
                <Host as blobs::HostWithStore<WasmState>>::read(accessor, blob(), 1)
                    .await
                    .map(drop),
                <Host as blobs::HostWithStore<WasmState>>::put(
                    accessor,
                    "text/plain".into(),
                    Vec::new(),
                )
                .await
                .map(drop),
            ] {
                let error = error.unwrap_err();
                assert_matches!(error.kind, blobs::BlobsErrorKind::Denied);
                assert_eq!(error.message, "this provider was not granted blobs");
            }
        });
    }

    #[test]
    fn ungranted_roles_are_denied() {
        let role = roles::Role {
            name: "role".into(),
            parameters: Vec::new(),
            model: configured(),
            tools: Vec::new(),
            toolkits: Vec::new(),
            system_prompt: String::new(),
            compaction: None,
            extensions: "{}".into(),
        };
        let version = roles::RoleVersion { high: 0, low: 1 };
        run(async |accessor| {
            for error in [
                <Host as roles::HostWithStore<WasmState>>::list(accessor)
                    .await
                    .map(drop),
                <Host as roles::HostWithStore<WasmState>>::get(accessor, "role".into())
                    .await
                    .map(drop),
                <Host as roles::HostWithStore<WasmState>>::put(accessor, "key".into(), role, None)
                    .await,
                <Host as roles::HostWithStore<WasmState>>::delete(
                    accessor,
                    "key".into(),
                    "role".into(),
                    version,
                )
                .await,
            ] {
                let error = error.unwrap_err();
                assert_matches!(error.kind, roles::RolesErrorKind::Other);
                assert_eq!(error.message, "this provider was not granted roles");
            }
        });
    }

    #[test]
    fn ungranted_skills_are_denied() {
        let version = || skills::SkillVersion { high: 0, low: 1 };
        run(async |accessor| {
            for error in [
                <Host as skills::HostWithStore<WasmState>>::list(accessor)
                    .await
                    .map(drop),
                <Host as skills::HostWithStore<WasmState>>::get(accessor, "pdf".into())
                    .await
                    .map(drop),
                <Host as skills::HostWithStore<WasmState>>::read(
                    accessor,
                    "pdf".into(),
                    "SKILL.md".into(),
                )
                .await
                .map(drop),
                <Host as skills::HostWithStore<WasmState>>::write(
                    accessor,
                    "key".into(),
                    "pdf".into(),
                    "SKILL.md".into(),
                    Vec::new(),
                    skills::SkillPrecondition::Any,
                )
                .await,
                <Host as skills::HostWithStore<WasmState>>::delete_file(
                    accessor,
                    "key".into(),
                    "pdf".into(),
                    "notes.md".into(),
                    None,
                )
                .await,
                <Host as skills::HostWithStore<WasmState>>::delete(
                    accessor,
                    "key".into(),
                    "pdf".into(),
                    version(),
                )
                .await,
            ] {
                let error = error.unwrap_err();
                assert_matches!(error.kind, skills::SkillsErrorKind::Other);
                assert_eq!(error.message, "this provider was not granted skills");
            }
        });
    }

    #[test]
    fn ungranted_registry_is_denied() {
        let version = || registry::Version { high: 0, low: 1 };
        let calls = async |accessor: &Accessor<WasmState>| {
            [
                <Host as registry::HostWithStore<WasmState>>::list_plugins(accessor)
                    .await
                    .map(drop),
                <Host as registry::HostWithStore<WasmState>>::preview_plugin(
                    accessor,
                    "https://example.com/plugin.wasm".into(),
                    None,
                )
                .await
                .map(drop),
                <Host as registry::HostWithStore<WasmState>>::put_plugin(
                    accessor,
                    "custom".into(),
                    "{}".into(),
                    None,
                )
                .await,
                <Host as registry::HostWithStore<WasmState>>::delete_plugin(
                    accessor,
                    "custom".into(),
                    version(),
                )
                .await,
                <Host as registry::HostWithStore<WasmState>>::list_providers(accessor)
                    .await
                    .map(drop),
                <Host as registry::HostWithStore<WasmState>>::preview_provider(
                    accessor,
                    "roles".into(),
                    "{}".into(),
                    None,
                )
                .await
                .map(drop),
                <Host as registry::HostWithStore<WasmState>>::put_provider(
                    accessor,
                    "work".into(),
                    "{}".into(),
                    None,
                )
                .await,
                <Host as registry::HostWithStore<WasmState>>::delete_provider(
                    accessor,
                    "work".into(),
                    version(),
                )
                .await,
            ]
        };
        run(async |accessor| {
            for error in calls(accessor).await {
                let error = error.unwrap_err();
                assert_matches!(error.kind, registry::RegistryErrorKind::AccessDenied);
                assert_eq!(error.message, "this provider was not granted registry");
            }
        });

        let environment = WasmEnvironment {
            granted: [WasmCapability::Registry].into(),
            ..WasmEnvironment::default()
        };
        run_with(environment, async |accessor| {
            for error in calls(accessor).await {
                let error = error.unwrap_err();
                assert_matches!(error.kind, registry::RegistryErrorKind::Other);
                assert_eq!(
                    error.message,
                    "the registry is not available in this operation"
                );
            }
        });
    }

    #[test]
    fn ungranted_agents_are_denied() {
        let query = agents::EventQuery {
            from: None,
            until: None,
            direction: agents::EventDirection::Forward,
            limit: 1,
        };
        run(async |accessor| {
            for error in [
                <Host as agents::HostWithStore<WasmState>>::get(accessor, agent())
                    .await
                    .map(drop),
                <Host as agents::HostWithStore<WasmState>>::events(accessor, agent(), query)
                    .await
                    .map(drop),
                <Host as agents::HostWithStore<WasmState>>::wait_for_turn_end(
                    accessor,
                    agent(),
                    MessageId::from(1).into(),
                )
                .await
                .map(drop),
                <Host as agents::HostWithStore<WasmState>>::create(
                    accessor,
                    "key".into(),
                    types::Configured {
                        name: "example".into(),
                        config: "[]".into(),
                    },
                    "{}".into(),
                )
                .await
                .map(drop),
                <Host as agents::HostWithStore<WasmState>>::send(
                    accessor,
                    "key".into(),
                    agent(),
                    Vec::new(),
                )
                .await
                .map(drop),
                <Host as agents::HostWithStore<WasmState>>::edit(
                    accessor,
                    "key".into(),
                    MessageId::from(1).into(),
                    Vec::new(),
                )
                .await,
                <Host as agents::HostWithStore<WasmState>>::withdraw(
                    accessor,
                    "key".into(),
                    MessageId::from(1).into(),
                )
                .await,
                <Host as agents::HostWithStore<WasmState>>::consumed(
                    accessor,
                    MessageId::from(1).into(),
                )
                .await
                .map(drop),
            ] {
                let error = error.unwrap_err();
                assert_matches!(error.kind, agents::AgentsErrorKind::AccessDenied);
                assert_eq!(error.message, "this provider was not granted agents");
            }
        });

        let store = fleet_store::Store::memory().unwrap();
        let environment = WasmEnvironment {
            agents: Some(WasmAgents::new(move |agent, _| store.agent_access(agent))),
            granted: [WasmCapability::Agents].into(),
            ..WasmEnvironment::default()
        };
        run_with(environment, async |accessor| {
            let error = <Host as agents::HostWithStore<WasmState>>::get(accessor, agent())
                .await
                .unwrap_err();
            assert_matches!(error.kind, agents::AgentsErrorKind::Other);
            assert_eq!(error.message, "agents are not available in this operation");
        });
    }

    #[test]
    fn ungranted_tool_calls_are_denied() {
        run(async |accessor| {
            for error in [
                <Host as tool_calls::HostWithStore<WasmState>>::request_turn_end(
                    accessor,
                    "key".into(),
                )
                .await
                .map(drop),
                <Host as tool_calls::HostWithStore<WasmState>>::withdraw_turn_end(
                    accessor,
                    "id".into(),
                )
                .await,
                <Host as tool_calls::HostWithStore<WasmState>>::state(accessor, None, Vec::new())
                    .await
                    .map(drop),
                <Host as tool_calls::HostWithStore<WasmState>>::interrupt(
                    accessor,
                    "key".into(),
                    Vec::new(),
                )
                .await,
            ] {
                let error = error.unwrap_err();
                assert_matches!(error.kind, tool_calls::ToolCallsErrorKind::Other);
                assert_eq!(error.message, "this provider was not granted tool calls");
            }
        });
    }

    #[test]
    fn ungranted_tool_access_is_denied() {
        let tool = || types::ToolKey::Tool("read".into());
        run(async |accessor| {
            for error in [
                <Host as tool_access::HostWithStore<WasmState>>::list(accessor)
                    .await
                    .map(drop),
                <Host as tool_access::HostWithStore<WasmState>>::call(
                    accessor,
                    "key".into(),
                    tool(),
                    "{}".into(),
                )
                .await
                .map(drop),
                <Host as tool_access::HostWithStore<WasmState>>::checkpoint(
                    accessor,
                    Vec::new(),
                    Vec::new(),
                )
                .await,
            ] {
                let error = error.unwrap_err();
                assert_matches!(error.kind, types::ToolAccessErrorKind::Other);
                assert_eq!(error.message, "this provider was not granted tool access");
            }
        });
    }

    #[test]
    fn ungranted_workspace_access_is_denied() {
        let binding = || workspace_access::WorkspaceBinding {
            context: types::WorkspaceContext {
                workspace: configured(),
                agent_id: agent(),
                id: WorkspaceId::from(1).into(),
            },
            directory: None,
        };
        let file = types::WorkspaceWrite {
            path: "file".into(),
            content: Vec::new(),
            expected: None,
            create_parents: false,
        };
        let command = types::WorkspaceCommand {
            id: "command".into(),
            program: "true".into(),
            args: Vec::new(),
            env: Vec::new(),
            cwd: None,
            pipe_stdin: false,
            timeout_ms: Some(1000),
            output_limit: Some(1),
        };
        run(async |accessor| {
            for error in [
                <Host as workspace_access::HostWithStore<WasmState>>::open(accessor)
                    .await
                    .map(drop),
                <Host as workspace_access::HostWithStore<WasmState>>::read(
                    accessor,
                    binding(),
                    "file".into(),
                    1,
                )
                .await
                .map(drop),
                <Host as workspace_access::HostWithStore<WasmState>>::write(
                    accessor,
                    binding(),
                    file,
                )
                .await,
                <Host as workspace_access::HostWithStore<WasmState>>::spawn(
                    accessor,
                    binding(),
                    false,
                    command,
                )
                .await
                .map(drop),
            ] {
                let error = error.unwrap_err();
                assert_matches!(error.kind, types::WorkspacesErrorKind::Other);
                assert_eq!(
                    error.message,
                    "this provider was not granted workspace access"
                );
            }
        });
    }
}
