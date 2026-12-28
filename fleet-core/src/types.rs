use alloc::{
    borrow::ToOwned as _,
    collections::{BTreeMap, BTreeSet},
    string::String,
    vec::Vec,
};
use core::fmt;

/// A JSON value.
pub type JsonValue = serde_json::Value;

/// A JSON object.
pub type JsonObject = serde_json::Map<String, JsonValue>;

// === Agents ===

/// The metadata of an agent.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Agent {
    /// The unique identifier of this agent.
    pub id: AgentId,
    /// The role that defines this agent's behavior.
    pub role: Configured<RoleName>,
    /// Additional data not interpreted by core.
    pub extensions: JsonObject,
}

/// The ID of an agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AgentId(u128);

/// The runtime state of an agent.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AgentState {
    /// The cursor of latest event in the agent's event log.
    pub latest_event: Option<EventCursor>,
    /// The cursor of the event the agent is parked at.
    pub parked_at: Option<EventCursor>,
    /// Whether the agent should be interrupted.
    pub interrupt_intent: bool,
    /// The unresolved tool calls that should be interrupted.
    pub tool_call_interrupt_intents: BTreeSet<ToolCallId>,
    /// The unresolved tool calls suspended indefinitely or until a time that has not passed.
    pub suspended_tool_calls: BTreeSet<ToolCallId>,
    /// Whether the agent has pending messages.
    pub has_pending_messages: bool,
    /// Whether the agent is stalled.
    pub is_stalled: bool,
    /// The agent's current stall token.
    pub stall_token: StallToken,
}

// === Roles ===

/// The metadata of a role.
///
/// A role defines the behavior and capabilities of an agent.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Role {
    /// The name that uniquely identifies this role.
    pub name: RoleName,
    /// The parameters this role exposes.
    pub parameters: BTreeMap<RoleParameterName, RoleParameter>,
    /// The model that powers agents with this role.
    pub model: Configured<ModelName>,
    /// The tools available to agent with this role.
    pub tools: BTreeMap<ToolAlias, RoleTool>,
    /// The toolkits available to agents with this role.
    pub toolkits: BTreeMap<ToolkitAlias, RoleToolkit>,
    /// The system prompt to pass to the model.
    pub system_prompt: String,
    /// The compaction settings for this role.
    ///
    /// When `None`, the model's default compaction settings are used.
    pub compaction: Option<RoleCompaction>,
    /// Additional data not interpreted by core.
    pub extensions: JsonObject,
}

/// The name of a role.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RoleName(String);

/// The metadata of a role parameter.
///
/// A role parameter enables runtime overrides of model config, tool config, toolkit config and
/// role extensions.
/// Agents can be created with values for the parameters of their role.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RoleParameter {
    /// Where the value of this role parameter should replace.
    pub target: RoleParameterTarget,
    /// Additional data not interpreted by core.
    pub extensions: JsonObject,
}

/// The name of a role parameter.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RoleParameterName(String);

/// Where a role parameter should override.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RoleParameterTarget {
    /// A path in the model's config.
    Model(Vec<String>),
    /// A path in a tool's config.
    Tool(ToolAlias, Vec<String>),
    /// A path in a toolkit's config.
    Toolkit(ToolkitAlias, Vec<String>),
    /// A path in the role's extensions.
    Extensions(Vec<String>),
}

/// A tool of a role.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RoleTool {
    /// The tool name and config.
    pub tool: Configured<ToolName>,
    /// Whether the tool is hidden from the model.
    ///
    /// The role still has a hidden tool, but the model can't see or call it.
    pub is_hidden: bool,
}

/// A toolkit of a role.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RoleToolkit {
    /// The toolkit name and config.
    pub toolkit: Configured<ToolkitName>,
    /// Whether the toolkit's tools are hidden from the model.
    ///
    /// The role still has a hidden toolkit, but the model can't see or call its tools.
    pub is_hidden: bool,
}

/// The compaction settings of a role.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RoleCompaction {
    /// Overrides the model's proactive compaction threshold.
    ///
    /// Ignored when [`Model::compaction_threshold`] is `None`.
    pub threshold: Option<u32>,
    /// Custom summarization instructions.
    ///
    /// When `None`, the model provider uses its default instructions.
    pub instructions: Option<String>,
}

