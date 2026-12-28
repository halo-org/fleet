use crate::{
    Agent, AgentId, AgentState, Compaction, Event, EventCursor, JsonObject, Message, Model,
    ModelCompactionResponse, ModelContext, ModelContinuation, ModelInput, ModelName, ModelRefusal,
    ModelResponse, ModelResponseChunk, Prompt, PromptContext, PromptName, PromptResponse, Role,
    RoleName, StallReason, StallToken, Timestamp, Tool, ToolCall, ToolCallId, ToolContext,
    ToolEvent, ToolName, ToolOutput, ToolResult, Toolkit, ToolkitName, Wake,
};
use alloc::{boxed::Box, rc::Rc, sync::Arc, vec::Vec};
use core::fmt;
use futures_util::Stream;

// === Roles ===

/// Provides access to roles.
pub trait Roles {
    /// The error type returned by this provider.
    type Error: core::error::Error + 'static;

    /// Returns the role with the given name.
    ///
    /// # Errors
    ///
    /// Returns an error when the provider fails to perform the lookup.
    fn get(
        &self,
        name: &RoleName,
    ) -> impl Future<Output = Result<Option<Role>, Self::Error>> + Send;
}

// === Models ===

/// Provides access to models.
///
/// Generation and compaction receive input in chronological order after any continuation.
/// Turn ends mark boundaries between turns, not messages to send to the model.
pub trait Models {
    /// The error type returned by this provider.
    ///
    /// Unless the runtime recovers from its kind, its [`recovery`](crate::Error::recovery)
    /// decides whether the runtime retries a failed call or stalls the agent.
    type Error: crate::Error<ModelsErrorKind> + 'static;

    /// Returns the model with the given name.
    ///
    /// # Errors
    ///
    /// Returns an [`Other`](ModelsErrorKind::Other) error when the provider fails to perform the
    /// lookup.
    fn get(
        &self,
        name: &ModelName,
    ) -> impl Future<Output = Result<Option<Model>, Self::Error>> + Send;

    /// Streams a response to the provided input.
    ///
    /// A stream ends with an error or exactly one [`ResponseEnd`](ModelResponseChunk::ResponseEnd),
    /// [`Yield`](ModelResponseChunk::Yield) or [`Refused`](ModelResponseChunk::Refused).
    /// Otherwise the response is incomplete.
    ///
    /// Use `Refused` only when the provider explicitly declines to generate a response. The
    /// runtime ends the turn without running tools from this generation. A response declining
    /// the user's request in text is still a response.
    ///
    /// Yield at a resumable boundary. The runtime appends the response, runs tools and checks
    /// for steering as usual before generating again. Yielding requests more work immediately.
    /// It must make progress. It is not a way to wait. A blocking tool can still end the turn
    /// with [`EndTurn`](ToolEvent::EndTurn), just as after a non-yielding response.
    ///
    /// After a yield, even by another provider, input may be empty with a continuation or
    /// end with [`ModelInput::Assistant`] on replay. Compaction may replace the checkpoint
    /// before generation resumes.
    ///
    /// Emitting a response does not guarantee it commits. A generation may be repeated from
    /// the same prefix, including after a restart.
    ///
    /// # Errors
    ///
    /// Yields errors with the following error kinds:
    ///
    /// - [`InvalidContinuation`](ModelsErrorKind::InvalidContinuation) when the conversation can't
    ///   be continued using the provided continuation token.
    /// - [`InvalidCompaction`](ModelsErrorKind::InvalidCompaction) when the input contains
    ///   compaction state that this model cannot use.
    /// - [`ContextTooLong`](ModelsErrorKind::ContextTooLong) when the context of the conversation
    ///   exceeds the model's maximum context window.
    /// - [`Other`](ModelsErrorKind::Other) when there are any other provider specific errors.
    ///
    /// An error terminates the stream.
    fn generate(
        &self,
        context: &ModelContext,
        continuation: Option<&ModelContinuation>,
        input: &[ModelInput],
    ) -> impl Stream<Item = Result<ModelResponseChunk, Self::Error>> + Send;

    /// Compacts the provided input.
    ///
    /// The `context` and `input` allow providers to reuse the cache from previous generations.
    ///
    /// Implementations may use native compaction or generate a summary. `instructions` overrides
    /// the default summarization instructions.
    ///
    /// The returned input replaces the full context covered by this call.
    ///
    /// # Errors
    ///
    /// Returns errors with the following error kinds:
    ///
    /// - [`InvalidContinuation`](ModelsErrorKind::InvalidContinuation) when the provided
    ///   continuation cannot be used for compaction.
    /// - [`InvalidCompaction`](ModelsErrorKind::InvalidCompaction) when the input contains
    ///   compaction state that this model cannot use.
    /// - [`ContextTooLong`](ModelsErrorKind::ContextTooLong) when the context of the conversation
    ///   exceeds the model's maximum context window.
    /// - [`Other`](ModelsErrorKind::Other) when there are any other provider specific errors.
    fn compact(
        &self,
        context: &ModelContext,
        continuation: Option<&ModelContinuation>,
        input: &[ModelInput],
        instructions: Option<&str>,
    ) -> impl Future<Output = Result<ModelCompactionResponse, Self::Error>> + Send;
}

/// The kind of error returned by a model provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ModelsErrorKind {
    /// The continuation token isn't valid for this model.
    ///
    /// This may be because it was issued by another model, or because it has expired.
    InvalidContinuation,
    /// The input contains compaction state that this model cannot use.
    InvalidCompaction,
    /// The context of the conversation exceeds the model's context window.
    ContextTooLong,
    /// An error not covered by any other kind.
    Other,
}

// === Tools ===

/// Provides access to tools.
pub trait Tools {
    /// The error type returned by this provider.
    ///
    /// Its [`recovery`](crate::Error::recovery) decides whether the runtime retries a failed
    /// call or stalls the agent.
    type Error: crate::Error<ToolsErrorKind> + 'static;

