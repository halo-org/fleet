use alloc::{boxed::Box, collections::BTreeMap, rc::Rc, string::String, sync::Arc, vec::Vec};
use core::{fmt, pin::Pin};
use fleet_core::{AgentId, Configured, JsonObject};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error as _};

use crate::Extension;

// === Workspaces ===

/// The metadata of a workspace.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Workspace {
    /// The name that uniquely identifies this workspace.
    pub name: WorkspaceName,
    /// Additional data not interpreted by kit.
    pub extensions: JsonObject,
}

/// The name of a workspace.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct WorkspaceName(String);

/// The ID of a workspace environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WorkspaceId(u128);

/// A workspace environment and its configuration.
///
/// Retain the workspace and ID to reopen the environment or share it with another agent.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WorkspaceContext {
    /// The workspace name and config.
    pub workspace: Configured<WorkspaceName>,
    /// The ID of the agent using the environment.
    pub agent_id: AgentId,
    /// The ID of the environment.
    pub id: WorkspaceId,
}

/// The workspace configured by a role.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoleWorkspace {
    /// The workspace name.
    pub name: WorkspaceName,
    /// The workspace config.
    #[serde(default)]
    pub config: JsonObject,
    /// The ID of a shared environment, or `None` for the agent's own environment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<WorkspaceId>,
}

// === Files ===

/// A file to create or replace in a workspace.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WorkspaceWrite {
    /// The file path in the workspace environment.
    pub path: String,
    /// The new contents.
    pub content: Vec<u8>,
    /// The expected contents, or `None` to replace any contents.
    pub expected: Option<Vec<u8>>,
    /// Whether to create missing parent directories.
    pub create_parents: bool,
}

// === Commands ===

/// A program to run in a workspace.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WorkspaceCommand {
    /// The ID of this execution, unique within the workspace.
    pub id: String,
    /// The program to execute.
    pub program: String,
    /// The arguments passed to the program.
    pub args: Vec<String>,
    /// Environment variables to set for this execution.
    pub env: BTreeMap<String, String>,
    /// The working directory, or `None` for the workspace directory.
    pub cwd: Option<String>,
    /// Whether to keep stdin open for writes. Otherwise the child starts at EOF.
    pub pipe_stdin: bool,
    /// Execution deadline in milliseconds from launch, independent of reads.
    /// `None` requests no deadline. Backend limits may still apply.
    pub timeout_ms: Option<u64>,
    /// Maximum bytes to retain per output pipe, or `None` for lossless output.
    ///
    /// Keep the first ceil(limit/2) and last floor(limit/2) bytes, in order.
    pub output_limit: Option<u64>,
}

/// A live command. Drop releases local resources. Use [`Workspaces::cancel`] for remote cleanup.
///
/// Run at most one operation per direction at once. Drain output while sending.
/// After cancelling either operation discard the child. Effects may have occurred.
pub trait WorkspaceProcess: Send + Sync {
    /// Writes a chunk or closes stdin for `None`. Writes to closed stdin fail.
    /// Success is not a peer acknowledgement.
    fn send(
        &self,
        data: Option<Vec<u8>>,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>>;

    /// Reads from either pipe. Exit follows all output and releases any blocked send.
    /// A read error ends observation. A send error need not prevent reading.
    fn next(&self) -> Pin<Box<dyn Future<Output = Result<ProcessEvent, String>> + Send + '_>>;
}

/// A child's output pipe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputChannel {
    /// Standard output.
    Stdout,
    /// Standard error.
    Stderr,
}

/// Output or final status of a child.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcessEvent {
    /// Bytes from standard output.
    Stdout(Vec<u8>),
    /// Bytes from standard error.
    Stderr(Vec<u8>),
    /// A positive gap between retained bytes, at most once per pipe.
    Omitted(OutputChannel, u64),
    /// No more output follows.
    Exit(WorkspaceExit),
}

/// How a workspace command ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum WorkspaceExit {
    /// The program exited with this code.
    Code(i32),
    /// The program was terminated without an exit code.
    Terminated,
    /// The program exceeded its time limit and was terminated.
    TimedOut,
}