// === Models ===

/// The metadata of a model.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Model {
    /// The name that uniquely identifies this model.
    pub name: ModelName,
    /// The maximum number of combined input and output tokens this model supports.
    pub context_window: u32,
    /// The default context token count that triggers proactive compaction.
    ///
    /// `None` disables proactive compaction, not compaction during error recovery.
    pub compaction_threshold: Option<u32>,
    /// Additional data not interpreted by core.
    pub extensions: JsonObject,
}

/// The name of a model.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ModelName(String);

/// The context passed to a model.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ModelContext {
    /// The model name and config.
    pub model: Configured<ModelName>,
    /// The ID of the agent using the model.
    pub agent_id: AgentId,
    /// The system prompt to use.
    pub system_prompt: String,
    /// The tools available to the model.
    pub tools: Vec<ModelTool>,
    /// The role's extensions.
    pub role_extensions: JsonObject,
}

/// A model's view of a tool.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ModelTool {
    /// The key of the tool.
    pub key: ToolKey,
    /// The description of the tool.
    pub description: Option<String>,
    /// Whether the model may continue without waiting for this tool’s result.
    pub is_async: bool,
    /// The schema of the tool's input object.
    pub input_schema: JsonObject,
}

/// Input to a model.
///
/// Compaction and context reduction may omit earlier history, including turn ends.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ModelInput {
    /// Content of a message to the agent.
    User(MessageOrigin, Vec<ContentBlock>),
    /// Content of the previous model responses.
    Assistant(ModelProvenance, Vec<ModelOutput>),
    /// Output of a tool call that continues in the background.
    ///
    /// The call's result follows as a later [`ToolResult`](Self::ToolResult). Input with that
    /// result also has this output, unless a compaction replaced the call.
    ToolCallDetached(ToolResult),
    /// Content of a tool result.
    ToolResult(ToolResult),
    /// Compacted context from a model.
    Compaction(ModelProvenance, ModelCompaction),
    /// A turn boundary, not a message or prompt.
    TurnEnd(TurnEnd),
}

/// A response from a model.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ModelResponse {
    /// The response output blocks.
    pub output: Vec<ModelOutput>,
    /// Total tokens used across all requests that served this response.
    pub usage: ModelUsage,
    /// Provenance to identify which underlying model served this response.
    pub provenance: ModelProvenance,
    /// A token to continue from this response.
    pub continuation_token: Option<String>,
}

/// A provider's refusal to generate a response.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ModelRefusal {
    /// Why the provider refused the request.
    pub message: String,
    /// The provider and model that refused the request.
    pub provenance: ModelProvenance,
    /// Token usage, if reported by the provider.
    pub usage: Option<ModelUsage>,
}

/// A chunk of a streamed model response.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ModelResponseChunk {
    /// The start of a text block.
    TextStart(u32),
    /// The start of a reasoning block.
    ReasoningStart(u32),
    /// The start of a tool call block.
    ToolCallStart(u32, ToolCallId, ToolKey),
    /// The start of a provider tool call block.
    ProviderToolCallStart(u32, ToolCallId, ModelProviderToolName),
    /// An update to a text block.
    TextDelta(u32, String),
    /// An update to a reasoning block.
    ReasoningDelta(u32, String),
    /// An update to a tool call block.
    ToolInputDelta(u32, String),
    /// The end of a block.
    OutputEnd(u32, ModelOutput),
    /// The end of a response that requests another generation in this turn.
    ///
    /// Include only this generation's output and usage. Make progress recoverable from the
    /// continuation or from history. The runtime does not keep the stream alive.
    Yield(ModelResponse),
    /// The end of the response. Completes the turn unless it calls a synchronous tool.
    ResponseEnd(ModelResponse),
    /// Ends the turn without committing any output from this generation.
    Refused(ModelRefusal),
}

/// A model output.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ModelOutput {
    /// Text.
    Text(String),
    /// Reasoning.
    Reasoning(ModelReasoning),
    /// Tool call.
    ToolCall(ToolCall),
    /// Provider tool call.
    ProviderToolCall(ModelProviderToolCall),
    /// Provider data replayed in place, with no visible content or tool to run.
    Opaque(String),
}