    /// Returns the tools and toolkits that exist among the given names.
    ///
    /// Returns at most one entry for each name. A name without an entry does not exist. One call is
    /// one lookup, so an implementation can answer it from one view of each of its sources.
    ///
    /// # Errors
    ///
    /// Returns an [`Other`](ToolsErrorKind::Other) error when the provider fails to perform the
    /// lookup.
    fn load(
        &self,
        tools: &[ToolName],
        toolkits: &[ToolkitName],
    ) -> impl Future<Output = Result<(Vec<Tool>, Vec<Toolkit>), Self::Error>> + Send;

    /// Streams the execution of a tool.
    ///
    /// `is_retry` indicates whether this execution may have been attempted before. An earlier
    /// attempt may still be running or may already have completed. The first execution after a
    /// suspension is not a retry.
    ///
    /// A successful stream ends with [`Output`](ToolEvent::Output), [`EndTurn`](ToolEvent::EndTurn)
    /// or [`Suspended`](ToolEvent::Suspended). Ending without one of these means an
    /// incomplete execution, which the runtime retries. Before the final item, a
    /// [`Detached`](ToolEvent::Detached) lets the call continue in the background. If a blocking
    /// call suspends without a time, the runtime stalls the agent until a client clears the stall.
    ///
    /// # Errors
    ///
    /// A provider error ends the stream. If retrying would be unsafe, return an
    /// [`Output`](ToolEvent::Output) with [`is_error`](ToolOutput::is_error) set instead.
    fn execute(
        &self,
        context: &ToolContext,
        is_retry: bool,
        input: &JsonObject,
    ) -> impl Stream<Item = Result<ToolEvent, Self::Error>> + Send;

    /// Interrupts a call and returns its output.
    ///
    /// The tool may need to stop external work. The call may not have started yet.
    /// This operation can be retried, including after a restart.
    ///
    /// # Errors
    ///
    /// Returns [`Other`](ToolsErrorKind::Other) when interruption fails.
    fn interrupt(
        &self,
        context: &ToolContext,
        input: &JsonObject,
    ) -> impl Future<Output = Result<ToolOutput, Self::Error>> + Send;

    /// Returns the output for an unknown tool.
    ///
    /// # Errors
    ///
    /// Returns an [`Other`](ToolsErrorKind::Other) error when the provider fails to produce the
    /// output.
    fn unknown_tool_output(
        &self,
        agent_id: AgentId,
        call: &ToolCall,
    ) -> impl Future<Output = Result<ToolOutput, Self::Error>> + Send;
}

/// The kind of error returned by a tools provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ToolsErrorKind {
    /// A provider error.
    Other,
}

// === Prompts ===

/// Provides access to prompts.
pub trait Prompts {
    /// The error type returned by this provider.
    type Error: core::error::Error + 'static;

    /// Returns the prompt with the given name.
    ///
    /// # Errors
    ///
    /// Returns an error when the provider fails to perform the lookup.
    fn get(
        &self,
        name: &PromptName,
    ) -> impl Future<Output = Result<Option<Prompt>, Self::Error>> + Send;

    /// Renders a prompt using the provided input.
    ///
    /// # Errors
    ///
    /// Returns an error when the provider fails to render the prompt.
    fn render(
        &self,
        context: &PromptContext,
        input: &JsonObject,
    ) -> impl Future<Output = Result<PromptResponse, Self::Error>> + Send;
}

// === Error Handler ===

/// Handles errors and controls retry backoff.
pub trait ErrorHandler {
    /// Handles an error.
    ///
    /// This is typically used for error reporting.
    fn handle_error<E>(&self, error: E) -> impl Future<Output = ()> + Send
    where
        E: core::error::Error;

    /// Handles an error with a backoff.
    ///
    /// This is typically used for error reporting.
    ///
    /// The future returned by this method will become ready once its backoff has completed.
    fn handle_error_with_backoff<E>(
        &self,
        error: E,
        retries: u32,
    ) -> impl Future<Output = ()> + Send
    where
        E: core::error::Error;
}

// === Idle Handler ===

/// Controls when an idle runtime may exit.
pub trait IdleHandler {
    /// Waits until an idle runtime may exit.
    fn on_idle(&self) -> impl Future<Output = ()> + Send;
}

// === Stores ===

/// Provides storage operations used by the runtime.
pub trait RuntimeStore {
    /// The error type returned by this provider.
    type Error: crate::Error<RuntimeStoreErrorKind> + 'static;

    /// Returns the agent with the given ID.
    ///
    /// # Errors
    ///
    /// Returns an error when the provider fails to perform the lookup.
    fn agent(
        &self,
        agent_id: AgentId,
    ) -> impl Future<Output = Result<Option<Agent>, Self::Error>> + Send;

    /// Returns the state of the agent with the given ID.
    ///
    /// # Errors
    ///
    /// Returns an error when the provider fails to perform the lookup.
    fn agent_state(
        &self,
        agent_id: AgentId,
    ) -> impl Future<Output = Result<Option<AgentState>, Self::Error>> + Send;

