#![expect(
    clippy::significant_drop_tightening,
    reason = "provider and connection ownership lasts through operation and stream cleanup"
)]

//! WebAssembly providers for [`fleet_core`] and [`fleet_kit`].
//!
//! Components implement the contracts in `wit/`. Compiled components can be
//! reused across providers. Ordinary calls use fresh guest state and pooled resources.
//! They yield to the async caller about every 10 milliseconds while they compute, so
//! dropping a call stops it even if the guest never awaits. The host never ends a slow
//! call itself.
//! Registries route `namespace:item` names to configured providers. Provider config
//! is available through the `configuration` import and is separate from call config.
//! WASI 0.3 capabilities are configured per provider. Components may import every
//! host interface. Fleet interface calls without the matching [`WasmCapabilities`]
//! grant are denied, except binding task handles and signaling detach timers.
//! Imports the host cannot satisfy fail when a provider is configured. WASI operations require
//! a Tokio runtime with I/O and time enabled, as do host processes.
//! Clocks and randomness are available. The guest does not inherit environment
//! variables or standard streams, and raw sockets are unavailable. Outgoing HTTP
//! requests are denied unless they target an approved [`WasmOrigin`].
//! Outgoing WebSocket connections require a separate [`WasmWebSocketOrigin`] grant.
//! The process capability runs host programs outside the WASI sandbox, either any
//! program or only the exact commands listed in [`WasmProcessAccess`].
//! Blob imports delegate through [`WasmBlobs`]. Model calls have read-only access by ID.
//! An agent-scoped factory supplies tool access. A plugin must declare the
//! `fleet:providers/blobs` import to use it. With [`WasmBlobs::with_media`], model calls
//! can also inspect and sample recordings through `fleet:providers/media`.
//! Metadata lookups receive no blob capability. Role imports delegate to an agent-scoped
//! [`fleet_kit::RoleStore`] through [`WasmRoles`] and are available only to tool calls.
//! Skill imports delegate to an agent-scoped [`WasmSkillStore`] through [`WasmSkills`] and are
//! available only to tool calls.
//! [`WasmAgents`] binds agent access to tool calls or metadata-only workspace resolution.
//! [`WasmToolCalls`] binds access to an agent's own tool calls to its tool calls.
//! [`WasmToolAccess`] binds access to the tools of an agent's role to its tool calls.
//! Registry imports delegate to a [`fleet_kit::Registry`] through [`WasmPluginRegistry`] and are
//! available only to tool calls.
//! [`WasmWorkspaceAccess`] binds role-driven workspace access to the acting agent. Workspace
//! resolvers return references; the host resolves them through its authorized providers.
//! Components may export `fleet:providers/setup` to describe their configuration with
//! [`Wasm::schema`] and the access a configuration requires with [`Wasm::requirements`].
//! Both run with nothing granted, and requirements grant nothing.
//!
//! # Private workers
//!
//! With [`WasmCapabilities::workers`] enabled, a component that imports
//! `fleet:providers/workers` must export `fleet:providers/worker` alongside its ordinary
//! provider interfaces. `connect` starts or reuses a worker instance by a private key.
//! Clones of a configured provider share workers; separately configured providers do not.
//! Other plugins continue to use the ordinary provider interfaces, not worker identities.
//!
//! Each connection carries bounded, bidirectional byte streams. The component defines
//! framing, replies and cancellation. Dropping either connection endpoint signals its peer;
//! finishing a stream closes only that direction. Transport completion is not an operation
//! acknowledgement, and disconnection does not prove that external work was rolled back.
//! Check stream results and use an application protocol to determine operation success.
//!
//! Workers run independently on Tokio between calls. They receive the provider's static
//! capabilities, but no blob access or permission to start nested workers. Forward any
//! request-authorized blob data through a connection instead of passing ambient authority.
//! Workers retain memory and resources until they return, fail, retire or are stopped.
//! `listener.try-retire` atomically stops admission when no connections remain open.
//! There is no host idle timeout, persistence or automatic replay.
//!
//! Call [`WasmRegistry::shutdown`] or [`WasmProvider::shutdown`] before releasing providers
//! for graceful cleanup. Shutdown stops admission and gives workers five seconds to return
//! before dropping their instances. Worker execution uses a separately compiled, fuel-enabled
//! variant so CPU-bound workers yield periodically. Ordinary calls, including calls to a
//! worker-capable component, yield on the epoch instead and run without fuel instrumentation.
//! The extra worker compilation is shared by providers using the same compiled component.
//! Without explicit shutdown, workers are aborted when their provider and all in-flight
//! calls are dropped. SDK adapters that launch subprocesses should use `process.spawn-group`
//! so forced worker shutdown also terminates descendants remaining in the process group.
//! Ordinary `process.spawn` still terminates only its direct child. Group cleanup is supported
//! on Linux and macOS and errors on other platforms. Descendants that leave the group are not
//! contained; adapters must prevent daemonization or use a stronger external supervisor.
//! The WIT contract documents transport and resource limits.
//!
//! # Configuration
//!
//! ```no_run
//! use fleet_core::JsonObject;
//! use fleet_wasm::{Wasm, WasmCapabilities, WasmError, WasmMount, WasmRegistry};
//!
//! # fn example(bytes: &[u8]) -> Result<(), WasmError> {
//! let wasm = Wasm::new()?;
//! let component = wasm.compile(bytes)?;
//! let provider = wasm.provider(
//!     &component,
//!     &JsonObject::new(),
//!     WasmCapabilities {
//!         filesystem: vec![WasmMount {
//!             host_path: "./workspace".into(),
//!             guest_path: "/workspace".into(),
//!             read_only: true,
//!         }],
//!         ..WasmCapabilities::default()
//!     },
//! )?;
//! let registry = WasmRegistry::new();
//! registry.insert("example", provider)?;
//! # Ok(())
//! # }
//! ```