/// Reasoning output from a model.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ModelReasoning {
    /// Readable content.
    ///
    /// Depending on the model, this may contain the full reasoning content or just a summary.
    pub content: Option<String>,
    /// Redacted content.
    ///
    /// This is opaque to us, but can be read by the model on future turns.
    pub redacted_content: Option<String>,
    /// An attestation of this reasoning output.
    ///
    /// Depending on the model, this may be a signature or an ID.
    pub attestation: Option<String>,
}

/// A tool call handled by the model provider.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ModelProviderToolCall {
    /// The call ID assigned by the provider.
    pub call_id: ToolCallId,
    /// The provider's name for the tool.
    pub name: ModelProviderToolName,
    /// Readable content.
    pub content: Option<String>,
    /// Opaque provider data for replay.
    pub payload: String,
}

/// The name of a model provider's tool.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ModelProviderToolName(String);

/// A response from compacting model input.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ModelCompactionResponse {
    /// The input that replaces the compacted context.
    pub input: Vec<ModelInput>,
    /// How many tokens were used for compaction.
    pub usage: ModelUsage,
}

/// Compaction output from a model.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ModelCompaction {
    /// Readable summary.
    pub content: Option<String>,
    /// Redacted content.
    ///
    /// This is opaque to us, but can be read by the model on future turns.
    pub redacted_content: Option<String>,
    /// An attestation of this compaction output.
    ///
    /// Depending on the model, this may be a signature or an ID.
    pub attestation: Option<String>,
}

/// Token usage of a model call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ModelUsage {
    /// Input tokens.
    ///
    /// This includes cache reads and writes.
    pub input: u32,
    /// Output tokens.
    pub output: u32,
    /// Tokens read from cache.
    pub cache_read: u32,
    /// Tokens written to cache.
    pub cache_write: u32,
    /// Tokens in context after the call.
    pub context: u32,
}

/// Continuation from a model response.
///
/// With this, a model can continue from a point in a conversation without being provided the input
/// items prior to that point. This enables significant optimizations on loading and sending context
/// to the model. Note that this is not the same as the model's context cache, which can be used
/// without this.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ModelContinuation {
    /// The continuation token.
    pub token: String,
    /// Provenance to identify which underlying model the token can be used with.
    pub provenance: ModelProvenance,
}

/// Model provenance.
///
/// Some parts of a model's output are not portable between different models and providers. Because
/// of that, it's important to know which model each output came from.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ModelProvenance {
    /// The model provider ID.
    pub provider_id: String,
    /// The model ID.
    pub model_id: String,
}

// === Tools ===

/// The metadata of a tool.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Tool {
    /// The name that uniquely identifies this tool.
    pub name: ToolName,
    /// A description of how to use this tool.
    ///
    /// This is intended to provide context to a model with access to the tool, helping it call the
    /// tool correctly.
    pub description: Option<String>,
    /// Whether the model may continue without waiting for this tool’s result.
    pub is_async: bool,
    /// The JSON schema for this tool's input.
    pub input_schema: JsonObject,
    /// The JSON schema for this tool's structured output.
    ///
    /// When `None`, the tool doesn't support structured output.
    pub output_schema: Option<JsonObject>,
    /// Additional data not interpreted by core.
    pub extensions: JsonObject,
}

/// The name of a tool.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ToolName(String);

/// An alias for a tool.
///
/// This is what models will see as the name of the tool.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ToolAlias(String);

/// The key of a tool in a role.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ToolKey {
    /// A tool of the role.
    Tool(ToolAlias),
    /// A tool of a toolkit of the role.
    Toolkit(ToolkitAlias, ToolAlias),
}

/// The context passed to a tool.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ToolContext {
    /// The tool and its config.
    pub tool: ConfiguredTool,
    /// The ID of the agent using the tool.
    pub agent_id: AgentId,
    /// The tool call ID.
    pub call_id: ToolCallId,
    /// The role's extensions.
    pub role_extensions: JsonObject,
}