    /// Streams wakes to drive the runtime.
    ///
    /// The stream first yields wakes for all outstanding work. After that, it yields wakes when
    /// there is new activity. Whenever the stream has caught up, it will yield [`Idle`](Wake::Idle)
    /// once. There is outstanding work when there are unprocessed events, pending messages,
    /// unresolved tool calls, or an interrupt intent for the agent.
    ///
    /// New activity is caused by mutations made by the corresponding [`ClientStore`], by detach
    /// events appended by [`detach_tool_call`](Self::detach_tool_call) and by the time of a
    /// [suspended](Self::suspend_tool_call) tool call passing. Other mutations made by the runtime
    /// do not trigger new wakes. A stalled agent has no outstanding work, so it is only woken by
    /// the client mutations that clear the stall, by its deadline passing, or by a detach, which
    /// does not clear the stall.
    ///
    /// # Partitioning
    ///
    /// Stores may partition wakes by agent between different instances of the store. In such
    /// stores, the stream internally manages claims on its agents and yields
    /// [`Release`](Wake::Release) once the claim is lost. Consumers should abort in-flight work and
    /// drop any resources for a released agent as soon as possible.
    ///
    /// Partitioning only affects wake delivery. Other methods on the store can be used for agents
    /// across partitions. Temporary overlapping consumers during repartition are allowed and
    /// handled by optimistic concurrency control on all write methods.
    ///
    /// # Errors
    ///
    /// Yields an error when the provider has an internal failure. An error terminates the stream.
    fn wakes(&self) -> impl Stream<Item = Result<Wake, Self::Error>> + Send;

    /// Streams events from the event log in descending cursor order.
    ///
    /// Includes events at or before `from` and strictly after `until`. When `until` is `None`,
    /// there is no lower bound.
    ///
    /// # Errors
    ///
    /// Yields errors with the following error kinds:
    ///
    /// - [`Conflict`](RuntimeStoreErrorKind::Conflict) when there is no agent with the provided ID.
    /// - [`Other`](RuntimeStoreErrorKind::Other) when there are any other provider specific errors.
    ///
    /// An error terminates the stream.
    fn events(
        &self,
        agent_id: AgentId,
        from: EventCursor,
        until: Option<EventCursor>,
    ) -> impl Stream<Item = Result<Event, Self::Error>> + Send;

