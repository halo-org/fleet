use alloc::{string::String, vec::Vec};
use core::fmt;
use fleet_core::{JsonObject, Tool, ToolKey, ToolOutput};

/// A private checkpoint for one tool invocation, including a nested invocation.
///
/// Checkpoints survive retries and restarts. The caller can read its checkpoint during
/// interruption. Resolving the driving call or forgetting the invocation removes it.
pub trait CallState {
    /// Provider error.
    type Error: fleet_core::Error<ToolAccessErrorKind> + Send + 'static;

    /// Returns the last checkpoint, if any.
    fn get(&self) -> impl Future<Output = Result<Option<Vec<u8>>, Self::Error>> + Send;

    /// Durably replaces the checkpoint without changing scheduling. Only during execution.
    fn checkpoint(&self, state: &[u8]) -> impl Future<Output = Result<(), Self::Error>> + Send;
}

/// Tools of the calling agent's role, called within a driving tool call.
///
/// Access closes once the driving call is absent, resolved or being interrupted. Calls made through
/// this access are not part of the agent's history. A call made through it is a driving call for
/// the tool it runs, but scoped access of that tool, including this access, belongs to the
/// outermost driving call. Its operation keys are namespaced by the keys of the calls leading to it.
///
/// Keys identify calls within the caller and driving call. A call stores its output, including
/// interrupted outputs and outputs with [`is_error`](ToolOutput::is_error) set, and a retry returns
/// it without running the tool again. A call that fails stores no output, and a retry runs the tool
/// again as a retry. Calls with the same key run one at a time. Reusing a key with a different tool
/// or input conflicts. Receipts and state are deleted when the driving call resolves.
pub trait ToolAccess {
    /// Provider error.
    type Error: fleet_core::Error<ToolAccessErrorKind> + Send + 'static;

    /// Returns every tool of the agent's current role, including hidden tools.
    fn list(&self) -> impl Future<Output = Result<Vec<AgentTool>, Self::Error>> + Send;

    /// Runs a tool of the agent's current role, or returns the output stored for the key.
    ///
    /// The tool runs with the config and parameters of a direct call.
    /// A call starts only while the retained outputs and state are within the budget.
    /// Its output is stored even if it exceeds the budget.
    fn call(
        &self,
        key: &str,
        tool: &ToolKey,
        input: &JsonObject,
    ) -> impl Future<Output = Result<ToolOutput, Self::Error>> + Send;

    /// Interrupts unfinished calls after the host stops executing their caller.
    /// Only the host uses this operation. It may repeat it after a failure.
    fn interrupt(&self) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// Replaces the caller's state and forgets the calls with the given keys in one step.
    ///
    /// Forgetting a call also forgets the receipts and state of the calls it made, but not their
    /// effects or receipts of other access. A key identifies a call until it is forgotten. A
    /// forgotten key used again is a new call, with a new call ID and its own operation keys in
    /// other access. Running calls and state larger than the budget are rejected.
    fn checkpoint(
        &self,
        state: &[u8],
        forget: &[String],
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;
}

/// A tool of an agent's role.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentTool {
    /// The key of the tool in the role.
    pub key: ToolKey,
    /// The tool's definition as its provider lists it.
    pub definition: Tool,
    /// Whether the role hides the tool from the model.
    pub is_hidden: bool,
}

/// The kind of error returned by tool access.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolAccessErrorKind {
    /// The tool is not in the agent's role.
    ToolNotFound,
    /// The driving call is absent, resolved or being interrupted.
    ScopeClosed,
    /// The retained outputs and state exceed the budget.
    BudgetExceeded,
    /// State or operation arguments conflict.
    Conflict,
    /// An error not covered by another kind.
    Other,
}

impl fmt::Display for ToolAccessErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::ToolNotFound => "tool not found",
            Self::ScopeClosed => "tool access scope closed",
            Self::BudgetExceeded => "tool access budget exceeded",
            Self::Conflict => "tool access operation conflict",
            Self::Other => "other error",
        })
    }
}