mod bindings;
mod convert;
#[cfg(test)]
mod test_worker;
mod wasm;
mod wasm_agents;
mod wasm_blobs;
mod wasm_call_state;
mod wasm_capabilities;
mod wasm_credentials;
mod wasm_databases;
mod wasm_error;
mod wasm_http;
mod wasm_inspection;
mod wasm_models;
mod wasm_plugin_registry;
mod wasm_process;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod wasm_process_group;
mod wasm_prompts;
mod wasm_registry;
mod wasm_roles;
mod wasm_setup;
mod wasm_skills;
mod wasm_state;
mod wasm_tool_access;
mod wasm_tool_calls;
mod wasm_tool_list;
mod wasm_tools;
mod wasm_websockets;
mod wasm_worker_connection;
mod wasm_workers;
mod wasm_workspace_access;
mod wasm_workspace_resolvers;
mod wasm_workspaces;

pub use self::{
    wasm::{Wasm, WasmComponent},
    wasm_agents::WasmAgents,
    wasm_blobs::WasmBlobs,
    wasm_call_state::WasmCallState,
    wasm_capabilities::{WasmCapabilities, WasmMount},
    wasm_credentials::WasmCredentials,
    wasm_databases::{DatabaseOperation, WasmDatabases},
    wasm_error::WasmError,
    wasm_http::WasmOrigin,
    wasm_inspection::WasmInspection,
    wasm_plugin_registry::WasmPluginRegistry,
    wasm_process::{WasmCommand, WasmProcessAccess},
    wasm_registry::{WasmProvider, WasmRegistry},
    wasm_roles::WasmRoles,
    wasm_setup::{
        WasmRegistryAccess, WasmRequiredMount, WasmRequirements, WasmRoleAccess, WasmSkillAccess,
    },
    wasm_skills::{
        WasmSkill, WasmSkillPrecondition, WasmSkillStore, WasmSkills, WasmSkillsErrorKind,
    },
    wasm_tool_access::WasmToolAccess,
    wasm_tool_calls::WasmToolCalls,
    wasm_tool_list::ToolList,
    wasm_websockets::WasmWebSocketOrigin,
    wasm_workspace_access::WasmWorkspaceAccess,
};

pub(crate) use self::{
    wasm_capabilities::WasmCapability,
    wasm_http::WasmOrigins,
    wasm_models::WasmModels,
    wasm_prompts::WasmPrompts,
    wasm_state::{WasmEnvironment, WasmState},
    wasm_tool_list::WasmToolList,
    wasm_tools::WasmTools,
    wasm_workers::WasmWorkers,
    wasm_workspace_resolvers::WasmWorkspaceResolvers,
    wasm_workspaces::WasmWorkspaces,
};