/// A request to call a tool.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ToolCall {
    /// The unique identifier of this tool call.
    ///
    /// This is only unique within an agent's own history. There is no guarantee of uniqueness
    /// between different agents.
    pub id: ToolCallId,
    /// The tool to call.
    pub tool: ToolKey,
    /// Whether the model may continue without waiting for this tool call’s result.
    pub is_async: bool,
    /// The input passed to the tool.
    ///
    /// Input that doesn't match the tool's [`input_schema`](Tool::input_schema) may cause the tool
    /// to return an error.
    pub input: JsonObject,
}

/// The result of a tool call.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ToolResult {
    /// The tool call ID.
    ///
    /// This must match the ID of the corresponding tool call.
    pub call_id: ToolCallId,
    /// The output of the tool.
    pub output: ToolOutput,
}

/// ID of a tool call.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ToolCallId(String);

/// The output of a tool call.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ToolOutput {
    /// The output content.
    pub content: Vec<ContentBlock>,
    /// The output structured content.
    pub structured_content: Option<JsonValue>,
    /// Whether the tool returned an error.
    pub is_error: bool,
}

/// An event of a tool call's execution.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ToolEvent {
    /// The call continues in the background.
    ///
    /// Only the first detach of a call counts.
    /// The output is shown to the model unless the call was already async.
    Detached(ToolOutput),
    /// Ends execution without resolving the call. The call waits until the given time or,
    /// without a time, until interruption.
    /// Only async or detached calls may suspend without a time.
    Suspended(Option<Timestamp>),
    /// The output of the call, which ends its execution.
    Output(ToolOutput),
    /// Like `Output`, but requests that the turn end without another generation.
    /// See [`RuntimeStore::resolve_tool_call`](crate::RuntimeStore::resolve_tool_call).
    EndTurn(ToolOutput),
}

// === Toolkits ===

/// The metadata of a toolkit.
///
/// A toolkit is a collection of tools that gives each of them an alias.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Toolkit {
    /// The name that uniquely identifies this toolkit.
    pub name: ToolkitName,
    /// The tools of this toolkit.
    pub tools: BTreeMap<ToolAlias, Tool>,
}

/// The name of a toolkit.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ToolkitName(String);

/// An alias for a toolkit.
///
/// This is what models will see as the name of the toolkit.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ToolkitAlias(String);

// === Prompts ===

/// The metadata of a prompt.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Prompt {
    /// The name that uniquely identifies this prompt.
    pub name: PromptName,
    /// The JSON schema for this prompt's input.
    pub input_schema: JsonObject,
    /// Additional data not interpreted by core.
    pub extensions: JsonObject,
}

/// The name of a prompt.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PromptName(String);

/// The context passed to a prompt.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PromptContext {
    /// The prompt name and config.
    pub prompt: Configured<PromptName>,
    /// The ID of the agent the prompt is being rendered for.
    pub agent_id: AgentId,
}

/// A response from rendering a prompt.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PromptResponse {
    /// The response output items.
    pub output: Vec<PromptOutput>,
}

/// A rendered prompt output.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum PromptOutput {
    /// Content attributed to the user.
    User(Vec<ContentBlock>),
    /// Content attributed to the assistant.
    Assistant(Vec<ContentBlock>),
}

// === Configuration ===

/// An item's name and config.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Configured<N> {
    /// The name of the item being configured.
    pub name: N,
    /// The config object.
    pub config: JsonObject,
}

/// A tool and its config.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ConfiguredTool {
    /// A tool.
    Tool(Configured<ToolName>),
    /// A tool of a toolkit.
    Toolkit(Configured<ToolkitName>, ToolAlias),
}

// === Content ===

/// A content block.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ContentBlock {
    /// Text content.
    Text(String),
    /// Content supplied as an immutable blob.
    Attachment(Attachment),
}

/// A blob supplied as message or tool content.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Attachment {
    /// The original bytes.
    pub blob_id: BlobId,
    /// The media type of the blob.
    pub media_type: String,
    /// The filename supplied with this attachment.
    pub name: Option<String>,
}

/// The ID of an immutable blob.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BlobId(u128);

// === Messages ===