    /// Settles an agent's interrupt intent.
    ///
    /// Atomically appends the provided tool results and an
    /// [`Interrupted`](crate::TurnEnd::Interrupted) turn end, clears the interrupt intent, and
    /// parks the agent at the turn end. Each result consumes its call's pending messages
    /// immediately before that result, as in [`append_tool_result`](Self::append_tool_result).
    ///
    /// # Errors
    ///
    /// Returns errors with the following error kinds:
    ///
    /// - [`Conflict`](RuntimeStoreErrorKind::Conflict) when:
    ///   - there is no agent with the provided ID.
    ///   - the event log's latest event doesn't match `expected_latest_event`.
    ///   - the agent has no interrupt intent.
    ///   - the provided results do not correspond exactly to the unresolved synchronous tool calls
    ///     and those with interrupt intents. Detached calls are not synchronous.
    /// - [`Other`](RuntimeStoreErrorKind::Other) when there are any other provider specific errors.
    fn settle_interrupt(
        &self,
        agent_id: AgentId,
        expected_latest_event: Option<EventCursor>,
        tool_results: &[ToolResult],
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// Parks the agent.
    ///
    /// Parking marks the event log as processed through to the latest event. This means events up
    /// to that point no longer count as outstanding work. Pending messages and an interrupt intent
    /// still do.
    ///
    /// # Errors
    ///
    /// Returns errors with the following error kinds:
    ///
    /// - [`Conflict`](RuntimeStoreErrorKind::Conflict) when:
    ///   - there is no agent with the provided ID.
    ///   - the event log's latest event doesn't match `expected_latest_event`.
    /// - [`Other`](RuntimeStoreErrorKind::Other) when there are any other provider specific errors.
    fn park(
        &self,
        agent_id: AgentId,
        expected_latest_event: Option<EventCursor>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// Stalls the agent until an optional deadline.
    ///
    /// A stalled agent has no outstanding work until a client clears the stall by sending it a
    /// message, interrupting it or its tool calls, or resuming it. When `until` passes, the store
    /// clears the stall as resuming does. Stalling does not change the event log. Stalling an agent
    /// that is already stalled replaces its reason and deadline.
    ///
    /// The runtime starts no new work for a stalled agent but does not cancel tool calls it has
    /// already started. Appending their results does not clear the stall.
    ///
    /// # Errors
    ///
    /// Returns errors with the following error kinds:
    ///
    /// - [`Conflict`](RuntimeStoreErrorKind::Conflict) when:
    ///   - there is no agent with the provided ID.
    ///   - the event log's latest event doesn't match `expected_latest_event`.
    ///   - the agent's [`stall_token`](AgentState::stall_token) doesn't match
    ///     `expected_stall_token`.
    /// - [`Other`](RuntimeStoreErrorKind::Other) when there are any other provider specific errors.
    fn stall(
        &self,
        agent_id: AgentId,
        expected_latest_event: Option<EventCursor>,
        expected_stall_token: StallToken,
        reason: &StallReason,
        until: Option<Timestamp>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// Moves pending messages into the agent's event log.
    ///
    /// Consumes all pending steering messages. If there are none and `allow_queued` is true,
    /// consumes the first queued message in the store's order, which is arrival order unless the
    /// store reorders its queue. Appending the messages and removing them from pending storage
    /// happen atomically.
    ///
    /// Returns whether any messages were consumed.
    ///
    /// # Errors
    ///
    /// Returns errors with the following error kinds:
    ///
    /// - [`Conflict`](RuntimeStoreErrorKind::Conflict) when:
    ///   - there is no agent with the provided ID.
    ///   - the event log's latest event doesn't match `expected_latest_event`.
    ///   - the agent has an interrupt intent.
    /// - [`Other`](RuntimeStoreErrorKind::Other) when there are any other provider specific errors.
    fn consume_messages(
        &self,
        agent_id: AgentId,
        expected_latest_event: Option<EventCursor>,
        allow_queued: bool,
    ) -> impl Future<Output = Result<bool, Self::Error>> + Send;

    /// Publishes a model response chunk as a live preview.
    ///
    /// `input_cursor` identifies the event log position used to generate the response. `sequence`
    /// should start at zero for each generation attempt and increase by one per chunk.
    ///
    /// If sequence continuity is lost for an input cursor, the store invalidates its preview and
    /// suppresses further chunks for that cursor. Clients must discard the invalidated preview and
    /// wait for the committed response.
    ///
    /// Chunks do not become part of the event log or trigger runtime wakes. The committed response
    /// supersedes its preview.
    ///
    /// # Errors
    ///
    /// Returns an error when the provider fails to publish the chunk.
    fn publish_model_response_chunk(
        &self,
        agent_id: AgentId,
        input_cursor: EventCursor,
        sequence: u32,
        chunk: &ModelResponseChunk,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// Reports that the runtime has started a compaction attempt.
    ///
    /// `input_cursor` identifies the event log position being compacted. The notification is
    /// transient and does not become part of the event log or trigger runtime wakes. Repeated
    /// notifications for the same cursor are harmless.
    ///
    /// An obsolete input cursor or a pending interrupt suppresses the notification. A later
    /// committed event or response preview supersedes it. It may remain visible during retries and
    /// does not establish that a provider request is still running.
    ///
    /// # Errors
    ///
    /// Returns an error when the provider fails to publish the notification.
    fn publish_compaction_started(
        &self,
        agent_id: AgentId,
        input_cursor: EventCursor,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// Appends a model response to the agent's event log.
    ///
    /// The response supersedes any live preview for `expected_latest_event`. When `ends_turn` is
    /// true, atomically appends a [`Completed`](crate::TurnEnd::Completed) turn end after the
    /// response.
    ///
    /// # Errors
    ///
    /// Returns errors with the following error kinds:
    ///
    /// - [`Conflict`](RuntimeStoreErrorKind::Conflict) when:
    ///   - there is no agent with the provided ID.
    ///   - the event log's latest event doesn't match `expected_latest_event`.
    ///   - the agent is parked at `expected_latest_event`.
    ///   - there are unresolved synchronous tool calls.
    ///   - tool call IDs in the response are duplicated or already exist in the agent's history.
    /// - [`Other`](RuntimeStoreErrorKind::Other) when there are any other provider specific errors.
    fn append_model_response(
        &self,
        agent_id: AgentId,
        expected_latest_event: EventCursor,
        ends_turn: bool,
        response: &ModelResponse,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// Ends the turn with a [`Refused`](crate::TurnEnd::Refused) event instead of a model
    /// response. The event supersedes any live preview for `expected_latest_event`.
    ///
    /// # Errors
    ///
    /// Returns [`Conflict`](RuntimeStoreErrorKind::Conflict) if the agent does not exist, its
    /// latest event differs from `expected_latest_event`, it is parked there or it has unresolved
    /// synchronous tool calls. Returns [`Other`](RuntimeStoreErrorKind::Other) for other failures.
    fn append_model_refusal(
        &self,
        agent_id: AgentId,
        expected_latest_event: EventCursor,
        refusal: &ModelRefusal,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// Appends a compaction to the agent's event log.
    ///
    /// If the agent is parked at `expected_latest_event`, it remains parked at the new event.
    ///
    /// # Errors
    ///
    /// Returns errors with the following error kinds:
    ///
    /// - [`Conflict`](RuntimeStoreErrorKind::Conflict) when:
    ///   - there is no agent with the provided ID.
    ///   - the event log's latest event doesn't match `expected_latest_event`.
    ///   - the compaction's [`last_event`](Compaction::last_event) does not identify an event in
    ///     the agent's log.
    ///   - there are unresolved synchronous tool calls at the compaction's
    ///     [`last_event`](Compaction::last_event).
    ///   - the compaction's pending tool calls do not match the unresolved async tool calls at its
    ///     [`last_event`](Compaction::last_event), with calls detached by then marked as async.
    /// - [`Other`](RuntimeStoreErrorKind::Other) when there are any other provider specific errors.
    fn append_compaction(
        &self,
        agent_id: AgentId,
        expected_latest_event: EventCursor,
        compaction: &Compaction,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// Prepares a tool call.
    ///
    /// Returns whether the same tool call has previously been prepared. The
    /// first preparation for a given agent ID and call ID pair, and the first after each
    /// suspension, returns `false`. Other preparations return `true`.
    ///
    /// A previous preparation does not guarantee that execution actually began.
    ///
    /// # Errors
    ///
    /// Returns errors with the following error kinds:
    ///
    /// - [`Conflict`](RuntimeStoreErrorKind::Conflict) when:
    ///   - there is no agent with the provided ID.
    ///   - there is no unresolved tool call with the provided ID.
    /// - [`Other`](RuntimeStoreErrorKind::Other) when there are any other provider specific errors.
    fn prepare_tool_call(
        &self,
        agent_id: AgentId,
        call_id: &ToolCallId,
    ) -> impl Future<Output = Result<bool, Self::Error>> + Send;

    /// Records that a tool call continues in the background.
    ///
    /// Appends a [`ToolCallDetached`](crate::EventPayload::ToolCallDetached) event, after which the
    /// call counts as async and the agent is woken. No event is appended for an async call.
    /// The first detach of a call wins. Later ones succeed without changing anything.
    ///
    /// # Errors
    ///
    /// Returns errors with the following error kinds:
    ///
    /// - [`Conflict`](RuntimeStoreErrorKind::Conflict) when:
    ///   - there is no agent with the provided ID.
    ///   - there is no unresolved tool call with the provided ID.
    ///   - the call has not detached and is interrupted. That is, it has an interrupt intent, or
    ///     the agent has one and the call is synchronous.
    /// - [`Other`](RuntimeStoreErrorKind::Other) when there are any other provider specific errors.
    fn detach_tool_call(
        &self,
        agent_id: AgentId,
        call_id: &ToolCallId,
        output: &ToolOutput,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// Suspends a tool call, optionally until a time.
    ///
    /// The next preparation of the call returns `false`. The call is
    /// one of the agent's [`suspended_tool_calls`](AgentState::suspended_tool_calls) until its time
    /// passes or the call resolves. A time that passes wakes the agent unless it is stalled,
    /// also when the time has already passed. Only async or detached calls may omit the time.
    /// Suspending does not change the event log. Suspending a call that is already suspended
    /// replaces its time, including removing it.
    ///
    /// # Errors
    ///
    /// Returns errors with the following error kinds:
    ///
    /// - [`Conflict`](RuntimeStoreErrorKind::Conflict) when:
    ///   - there is no agent with the provided ID.
    ///   - there is no unresolved tool call with the provided ID.
    ///   - the time is absent and the call is blocking.
    /// - [`Other`](RuntimeStoreErrorKind::Other) when there are any other provider specific errors.
    fn suspend_tool_call(
        &self,
        agent_id: AgentId,
        call_id: &ToolCallId,
        until: Option<Timestamp>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// Resolves a tool call without requesting a turn end.
    ///
    /// # Errors
    ///
    /// As for [`resolve_tool_call`](Self::resolve_tool_call).
    fn append_tool_result(
        &self,
        agent_id: AgentId,
        result: &ToolResult,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send {
        self.resolve_tool_call(agent_id, result, false)
    }

    /// Appends a tool result to the agent's event log.
    ///
    /// The first committed result for a tool call wins. Existing results are never replaced.
    /// Committing a result clears the call's interrupt intent.
    ///
    /// Atomically with the result, consumes all pending messages on this agent whose
    /// [origin](crate::MessageOrigin::ToolCall) is this call. Appends them as
    /// [inputs](crate::EventPayload::Input) in the store's current queue order immediately before
    /// the result, regardless of mode. Other messages stay pending. This does not clear a stall.
    ///
    /// If requested, atomically append [`ToolRequested`](crate::TurnEnd::ToolRequested) after
    /// the result only when all of the following hold. Otherwise commit just as usual.
    ///
    /// - The output is not an error and neither the agent nor this call has an interrupt intent.
    /// - This is the only unresolved synchronous call. Detached calls count as async.
    /// - After consuming messages and immediately before the result, the last event is the
    ///   response that made this call and no steering messages are pending.
    ///
    /// An unrelated pending queued message waits for the next turn.
    ///
    /// # Errors
    ///
    /// Returns errors with the following error kinds:
    ///
    /// - [`Conflict`](RuntimeStoreErrorKind::Conflict) when:
    ///   - there is no agent with the provided ID.
    ///   - there is no unresolved tool call matching the result's call ID.
    /// - [`Other`](RuntimeStoreErrorKind::Other) when there are any other provider specific errors.
    fn resolve_tool_call(
        &self,
        agent_id: AgentId,
        result: &ToolResult,
        request_turn_end: bool,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;
}

/// The kind of error returned by a runtime store provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RuntimeStoreErrorKind {
    /// There was a conflict between the caller's state and the store's state.
    ///
    /// This usually means the caller's state is out of date and should be reloaded.
    Conflict,
    /// An error not covered by any other kind.
    Other,
}

/// Provides storage operations used by clients.
///
/// # Idempotency
///
/// All mutations require an idempotency key. This allows all operations of a client store to be
/// idempotent. Mutation methods called repeatedly with the same idempotency key and arguments will
/// only perform their side effects once. After a mutation succeeds, matching retries return success
/// even if the store's state has since changed. Reusing a key with a different method or arguments
/// returns an [`IdempotencyConflict`](ClientStoreErrorKind::IdempotencyConflict) error.
pub trait ClientStore {
    /// The error type returned by this provider.
    type Error: crate::Error<ClientStoreErrorKind> + 'static;

    /// Creates an agent with an optional initial message.
    ///
    /// The agent starts parked with an empty event log. If provided, the message is added to its
    /// pending messages atomically on creation.
    ///
    /// # Errors
    ///
    /// Returns errors with the following error kinds:
    ///
    /// - [`Conflict`](ClientStoreErrorKind::Conflict) when the agent ID is already in use.
    /// - [`IdempotencyConflict`](ClientStoreErrorKind::IdempotencyConflict) when the key was used
    ///   with a different method or arguments.
    /// - [`Other`](ClientStoreErrorKind::Other) when there are any other provider specific errors.
    fn create_agent(
        &self,
        idempotency_key: &str,
        agent: &Agent,
        message: Option<&Message>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// Interrupts an agent with an optional message.
    ///
    /// Sets the agent's interrupt intent and, if provided, adds the message to its pending messages
    /// atomically. Existing pending messages are preserved. Except for messages consumed with
    /// tool results, they wait until the runtime settles the interrupt. Interrupting an agent
    /// clears a stall.
    ///
    /// Synchronous tool calls are interrupted with the turn. When `include_async_tool_calls` is
    /// true, so are async tool calls that are unresolved when the interrupt settles, including
    /// those added after this call. Otherwise they continue. An interrupt that excludes async tool
    /// calls does not withdraw a pending one that includes them or any tool call interrupt intents.
    ///
    /// # Errors
    ///
    /// Returns errors with the following error kinds:
    ///
    /// - [`Conflict`](ClientStoreErrorKind::Conflict) when the provided message ID is already in
    ///   use for the agent or the message comes from a resolved tool call.
    /// - [`IdempotencyConflict`](ClientStoreErrorKind::IdempotencyConflict) when the key was used
    ///   with a different method or arguments.
    /// - [`AgentNotFound`](ClientStoreErrorKind::AgentNotFound) when the agent does not exist.
    /// - [`Other`](ClientStoreErrorKind::Other) when there are any other provider specific errors.
    fn interrupt_agent(
        &self,
        idempotency_key: &str,
        agent_id: AgentId,
        include_async_tool_calls: bool,
        message: Option<&Message>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// Interrupts tool calls without interrupting the agent.
    ///
    /// Sets interrupt intents on the provided tool calls. Calls that are already resolved are
    /// ignored. Unless another result is committed first, a call's interrupted output becomes its
    /// result. The agent continues as it would after any other tool result, and in-flight model
    /// requests are not aborted. Interrupting tool calls clears a stall.
    ///
    /// # Errors
    ///
    /// Returns errors with the following error kinds:
    ///
    /// - [`Conflict`](ClientStoreErrorKind::Conflict) when a call ID does not identify a tool call
    ///   of the agent.
    /// - [`IdempotencyConflict`](ClientStoreErrorKind::IdempotencyConflict) when the key was used
    ///   with a different method or arguments.
    /// - [`AgentNotFound`](ClientStoreErrorKind::AgentNotFound) when the agent does not exist.
    /// - [`Other`](ClientStoreErrorKind::Other) when there are any other provider specific errors.
    fn interrupt_tool_calls(
        &self,
        idempotency_key: &str,
        agent_id: AgentId,
        call_ids: &[ToolCallId],
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// Sends a message to an agent.
    ///
    /// The runtime consumes the message according to its mode or with its originating tool call's
    /// result, whichever comes first. Sending a message clears a stall.
    ///
    /// # Errors
    ///
    /// Returns errors with the following error kinds:
    ///
    /// - [`Conflict`](ClientStoreErrorKind::Conflict) when the message ID is already in use for the
    ///   agent or the message comes from a resolved tool call.
    /// - [`IdempotencyConflict`](ClientStoreErrorKind::IdempotencyConflict) when the key was used
    ///   with a different method or arguments.
    /// - [`AgentNotFound`](ClientStoreErrorKind::AgentNotFound) when the agent does not exist.
    /// - [`Other`](ClientStoreErrorKind::Other) when there are any other provider specific errors.
    fn send_message(
        &self,
        idempotency_key: &str,
        agent_id: AgentId,
        message: &Message,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// Resumes a stalled agent.
    ///
    /// The runtime retries the agent's outstanding work. Resuming an agent that isn't stalled
    /// succeeds without changing it.
    ///
    /// # Errors
    ///
    /// Returns errors with the following error kinds:
    ///
    /// - [`IdempotencyConflict`](ClientStoreErrorKind::IdempotencyConflict) when the key was used
    ///   with a different method or arguments.
    /// - [`AgentNotFound`](ClientStoreErrorKind::AgentNotFound) when the agent does not exist.
    /// - [`Other`](ClientStoreErrorKind::Other) when there are any other provider specific errors.
    fn resume_agent(
        &self,
        idempotency_key: &str,
        agent_id: AgentId,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;
}

/// The kind of error returned by a client store provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ClientStoreErrorKind {
    /// The operation conflicts with the store's current state.
    Conflict,
    /// The idempotency key was used with a different method or arguments.
    IdempotencyConflict,
    /// The agent does not exist.
    AgentNotFound,
    /// An error not covered by any other kind.
    Other,
}

// === Macros ===

macro_rules! impl_roles_for_pointer {
    ($t:ty) => {
        #[warn(clippy::missing_trait_methods)]
        impl<T> Roles for $t
        where
            T: Roles + ?Sized,
        {
            type Error = T::Error;

            fn get(
                &self,
                name: &RoleName,
            ) -> impl Future<Output = Result<Option<Role>, Self::Error>> + Send {
                (**self).get(name)
            }
        }
    };
}

macro_rules! impl_models_for_pointer {
    ($t:ty) => {
        #[warn(clippy::missing_trait_methods)]
        impl<T> Models for $t
        where
            T: Models + ?Sized,
        {
            type Error = T::Error;

            fn get(
                &self,
                name: &ModelName,
            ) -> impl Future<Output = Result<Option<Model>, Self::Error>> + Send {
                (**self).get(name)
            }

            fn generate(
                &self,
                context: &ModelContext,
                continuation: Option<&ModelContinuation>,
                input: &[ModelInput],
            ) -> impl Stream<Item = Result<ModelResponseChunk, Self::Error>> + Send {
                (**self).generate(context, continuation, input)
            }

            fn compact(
                &self,
                context: &ModelContext,
                continuation: Option<&ModelContinuation>,
                input: &[ModelInput],
                instructions: Option<&str>,
            ) -> impl Future<Output = Result<ModelCompactionResponse, Self::Error>> + Send {
                (**self).compact(context, continuation, input, instructions)
            }
        }
    };
}

macro_rules! impl_tools_for_pointer {
    ($t:ty) => {
        #[warn(clippy::missing_trait_methods)]
        impl<T> Tools for $t
        where
            T: Tools + ?Sized,
        {
            type Error = T::Error;

            fn load(
                &self,
                tools: &[ToolName],
                toolkits: &[ToolkitName],
            ) -> impl Future<Output = Result<(Vec<Tool>, Vec<Toolkit>), Self::Error>> + Send {
                (**self).load(tools, toolkits)
            }

            fn execute(
                &self,
                context: &ToolContext,
                is_retry: bool,
                input: &JsonObject,
            ) -> impl Stream<Item = Result<ToolEvent, Self::Error>> + Send {
                (**self).execute(context, is_retry, input)
            }

            fn interrupt(
                &self,
                context: &ToolContext,
                input: &JsonObject,
            ) -> impl Future<Output = Result<ToolOutput, Self::Error>> + Send {
                (**self).interrupt(context, input)
            }

            fn unknown_tool_output(
                &self,
                agent_id: AgentId,
                call: &ToolCall,
            ) -> impl Future<Output = Result<ToolOutput, Self::Error>> + Send {
                (**self).unknown_tool_output(agent_id, call)
            }
        }
    };
}

macro_rules! impl_prompts_for_pointer {
    ($t:ty) => {
        #[warn(clippy::missing_trait_methods)]
        impl<T> Prompts for $t
        where
            T: Prompts + ?Sized,
        {
            type Error = T::Error;

            fn get(
                &self,
                name: &PromptName,
            ) -> impl Future<Output = Result<Option<Prompt>, Self::Error>> + Send {
                (**self).get(name)
            }

            fn render(
                &self,
                context: &PromptContext,
                input: &JsonObject,
            ) -> impl Future<Output = Result<PromptResponse, Self::Error>> + Send {
                (**self).render(context, input)
            }
        }
    };
}

macro_rules! impl_error_handler_for_pointer {
    ($t:ty) => {
        #[warn(clippy::missing_trait_methods)]
        impl<T> ErrorHandler for $t
        where
            T: ErrorHandler + ?Sized,
        {
            fn handle_error<E>(&self, error: E) -> impl Future<Output = ()> + Send
            where
                E: core::error::Error,
            {
                (**self).handle_error(error)
            }

            fn handle_error_with_backoff<E>(
                &self,
                error: E,
                retries: u32,
            ) -> impl Future<Output = ()> + Send
            where
                E: core::error::Error,
            {
                (**self).handle_error_with_backoff(error, retries)
            }
        }
    };
}

macro_rules! impl_idle_handler_for_pointer {
    ($t:ty) => {
        #[warn(clippy::missing_trait_methods)]
        impl<T> IdleHandler for $t
        where
            T: IdleHandler + ?Sized,
        {
            fn on_idle(&self) -> impl Future<Output = ()> + Send {
                (**self).on_idle()
            }
        }
    };
}

macro_rules! impl_runtime_store_for_pointer {
    ($t:ty) => {
        #[warn(clippy::missing_trait_methods)]
        impl<T> RuntimeStore for $t
        where
            T: RuntimeStore + ?Sized,
        {
            type Error = T::Error;

            fn agent(
                &self,
                agent_id: AgentId,
            ) -> impl Future<Output = Result<Option<Agent>, Self::Error>> + Send {
                (**self).agent(agent_id)
            }

            fn agent_state(
                &self,
                agent_id: AgentId,
            ) -> impl Future<Output = Result<Option<AgentState>, Self::Error>> + Send {
                (**self).agent_state(agent_id)
            }

            fn wakes(&self) -> impl Stream<Item = Result<Wake, Self::Error>> + Send {
                (**self).wakes()
            }

            fn events(
                &self,
                agent_id: AgentId,
                from: EventCursor,
                until: Option<EventCursor>,
            ) -> impl Stream<Item = Result<Event, Self::Error>> + Send {
                (**self).events(agent_id, from, until)
            }

            fn settle_interrupt(
                &self,
                agent_id: AgentId,
                expected_latest_event: Option<EventCursor>,
                tool_results: &[ToolResult],
            ) -> impl Future<Output = Result<(), Self::Error>> + Send {
                (**self).settle_interrupt(agent_id, expected_latest_event, tool_results)
            }

            fn park(
                &self,
                agent_id: AgentId,
                expected_latest_event: Option<EventCursor>,
            ) -> impl Future<Output = Result<(), Self::Error>> + Send {
                (**self).park(agent_id, expected_latest_event)
            }

            fn stall(
                &self,
                agent_id: AgentId,
                expected_latest_event: Option<EventCursor>,
                expected_stall_token: StallToken,
                reason: &StallReason,
                until: Option<Timestamp>,
            ) -> impl Future<Output = Result<(), Self::Error>> + Send {
                (**self).stall(
                    agent_id,
                    expected_latest_event,
                    expected_stall_token,
                    reason,
                    until,
                )
            }

            fn consume_messages(
                &self,
                agent_id: AgentId,
                expected_latest_event: Option<EventCursor>,
                allow_queued: bool,
            ) -> impl Future<Output = Result<bool, Self::Error>> + Send {
                (**self).consume_messages(agent_id, expected_latest_event, allow_queued)
            }

            fn publish_model_response_chunk(
                &self,
                agent_id: AgentId,
                input_cursor: EventCursor,
                sequence: u32,
                chunk: &ModelResponseChunk,
            ) -> impl Future<Output = Result<(), Self::Error>> + Send {
                (**self).publish_model_response_chunk(agent_id, input_cursor, sequence, chunk)
            }

            fn publish_compaction_started(
                &self,
                agent_id: AgentId,
                input_cursor: EventCursor,
            ) -> impl Future<Output = Result<(), Self::Error>> + Send {
                (**self).publish_compaction_started(agent_id, input_cursor)
            }

            fn append_model_response(
                &self,
                agent_id: AgentId,
                expected_latest_event: EventCursor,
                ends_turn: bool,
                response: &ModelResponse,
            ) -> impl Future<Output = Result<(), Self::Error>> + Send {
                (**self).append_model_response(agent_id, expected_latest_event, ends_turn, response)
            }

            fn append_model_refusal(
                &self,
                agent_id: AgentId,
                expected_latest_event: EventCursor,
                refusal: &ModelRefusal,
            ) -> impl Future<Output = Result<(), Self::Error>> + Send {
                (**self).append_model_refusal(agent_id, expected_latest_event, refusal)
            }

            fn append_compaction(
                &self,
                agent_id: AgentId,
                expected_latest_event: EventCursor,
                compaction: &Compaction,
            ) -> impl Future<Output = Result<(), Self::Error>> + Send {
                (**self).append_compaction(agent_id, expected_latest_event, compaction)
            }

            fn prepare_tool_call(
                &self,
                agent_id: AgentId,
                call_id: &ToolCallId,
            ) -> impl Future<Output = Result<bool, Self::Error>> + Send {
                (**self).prepare_tool_call(agent_id, call_id)
            }

            fn detach_tool_call(
                &self,
                agent_id: AgentId,
                call_id: &ToolCallId,
                output: &ToolOutput,
            ) -> impl Future<Output = Result<(), Self::Error>> + Send {
                (**self).detach_tool_call(agent_id, call_id, output)
            }

            fn suspend_tool_call(
                &self,
                agent_id: AgentId,
                call_id: &ToolCallId,
                until: Option<Timestamp>,
            ) -> impl Future<Output = Result<(), Self::Error>> + Send {
                (**self).suspend_tool_call(agent_id, call_id, until)
            }

            fn append_tool_result(
                &self,
                agent_id: AgentId,
                result: &ToolResult,
            ) -> impl Future<Output = Result<(), Self::Error>> + Send {
                (**self).append_tool_result(agent_id, result)
            }

            fn resolve_tool_call(
                &self,
                agent_id: AgentId,
                result: &ToolResult,
                request_turn_end: bool,
            ) -> impl Future<Output = Result<(), Self::Error>> + Send {
                (**self).resolve_tool_call(agent_id, result, request_turn_end)
            }
        }
    };
}

macro_rules! impl_client_store_for_pointer {
    ($t:ty) => {
        #[warn(clippy::missing_trait_methods)]
        impl<T> ClientStore for $t
        where
            T: ClientStore + ?Sized,
        {
            type Error = T::Error;

            fn create_agent(
                &self,
                idempotency_key: &str,
                agent: &Agent,
                message: Option<&Message>,
            ) -> impl Future<Output = Result<(), Self::Error>> + Send {
                (**self).create_agent(idempotency_key, agent, message)
            }

            fn interrupt_agent(
                &self,
                idempotency_key: &str,
                agent_id: AgentId,
                include_async_tool_calls: bool,
                message: Option<&Message>,
            ) -> impl Future<Output = Result<(), Self::Error>> + Send {
                (**self).interrupt_agent(
                    idempotency_key,
                    agent_id,
                    include_async_tool_calls,
                    message,
                )
            }

            fn interrupt_tool_calls(
                &self,
                idempotency_key: &str,
                agent_id: AgentId,
                call_ids: &[ToolCallId],
            ) -> impl Future<Output = Result<(), Self::Error>> + Send {
                (**self).interrupt_tool_calls(idempotency_key, agent_id, call_ids)
            }

            fn send_message(
                &self,
                idempotency_key: &str,
                agent_id: AgentId,
                message: &Message,
            ) -> impl Future<Output = Result<(), Self::Error>> + Send {
                (**self).send_message(idempotency_key, agent_id, message)
            }

            fn resume_agent(
                &self,
                idempotency_key: &str,
                agent_id: AgentId,
            ) -> impl Future<Output = Result<(), Self::Error>> + Send {
                (**self).resume_agent(idempotency_key, agent_id)
            }
        }
    };
}

// === Impls ===

impl_roles_for_pointer!(&T);
impl_roles_for_pointer!(&mut T);
impl_roles_for_pointer!(Box<T>);
impl_roles_for_pointer!(Rc<T>);
impl_roles_for_pointer!(Arc<T>);

impl_models_for_pointer!(&T);
impl_models_for_pointer!(&mut T);
impl_models_for_pointer!(Box<T>);
impl_models_for_pointer!(Rc<T>);
impl_models_for_pointer!(Arc<T>);

impl_tools_for_pointer!(&T);
impl_tools_for_pointer!(&mut T);
impl_tools_for_pointer!(Box<T>);
impl_tools_for_pointer!(Rc<T>);
impl_tools_for_pointer!(Arc<T>);

impl_prompts_for_pointer!(&T);
impl_prompts_for_pointer!(&mut T);
impl_prompts_for_pointer!(Box<T>);
impl_prompts_for_pointer!(Rc<T>);
impl_prompts_for_pointer!(Arc<T>);

impl_error_handler_for_pointer!(&T);
impl_error_handler_for_pointer!(&mut T);
impl_error_handler_for_pointer!(Box<T>);
impl_error_handler_for_pointer!(Rc<T>);
impl_error_handler_for_pointer!(Arc<T>);

impl_idle_handler_for_pointer!(&T);
impl_idle_handler_for_pointer!(&mut T);
impl_idle_handler_for_pointer!(Box<T>);
impl_idle_handler_for_pointer!(Rc<T>);
impl_idle_handler_for_pointer!(Arc<T>);

impl_runtime_store_for_pointer!(&T);
impl_runtime_store_for_pointer!(&mut T);
impl_runtime_store_for_pointer!(Box<T>);
impl_runtime_store_for_pointer!(Rc<T>);
impl_runtime_store_for_pointer!(Arc<T>);

impl_client_store_for_pointer!(&T);
impl_client_store_for_pointer!(&mut T);
impl_client_store_for_pointer!(Box<T>);
impl_client_store_for_pointer!(Rc<T>);
impl_client_store_for_pointer!(Arc<T>);

impl fmt::Display for ModelsErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidContinuation => f.write_str("invalid continuation"),
            Self::InvalidCompaction => f.write_str("invalid compaction"),
            Self::ContextTooLong => f.write_str("context too long"),
            Self::Other => f.write_str("other error"),
        }
    }
}

impl fmt::Display for ToolsErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Other => f.write_str("other error"),
        }
    }
}

impl fmt::Display for RuntimeStoreErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Conflict => f.write_str("conflict"),
            Self::Other => f.write_str("other error"),
        }
    }
}

impl fmt::Display for ClientStoreErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Conflict => f.write_str("conflict"),
            Self::IdempotencyConflict => f.write_str("idempotency conflict"),
            Self::AgentNotFound => f.write_str("agent not found"),
            Self::Other => f.write_str("other error"),
        }
    }
}
