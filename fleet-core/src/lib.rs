//! An AI agent harness.

#![no_std]

extern crate alloc;

mod backoff;
mod error;
mod event_log;
mod model_request;
mod operation_error;
mod parameters;
mod ports;
mod role_instance;
mod runtime;
mod runtime_error;
mod signal;
mod turn_driver;
mod types;

pub(crate) use self::{
    backoff::Backoff,
    event_log::EventLog,
    model_request::ModelRequest,
    operation_error::{OperationError, Stall},
    parameters::{
        apply_extension_parameters, apply_model_parameters, apply_tool_parameters,
        apply_toolkit_parameters,
    },
    runtime_error::RuntimeError,
    signal::{Signal, SignalReceiver, SignalSender, signal_channel},
};
pub use self::{
    error::{Error, Recovery},
    parameters::ParametersError,
    ports::{
        ClientStore, ClientStoreErrorKind, ErrorHandler, IdleHandler, Models, ModelsErrorKind,
        Prompts, Roles, RuntimeStore, RuntimeStoreErrorKind, Tools, ToolsErrorKind,
    },
    role_instance::RoleInstance,
    runtime::{run, run_with_driver},
    turn_driver::{TurnDriver, TurnStep},
    types::{
        Agent, AgentId, AgentState, Attachment, BlobId, Compaction, Configured, ConfiguredTool,
        ContentBlock, Event, EventCursor, EventPayload, JsonObject, JsonValue, Message, MessageId,
        MessageMode, MessageOrigin, Model, ModelCompaction, ModelCompactionResponse, ModelContext,
        ModelContinuation, ModelInput, ModelName, ModelOutput, ModelProvenance,
        ModelProviderToolCall, ModelProviderToolName, ModelReasoning, ModelResponse,
        ModelResponseChunk, ModelTool, ModelUsage, Prompt, PromptContext, PromptName, PromptOutput,
        PromptResponse, Role, RoleCompaction, RoleName, RoleParameter, RoleParameterName,
        RoleParameterTarget, RoleTool, RoleToolkit, StallReason, StallToken, Timestamp, Tool,
        ToolAlias, ToolCall, ToolCallId, ToolContext, ToolEvent, ToolKey, ToolName, ToolOutput,
        ToolResult, Toolkit, ToolkitAlias, ToolkitName, TurnEnd, Wake,
    },
};