/// A message to an agent.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Message {
    /// The unique identifier of this message.
    pub id: MessageId,
    /// Where this message came from.
    pub origin: MessageOrigin,
    /// The message mode.
    pub mode: MessageMode,
    /// The message content.
    pub content: Vec<ContentBlock>,
}

/// The ID of a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MessageId(u128);

/// Where a message came from.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum MessageOrigin {
    /// A client of the store, such as an app a person uses.
    Client,
    /// A tool call of the receiving agent.
    ToolCall(ToolCallId),
}

/// The mode of a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MessageMode {
    /// The message should steer ongoing turns.
    ///
    /// This will cause the message to be added to the conversation at the soonest point possible.
    /// Multiple steering messages can be added at once.
    Steer,
    /// The message should wait until the current turn finishes.
    ///
    /// Normally only one queued message is added at a time, the first in the store's order, which
    /// is arrival order unless the store reorders its queue. Pending steering messages take
    /// priority. Outstanding async and detached tool calls do not delay the next turn.
    ///
    /// Messages still pending when their originating tool call resolves are consumed immediately
    /// before its result without waiting for another turn.
    Queue,
}

// === Compaction ===

/// A compaction of an agent's model context.
///
/// This replaces model input through the given cursor. The original events remain in the log.
/// Retained input is not new conversation activity and must not be displayed or executed again.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Compaction {
    /// The last event included in this compaction.
    pub last_event: EventCursor,
    /// The input that replaces the compacted context.
    pub input: Vec<ModelInput>,
    /// All unresolved async tool calls from before this compaction.
    ///
    /// Detached calls are included as async calls.
    pub pending_tool_calls: Vec<ToolCall>,
    /// How many tokens were used for compaction.
    pub usage: ModelUsage,
}

// === Turns ===

/// The end of a turn.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum TurnEnd {
    /// The agent finished responding.
    Completed,
    /// A tool finished the turn. Its result immediately precedes this event.
    ToolRequested,
    /// The turn was interrupted.
    Interrupted,
    /// The model provider refused to generate a response.
    Refused(ModelRefusal),
}

// === Stalls ===

/// Why an agent is stalled.
///
/// A stalled agent cannot make progress until something changes, such as its role, its
/// parameters, or a provider's configuration, or until the stall's deadline passes. Stalling does
/// not cancel tool calls that are already running.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum StallReason {
    /// The agent's role does not exist.
    RoleNotFound {
        /// The missing role.
        role: RoleName,
    },
    /// The role's model does not exist.
    ModelNotFound {
        /// The role that names the model.
        role: RoleName,
        /// The missing model.
        model: ModelName,
    },
    /// A tool of the role does not exist.
    ToolNotFound {
        /// The role that names the tool.
        role: RoleName,
        /// The alias of the tool in the role.
        alias: ToolAlias,
        /// The missing tool.
        tool: ToolName,
    },
    /// A toolkit of the role does not exist.
    ToolkitNotFound {
        /// The role that names the toolkit.
        role: RoleName,
        /// The alias of the toolkit in the role.
        alias: ToolkitAlias,
        /// The missing toolkit.
        toolkit: ToolkitName,
    },
    /// The agent's parameters cannot be applied to the role's model config.
    InvalidModelParameters {
        /// The agent's role.
        role: RoleName,
    },
    /// The agent's parameters cannot be applied to a tool config of the role.
    InvalidToolParameters {
        /// The agent's role.
        role: RoleName,
    },
    /// The agent's parameters cannot be applied to a toolkit config of the role.
    InvalidToolkitParameters {
        /// The agent's role.
        role: RoleName,
    },
    /// The agent's parameters cannot be applied to the role's extensions.
    InvalidExtensionParameters {
        /// The agent's role.
        role: RoleName,
    },
    /// A call to the model's provider failed and would fail again if retried now.
    ModelError {
        /// The model that failed.
        model: ModelName,
    },
    /// Loading the role's tools failed and would fail again if retried now.
    ToolsError {
        /// The agent's role.
        role: RoleName,
    },
    /// A call to the tool's provider failed and would fail again if retried now.
    ToolError {
        /// The tool that failed.
        tool: ToolName,
    },
    /// A call to the toolkit's provider failed and would fail again if retried now.
    ToolkitError {
        /// The toolkit that failed.
        toolkit: ToolkitName,
    },
    /// A call to the tools provider for a tool the role does not have failed and would fail again
    /// if retried now.
    UnknownToolError {
        /// The tool the model called.
        tool: ToolKey,
    },
}