// === Provider ===

/// Provides workspace environments.
///
/// Environment identity survives provider restarts. Contexts with the same workspace and ID share
/// the environment.
/// Different IDs do not guarantee isolation, for example when they name the same local directory.
/// Paths use `/` separators. Relative paths start in the workspace directory.
/// Absolute paths refer to the workspace environment. Access is controlled by the provider.
pub trait Workspaces {
    /// The error type returned by this provider.
    type Error: fleet_core::Error<WorkspacesErrorKind> + 'static;

    /// Returns the workspace with the given name.
    ///
    /// # Errors
    ///
    /// Returns an error when the provider fails to perform the lookup.
    fn get(
        &self,
        name: &WorkspaceName,
    ) -> impl Future<Output = Result<Option<Workspace>, Self::Error>> + Send;

    /// Creates or reopens a workspace environment.
    ///
    /// Concurrent and repeated calls with the same context open the same environment.
    /// Cancelling a call may leave provisioning in progress. Retrying must resume it.
    /// Dropping the provider does not remove environments.
    ///
    /// # Errors
    ///
    /// Returns [`InvalidConfiguration`](WorkspacesErrorKind::InvalidConfiguration) if an existing
    /// ID is used with incompatible configuration. Returns other errors when opening fails.
    fn open(
        &self,
        context: &WorkspaceContext,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// Discards the resources held for a workspace environment.
    ///
    /// A later open provisions the environment again. Releasing an environment that was never
    /// opened or was already released succeeds without provisioning anything. Release only when
    /// nothing else uses the environment. Programs left running by earlier calls may fail.
    ///
    /// # Errors
    ///
    /// Returns an error when releasing fails. Retrying must resume it.
    fn release(
        &self,
        context: &WorkspaceContext,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// Reads a file from an open workspace.
    ///
    /// # Errors
    ///
    /// Returns [`FileTooLarge`](WorkspacesErrorKind::FileTooLarge) if the file exceeds `limit`.
    /// Returns other errors when the file cannot be read.
    fn read(
        &self,
        context: &WorkspaceContext,
        path: &str,
        limit: u64,
    ) -> impl Future<Output = Result<Vec<u8>, Self::Error>> + Send;

    /// Creates or replaces a file in an open workspace.
    ///
    /// Readers see either the old or new contents. Checks expected contents before replacement.
    /// This is not an atomic comparison against changes made by programs outside the provider.
    ///
    /// # Errors
    ///
    /// Returns [`FileChanged`](WorkspacesErrorKind::FileChanged) if expected contents do not match,
    /// including when the file is missing. Returns other errors when the file cannot be written.
    fn write(
        &self,
        context: &WorkspaceContext,
        file: &WorkspaceWrite,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// Starts a command in an open workspace.
    ///
    /// `is_retry` indicates that this execution may have been attempted before. An earlier attempt
    /// may still be running or may have completed. Reuse the command ID when retrying.
    /// Report timeout and nonzero exit through [`ProcessEvent::Exit`], not as errors.
    /// Cancelling the call does not guarantee that the program stops.
    ///
    /// # Errors
    ///
    /// Returns [`UnsafeToRetry`](WorkspacesErrorKind::UnsafeToRetry) if a retry could repeat effects.
    /// Returns other errors when the provider cannot execute or observe the command.
    fn spawn(
        &self,
        context: &WorkspaceContext,
        is_retry: bool,
        command: &WorkspaceCommand,
    ) -> impl Future<Output = Result<Box<dyn WorkspaceProcess>, Self::Error>> + Send;

    /// Requests termination of the command after dropping its execution.
    ///
    /// Use the original workspace and command ID. Repeated requests and requests for an
    /// absent command succeed. Cancellation cannot undo effects or guarantee that programs
    /// that left the command's process group stop.
    ///
    /// # Errors
    ///
    /// Returns an error if the provider cannot request termination.
    fn cancel(
        &self,
        context: &WorkspaceContext,
        id: &str,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;
}

/// The kind of error returned by a workspace provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum WorkspacesErrorKind {
    /// The workspace or environment does not exist.
    NotFound,
    /// The workspace configuration is invalid.
    InvalidConfiguration,
    /// The file does not exist.
    FileNotFound,
    /// The file exceeds the read limit.
    FileTooLarge,
    /// The file does not match its expected contents.
    FileChanged,
    /// Retrying the command risks repeating effects of an earlier attempt.
    UnsafeToRetry,
    /// An error not covered by any other kind.
    Other,
}

// === Macros ===

macro_rules! impl_workspaces_for_pointer {
    ($t:ty $(, $lifetime:lifetime)?) => {
        #[warn(clippy::missing_trait_methods)]
        impl<$($lifetime,)? T> Workspaces for $t
        where
            T: Workspaces + ?Sized,
        {
            type Error = T::Error;

            fn get(
                &self,
                name: &WorkspaceName,
            ) -> impl Future<Output = Result<Option<Workspace>, Self::Error>> + Send {
                (**self).get(name)
            }

            fn open(
                &self,
                context: &WorkspaceContext,
            ) -> impl Future<Output = Result<(), Self::Error>> + Send {
                (**self).open(context)
            }

            fn release(
                &self,
                context: &WorkspaceContext,
            ) -> impl Future<Output = Result<(), Self::Error>> + Send {
                (**self).release(context)
            }

            fn read(
                &self,
                context: &WorkspaceContext,
                path: &str,
                limit: u64,
            ) -> impl Future<Output = Result<Vec<u8>, Self::Error>> + Send {
                (**self).read(context, path, limit)
            }

            fn write(
                &self,
                context: &WorkspaceContext,
                file: &WorkspaceWrite,
            ) -> impl Future<Output = Result<(), Self::Error>> + Send {
                (**self).write(context, file)
            }

            fn spawn(
                &self,
                context: &WorkspaceContext,
                is_retry: bool,
                command: &WorkspaceCommand,
            ) -> impl Future<Output = Result<Box<dyn WorkspaceProcess>, Self::Error>> + Send {
                (**self).spawn(context, is_retry, command)
            }

            fn cancel(
                &self,
                context: &WorkspaceContext,
                id: &str,
            ) -> impl Future<Output = Result<(), Self::Error>> + Send {
                (**self).cancel(context, id)
            }
        }
    };
}

// === Impls ===

impl_workspaces_for_pointer!(&'a T, 'a);
impl_workspaces_for_pointer!(&'a mut T, 'a);
impl_workspaces_for_pointer!(Box<T>);
impl_workspaces_for_pointer!(Arc<T>);
impl_workspaces_for_pointer!(Rc<T>);

impl From<String> for WorkspaceName {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for WorkspaceName {
    fn from(value: &str) -> Self {
        Self(value.into())
    }
}

impl From<WorkspaceName> for String {
    fn from(value: WorkspaceName) -> Self {
        value.0
    }
}

impl AsRef<str> for WorkspaceName {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for WorkspaceName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl From<u128> for WorkspaceId {
    fn from(value: u128) -> Self {
        Self(value)
    }
}

impl From<WorkspaceId> for u128 {
    fn from(value: WorkspaceId) -> Self {
        value.0
    }
}

impl fmt::Display for WorkspaceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl Serialize for WorkspaceId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for WorkspaceId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let id = String::deserialize(deserializer)?;
        id.bytes()
            .all(|byte| byte.is_ascii_digit())
            .then(|| id.parse().ok())
            .flatten()
            .map(Self)
            .ok_or_else(|| D::Error::custom("workspace ID must be a decimal number"))
    }
}

impl Extension for RoleWorkspace {
    const KEY: &'static str = "fleet.workspace";
}

impl fmt::Display for WorkspacesErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound => f.write_str("workspace not found"),
            Self::InvalidConfiguration => f.write_str("invalid configuration"),
            Self::FileNotFound => f.write_str("file not found"),
            Self::FileTooLarge => f.write_str("file too large"),
            Self::FileChanged => f.write_str("file changed"),
            Self::UnsafeToRetry => f.write_str("unsafe to retry"),
            Self::Other => f.write_str("other error"),
        }
    }
}