/// A token that guards stalling an agent.
///
/// Stalling requires the agent's current token, so a stall decided on outdated state cannot undo
/// a newer message, interrupt, or resume. Sending a message to an agent and interrupting it or
/// its tool calls change its token, even when it isn't stalled. Resuming an agent changes its
/// token only when it is stalled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StallToken(u128);

// === Time ===

/// A point in time in Unix milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Timestamp(u64);

// === Events ===

/// An immutable agent event.
///
/// Events form an event log which contains the full history of everything an agent sees and does.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Event {
    /// The cursor pointing to this event's position in the event log.
    pub cursor: EventCursor,
    /// The payload of this event.
    pub payload: EventPayload,
}

/// A cursor into an event log.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EventCursor(u128);

/// An agent event payload.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum EventPayload {
    /// Input sent to the agent.
    Input(MessageId, MessageOrigin, Vec<ContentBlock>),
    /// Response from the agent.
    ModelResponse(ModelResponse),
    /// A tool call that continues in the background.
    ToolCallDetached(ToolCallId, ToolOutput),
    /// Result of a tool called by the agent.
    ToolResult(ToolResult),
    /// Replacement model context and pending tool calls.
    Compaction(Compaction),
    /// The end of a turn.
    TurnEnd(TurnEnd),
}

// === Wakes ===

/// A wake event from a store.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Wake {
    /// The agent may have work to process.
    Reconcile(AgentId),
    /// The agent got an interrupt.
    ///
    /// Interrupts should complete synchronous tool calls and those with interrupt intents with an
    /// output informing the agent of what happened. All in-flight model requests should also be
    /// aborted.
    ///
    /// When there are queued messages for the agent, it will become active again immediately after
    /// the interrupt in order to process them.
    Interrupt(AgentId),
    /// The agent claim should be released.
    ///
    /// This is only relevant for stores which partition agents between wake consumers. Releasing a
    /// claim on an agent would happen in the case of a repartition.
    ///
    /// The consumer should abort any in-flight work for the agent and assume it won't see any more
    /// wakes for it unless it gets repartitioned back.
    Release(AgentId),
    /// The store has delivered all pending wakes to the consumer.
    ///
    /// The store can still deliver future wakes when there is new activity.
    Idle,
}

// === Macros ===

macro_rules! impl_newtype {
    ($wrapper:ty, String) => {
        impl_newtype!(@common $wrapper, String);

        impl From<&str> for $wrapper {
            fn from(value: &str) -> Self {
                Self(value.to_owned())
            }
        }

        impl AsRef<str> for $wrapper {
            fn as_ref(&self) -> &str {
                &self.0
            }
        }
    };

    ($wrapper:ty, $inner:ty) => {
        impl_newtype!(@common $wrapper, $inner);
    };

   (@common $wrapper:ty, $inner:ty) => {
       impl From<$inner> for $wrapper {
           fn from(value: $inner) -> Self {
               Self(value)
           }
       }

       impl From<$wrapper> for $inner {
           fn from(value: $wrapper) -> Self {
               value.0
           }
       }

       impl fmt::Display for $wrapper {
           fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
               fmt::Display::fmt(&self.0, f)
           }
       }
   };
}

// === Impls ===

impl_newtype!(AgentId, u128);
impl_newtype!(RoleName, String);
impl_newtype!(RoleParameterName, String);
impl_newtype!(ModelName, String);
impl_newtype!(ModelProviderToolName, String);
impl_newtype!(ToolName, String);
impl_newtype!(ToolAlias, String);
impl_newtype!(ToolCallId, String);
impl_newtype!(ToolkitName, String);
impl_newtype!(ToolkitAlias, String);
impl_newtype!(PromptName, String);
impl_newtype!(BlobId, u128);
impl_newtype!(MessageId, u128);
impl_newtype!(StallToken, u128);
impl_newtype!(Timestamp, u64);
impl_newtype!(EventCursor, u128);
