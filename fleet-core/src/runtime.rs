#![expect(
    clippy::future_not_send,
    reason = "returned Futures are Send according to _assert_run_is_send"
)]

use crate::{
    Agent, AgentId, AgentState, Backoff, Compaction, ConfiguredTool, Error as _, ErrorHandler,
    Event, EventCursor, EventLog, EventPayload, IdleHandler, Model, ModelCompactionResponse,
    ModelContext, ModelContinuation, ModelInput, ModelOutput, ModelRequest, ModelResponse,
    ModelResponseChunk, ModelTool, Models, OperationError, Role, RoleInstance, Roles, RuntimeError,
    RuntimeStore, RuntimeStoreErrorKind, Signal, SignalReceiver, SignalSender, Stall, StallToken,
    Timestamp, Tool, ToolCall, ToolCallId, ToolContext, ToolEvent, ToolKey, ToolOutput, ToolResult,
    Tools, TurnDriver, TurnStep, Wake,
};
use alloc::{
    boxed::Box,
    collections::{BTreeMap, BTreeSet, btree_map},
    vec::Vec,
};
use core::pin::{Pin, pin};
use futures_util::{
    FutureExt as _, Stream, StreamExt as _, TryStreamExt as _,
    future::{self, AbortHandle, AbortRegistration, Abortable, Aborted, Either, Fuse},
    stream::{self, FuturesUnordered},
};

/// Runs agents with pending work.
///
/// Returns when the store's wake stream ends or `idle_handler` finishes while the runtime is idle.
pub async fn run<I, E, S, R, M, T>(
    idle_handler: I,
    error_handler: E,
    store: S,
    roles: R,
    models: M,
    tools: T,
) where
    I: IdleHandler,
    E: ErrorHandler,
    S: RuntimeStore,
    R: Roles,
    M: Models,
    T: Tools,
{
    run_with_driver(
        idle_handler,
        error_handler,
        store,
        roles,
        models,
        tools,
        crate::turn_driver::NoDriver,
    )
    .await;
}

/// Runs agents, delegating selected turns to a stateful driver instead of `Models`.
pub async fn run_with_driver<I, E, S, R, M, T, D>(
    idle_handler: I,
    error_handler: E,
    store: S,
    roles: R,
    models: M,
    tools: T,
    driver: D,
) where
    I: IdleHandler,
    E: ErrorHandler,
    S: RuntimeStore,
    R: Roles,
    M: Models,
    T: Tools,
    D: TurnDriver,
{
    Runtime {
        idle_handler,
        error_handler,
        store,
        roles,
        models,
        tools,
        driver,
    }
    .run()
    .await;
}

struct Runtime<I, E, S, R, M, T, D> {
    idle_handler: I,
    error_handler: E,
    store: S,
    roles: R,
    models: M,
    tools: T,
    driver: D,
}

struct ReconcileState {
    cursor: Option<EventCursor>,
    tool_calls: BTreeMap<ToolCallId, ToolCallTask>,
    tool_results: BTreeMap<ToolCallId, ToolResult>,
}

struct ToolCallTask {
    call: ToolCall,
    abort_handle: AbortHandle,
    registration: Option<AbortRegistration>,
    stall_token: Option<StallToken>,
    stall: Option<Stall>,
}

enum ReconcileAction {
    UpdateToolCalls {
        cursor: EventCursor,
        pending_tool_calls: Vec<ToolCall>,
        detached_tool_calls: Vec<ToolCallId>,
        completed_tool_calls: Vec<ToolCallId>,
    },
    StartToolCalls {
        stall_token: StallToken,
        tool_calls: Vec<ToolCallId>,
    },
    Continue,
    Wait,
    Stall,
    Stop,
}

enum ModelResult {
    Response(ModelResponse),
    Compaction(ModelCompactionResponse),
}

struct AgentRole {
    agent: Agent,
    role: Role,
}

enum Outcome<T> {
    Completed(T),
    Obsolete,
}

enum ToolCallEnd {
    Result(ToolResult),
    Unresolved(ToolCallId),
}

struct ToolCallFailure {
    call_id: ToolCallId,
    stall: Stall,
}

#[derive(Debug)]
struct AgentNotFound;

// This is needed to work around a compiler bug that prevents the retry method from using
// `AsyncFnMut`. Once fixed, it can be removed and the method updated.
//
// https://github.com/rust-lang/rust/issues/145127
macro_rules! retry {
    ($runtime:expr, $agent_id:expr, $attempt:expr $(,)?) => {
        async {
            let mut backoff = Backoff::new(&($runtime).error_handler);

            loop {
                let result = ($attempt)
                    .await
                    .map_err(|source| Self::error(Some($agent_id), source));

                backoff.handle_result(&result).await;

                if let Ok(value) = result {
                    break value;
                }
            }
        }
    };
}

// Retries like `retry!` until an error that retrying cannot fix now, returning its stall.
macro_rules! retry_or_stall {
    ($runtime:expr, $agent_id:expr, $attempt:expr $(,)?) => {
        async {
            let mut backoff = Backoff::new(&($runtime).error_handler);

            loop {
                let error: OperationError<S::Error, R::Error, M::Error, T::Error> =
                    match ($attempt).await {
                        Ok(value) => break Ok(value),
                        Err(error) => error,
                    };

                let Some(stall) = error.stall() else {
                    let result = Err::<(), _>(Self::error(Some($agent_id), error));
                    backoff.handle_result(&result).await;
                    continue;
                };

                ($runtime)
                    .error_handler
                    .handle_error(Self::error(Some($agent_id), error))
                    .await;

                break Err(stall);
            }
        }
    };
}

impl<I, E, S, R, M, T, D> Runtime<I, E, S, R, M, T, D>
where
    I: IdleHandler,
    E: ErrorHandler,
    S: RuntimeStore,
    R: Roles,
    M: Models,
    T: Tools,
    D: TurnDriver,
{
    // === Scheduling ===

    async fn run(&self) {
        let mut tasks = FuturesUnordered::new();
        let mut signal_senders = BTreeMap::<AgentId, SignalSender>::new();
        let mut idle_cursors = BTreeMap::<AgentId, EventCursor>::new();
        let mut wakes = pin!(self.wakes());
        let mut store_is_idle = false;

        loop {
            let completion_or_wake = match future::select(tasks.next(), wakes.next()).await {
                Either::Left((Some(completion), _)) => Either::Left(completion),
                Either::Left((None, wake_future)) => {
                    match future::select(wake_future, pin!(self.handle_idle(store_is_idle))).await {
                        Either::Left((Some(wake), _)) => Either::Right(wake),
                        _ => return,
                    }
                }
                Either::Right((Some(wake), _)) => Either::Right(wake),
                Either::Right((None, _)) => return,
            };

            match completion_or_wake {
                Either::Left((agent_id, cursor)) => {
                    signal_senders
                        .remove(&agent_id)
                        .expect("entry outlives its task");

                    if let Some(cursor) = cursor {
                        idle_cursors.insert(agent_id, cursor);
                    }
                }
                Either::Right(wake @ (Wake::Reconcile(agent_id) | Wake::Interrupt(agent_id))) => {
                    store_is_idle = false;

                    let signal = if matches!(wake, Wake::Interrupt(_)) {
                        Signal::Recheck
                    } else {
                        Signal::Check
                    };

                    match signal_senders.entry(agent_id) {
                        btree_map::Entry::Occupied(entry) => entry.get().send(signal),
                        btree_map::Entry::Vacant(entry) => {
                            let cursor = idle_cursors.remove(&agent_id);
                            let (task, sender) = self.build_reconcile_task(agent_id, cursor);
                            entry.insert(sender);
                            tasks.push(task);
                        }
                    }
                }
                Either::Right(Wake::Release(agent_id)) => {
                    store_is_idle = false;
                    idle_cursors.remove(&agent_id);

                    if let Some(sender) = signal_senders.get(&agent_id) {
                        sender.send(Signal::Stop);
                    }
                }
                Either::Right(Wake::Idle) => store_is_idle = true,
            }
        }
    }

    async fn handle_idle(&self, store_is_idle: bool) {
        if store_is_idle {
            self.idle_handler.on_idle().await;
        } else {
            future::pending::<()>().await;
        }
    }

    fn build_reconcile_task(
        &self,
        agent_id: AgentId,
        idle_cursor: Option<EventCursor>,
    ) -> (
        impl Future<Output = (AgentId, Option<EventCursor>)>,
        SignalSender,
    ) {
        let (sender, receiver) = crate::signal_channel();
        let task = self
            .reconcile(receiver, agent_id, idle_cursor)
            .map(move |cursor| (agent_id, cursor));
        (task, sender)
    }

    // === Reconciliation ===

    #[expect(
        clippy::too_many_lines,
        reason = "handles every reconcile action and task event in one loop"
    )]
    async fn reconcile(
        &self,
        mut receiver: SignalReceiver,
        agent_id: AgentId,
        idle_cursor: Option<EventCursor>,
    ) -> Option<EventCursor> {
        let mut state = ReconcileState::new(idle_cursor);
        let mut session = None;
        let mut tool_call_futures = FuturesUnordered::new();

        loop {
            let mut tool_outcomes = Vec::<Result<Outcome<ToolCallEnd>, ToolCallFailure>>::new();
            let mut received_check = false;

            let action = {
                let mut step = pin!(self.reconcile_step(agent_id, &state, &mut session));
                let mut abort = pin!(Fuse::terminated());

                loop {
                    let next_event = async {
                        let tool_result = tool_call_futures.next();
                        let signal = receiver.signal();

                        match future::select(tool_result, signal).await {
                            Either::Left((Some(tool_result), _)) => Either::Left(tool_result),
                            Either::Left((None, signal)) => Either::Right(signal.await),
                            Either::Right((signal, _)) => Either::Right(signal),
                        }
                    };

                    let step_or_abort = future::select(step.as_mut(), abort.as_mut());

                    let event = match future::select(step_or_abort, pin!(next_event)).await {
                        Either::Left((Either::Left((action, _)), _)) => break action,
                        Either::Left((Either::Right(((), _)), _)) => continue,
                        Either::Right((event, _)) => event,
                    };

                    match event {
                        Either::Left(Ok(Outcome::Obsolete)) | Either::Right(Signal::Recheck) => {
                            break ReconcileAction::Continue;
                        }
                        Either::Left(tool_outcome) => tool_outcomes.push(tool_outcome),
                        Either::Right(Signal::Check) => {
                            received_check = true;
                            abort.set(self.abort_interrupted_tool_calls(agent_id, &state).fuse());
                        }
                        Either::Right(Signal::Stop) => break ReconcileAction::Stop,
                    }
                }
            };

            if matches!(action, ReconcileAction::Stall) {
                session = None;
            }
            let step_is_stale = received_check || !tool_outcomes.is_empty();

            for tool_outcome in tool_outcomes {
                state.record_tool_outcome(tool_outcome);
            }

            match action {
                ReconcileAction::UpdateToolCalls {
                    cursor,
                    pending_tool_calls,
                    detached_tool_calls,
                    completed_tool_calls,
                } => {
                    for tool_call_id in completed_tool_calls {
                        state.tool_calls.remove(&tool_call_id);
                        state.tool_results.remove(&tool_call_id);
                    }

                    if state.tool_calls.is_empty() {
                        tool_call_futures.clear();
                    }

                    for tool_call in pending_tool_calls {
                        state
                            .tool_calls
                            .entry(tool_call.id.clone())
                            .or_insert_with(|| ToolCallTask::new(tool_call));
                    }

                    for tool_call_id in detached_tool_calls {
                        if let Some(task) = state.tool_calls.get_mut(&tool_call_id) {
                            task.call.is_async = true;
                        }
                    }

                    state.cursor = Some(cursor);
                }
                ReconcileAction::StartToolCalls {
                    stall_token,
                    tool_calls,
                } if !step_is_stale => {
                    for tool_call_id in tool_calls {
                        if let Some(task) = state.tool_calls.get_mut(&tool_call_id)
                            && let Some(registration) = task.registration.take()
                        {
                            task.stall_token = Some(stall_token);
                            task.stall = None;
                            tool_call_futures.push(self.execute_interruptible_tool_call(
                                agent_id,
                                task.call.clone(),
                                registration,
                            ));
                        }
                    }
                }
                ReconcileAction::StartToolCalls { .. } | ReconcileAction::Continue => {}
                ReconcileAction::Wait | ReconcileAction::Stall if step_is_stale => {}
                ReconcileAction::Wait if tool_call_futures.is_empty() => {
                    match receiver.take_signal() {
                        Some(Signal::Check | Signal::Recheck) => {}
                        Some(Signal::Stop) => return None,
                        None => return state.cursor.filter(|_| state.tool_calls.is_empty()),
                    }
                }
                ReconcileAction::Stall
                    if tool_call_futures.is_empty() && state.tool_results.is_empty() =>
                {
                    match receiver.take_signal() {
                        Some(Signal::Check | Signal::Recheck) => {}
                        Some(Signal::Stop) | None => return None,
                    }
                }
                ReconcileAction::Wait | ReconcileAction::Stall => {
                    match future::select(tool_call_futures.next(), receiver.signal()).await {
                        Either::Left((Some(tool_outcome), _)) => {
                            state.record_tool_outcome(tool_outcome);
                        }
                        Either::Left((None, signal)) => {
                            if signal.await == Signal::Stop {
                                return None;
                            }
                        }
                        Either::Right((Signal::Check | Signal::Recheck, _)) => {}
                        Either::Right((Signal::Stop, _)) => return None,
                    }
                }
                ReconcileAction::Stop => return None,
            }
        }
    }

    async fn reconcile_step(
        &self,
        agent_id: AgentId,
        state: &ReconcileState,
        session: &mut Option<D::Session>,
    ) -> ReconcileAction {
        let Some(agent) = self
            .retry(agent_id, async || {
                self.store
                    .agent_state(agent_id)
                    .await
                    .map_err(OperationError::LoadAgentState)
            })
            .await
        else {
            return ReconcileAction::Stop;
        };

        if let Some(latest_event) = agent.latest_event
            && state.has_unread_events(latest_event)
        {
            return self
                .reconcile_tool_calls(agent_id, state, latest_event)
                .await;
        }

        for task in state.interrupted_tool_calls(&agent) {
            task.abort_handle.abort();
        }

        if agent.interrupt_intent {
            *session = None;
            return self
                .reconcile_interrupt_intent(agent_id, state, &agent)
                .await;
        }

        if !state.tool_results.is_empty() {
            return self.reconcile_tool_results(agent_id, state).await;
        }

        if agent.is_stalled {
            return ReconcileAction::Stall;
        }

        if let Some(stall) = state
            .tool_calls
            .values()
            .find_map(|task| task.stall(&agent))
        {
            return self.stall(agent_id, &agent, stall).await;
        }

        let tool_calls = state.startable_tool_calls(&agent);

        if !tool_calls.is_empty() {
            return ReconcileAction::StartToolCalls {
                stall_token: agent.stall_token,
                tool_calls,
            };
        }

        if state.tool_calls.values().any(|task| !task.call.is_async) {
            return ReconcileAction::Wait;
        }

        let is_parked = agent.parked_at == agent.latest_event;

        if is_parked && !agent.has_pending_messages {
            return ReconcileAction::Wait;
        }

        let Some(latest_event) = agent.latest_event else {
            return self.reconcile_parked(agent_id, None).await;
        };

        self.reconcile_conversation(agent_id, &agent, state, latest_event, is_parked, session)
            .await
    }

    async fn reconcile_tool_calls(
        &self,
        agent_id: AgentId,
        state: &ReconcileState,
        latest_event: EventCursor,
    ) -> ReconcileAction {
        let mut events = pin!(self.events(agent_id, latest_event, state.cursor));
        let mut completed_tool_calls = BTreeSet::new();
        let mut detached_tool_calls = BTreeSet::new();
        let mut pending_tool_calls = Vec::new();
        let mut latest_compaction = None::<Compaction>;

        loop {
            let event = match events.try_next().await {
                Ok(Some(event)) => event,
                Ok(None) => break,
                Err(AgentNotFound) => return ReconcileAction::Stop,
            };

            if latest_compaction
                .as_ref()
                .is_some_and(|compaction| compaction.last_event >= event.cursor)
            {
                break;
            }

            match event.payload {
                EventPayload::Input(..) | EventPayload::TurnEnd(_) => {}
                EventPayload::ModelResponse(response) => {
                    for output in response.output {
                        if let ModelOutput::ToolCall(tool_call) = output
                            && !completed_tool_calls.contains(&tool_call.id)
                        {
                            pending_tool_calls.push(tool_call);
                        }
                    }
                }
                EventPayload::ToolCallDetached(call_id, _) => {
                    detached_tool_calls.insert(call_id);
                }
                EventPayload::ToolResult(tool_result) => {
                    completed_tool_calls.insert(tool_result.call_id);
                }
                EventPayload::Compaction(compaction) => {
                    if state.cursor.is_none() && latest_compaction.is_none() {
                        latest_compaction = Some(compaction);
                    }
                }
            }
        }

        if let Some(compaction) = latest_compaction {
            pending_tool_calls.extend(
                compaction
                    .pending_tool_calls
                    .into_iter()
                    .filter(|call| !completed_tool_calls.contains(&call.id)),
            );
        }

        for tool_call in &mut pending_tool_calls {
            tool_call.is_async |= detached_tool_calls.contains(&tool_call.id);
        }

        let detached_tool_calls = detached_tool_calls
            .into_iter()
            .filter(|id| state.tool_calls.contains_key(id))
            .collect();

        let completed_tool_calls = completed_tool_calls
            .into_iter()
            .filter(|id| state.tool_calls.contains_key(id))
            .collect();

        ReconcileAction::UpdateToolCalls {
            cursor: latest_event,
            pending_tool_calls,
            detached_tool_calls,
            completed_tool_calls,
        }
    }

    async fn reconcile_interrupt_intent(
        &self,
        agent_id: AgentId,
        state: &ReconcileState,
        agent: &AgentState,
    ) -> ReconcileAction {
        if agent.is_stalled {
            return ReconcileAction::Stall;
        }

        let mut tool_results = Vec::new();
        let mut is_ready = true;

        for task in state.interrupted_tool_calls(agent) {
            if let Some(stall) = task.stall(agent) {
                return self.stall(agent_id, agent, stall).await;
            }

            if task.registration.is_some() {
                return ReconcileAction::StartToolCalls {
                    stall_token: agent.stall_token,
                    tool_calls: state.startable_tool_calls(agent),
                };
            }

            match state.tool_results.get(&task.call.id) {
                Some(tool_result) => tool_results.push(tool_result),
                None => is_ready = false,
            }
        }

        if !is_ready {
            return ReconcileAction::Wait;
        }

        let tool_results = tool_results.into_iter().cloned().collect::<Vec<_>>();

        self.retry(agent_id, async || {
            let result = self
                .store
                .settle_interrupt(agent_id, agent.latest_event, &tool_results)
                .await;

            match result {
                Ok(()) => Ok(ReconcileAction::Continue),
                Err(error) if error.kind() == RuntimeStoreErrorKind::Conflict => {
                    Ok(ReconcileAction::Continue)
                }
                Err(error) => Err(OperationError::SettleInterrupt(error)),
            }
        })
        .await
    }

    async fn reconcile_tool_results(
        &self,
        agent_id: AgentId,
        state: &ReconcileState,
    ) -> ReconcileAction {
        future::join_all(state.tool_results.values().map(|tool_result| {
            self.retry(agent_id, async || {
                match self.store.append_tool_result(agent_id, tool_result).await {
                    Err(error) if error.kind() == RuntimeStoreErrorKind::Conflict => Ok(()),
                    result => result.map_err(|source| OperationError::AppendToolResult {
                        call_id: tool_result.call_id.clone(),
                        source,
                    }),
                }
            })
        }))
        .await;

        ReconcileAction::Continue
    }

    async fn reconcile_parked(
        &self,
        agent_id: AgentId,
        latest_event: Option<EventCursor>,
    ) -> ReconcileAction {
        self.retry(agent_id, async || {
            let result = self
                .store
                .consume_messages(agent_id, latest_event, true)
                .await;

            match result {
                Ok(true) => Ok(ReconcileAction::Continue),
                Ok(false) => Ok(ReconcileAction::Wait),
                Err(error) if error.kind() == RuntimeStoreErrorKind::Conflict => {
                    Ok(ReconcileAction::Continue)
                }
                Err(error) => Err(OperationError::ConsumeMessages(error)),
            }
        })
        .await
    }

    async fn reconcile_conversation(
        &self,
        agent_id: AgentId,
        agent: &AgentState,
        state: &ReconcileState,
        latest_event: EventCursor,
        is_parked: bool,
        session: &mut Option<D::Session>,
    ) -> ReconcileAction {
        let mut event_log = EventLog::new(self.events(agent_id, latest_event, None));

        if !is_parked {
            let turn_is_finished = match event_log.is_turn_finished().await {
                Ok(finished) => finished,
                Err(AgentNotFound) => return ReconcileAction::Stop,
            };

            if turn_is_finished {
                *session = None;
                self.retry(agent_id, async || {
                    match self.store.park(agent_id, Some(latest_event)).await {
                        Err(error) if error.kind() == RuntimeStoreErrorKind::Conflict => Ok(()),
                        result => result.map_err(OperationError::ParkAgent),
                    }
                })
                .await;

                return ReconcileAction::Continue;
            }
        }

        let result = retry_or_stall!(self, agent_id, async {
            let Outcome::Completed(mut agent_role) = self.agent_role(agent_id).await? else {
                return Ok(ReconcileAction::Stop);
            };

            agent_role.role.model =
                RoleInstance::new(&agent_role.role, &agent_role.agent.role.config)
                    .model()
                    .map_err(|source| OperationError::ApplyModelParameters {
                        role: agent_role.agent.role.name.clone(),
                        source,
                    })?;

            let model = if self.driver.handles(&agent_role.role.model) {
                None
            } else {
                *session = None;
                Some(self.model(&agent_role).await?)
            };
            let should_compact = if let Some(model) = &model {
                let threshold = agent_role
                    .role
                    .compaction
                    .as_ref()
                    .and_then(|compaction| compaction.threshold)
                    .unwrap_or(model.compaction_threshold);
                match event_log.last_token_count().await {
                    Ok(tokens) => tokens.is_some_and(|tokens| tokens >= threshold),
                    Err(AgentNotFound) => return Ok(ReconcileAction::Stop),
                }
            } else {
                false
            };

            if !should_compact {
                let result = self
                    .store
                    .consume_messages(agent_id, Some(latest_event), is_parked)
                    .await;

                match result {
                    Ok(true) => return Ok(ReconcileAction::Continue),
                    Ok(false) if is_parked => return Ok(ReconcileAction::Wait),
                    Ok(false) => {}
                    Err(error) if error.kind() == RuntimeStoreErrorKind::Conflict => {
                        return Ok(ReconcileAction::Continue);
                    }
                    Err(error) => return Err(OperationError::ConsumeMessages(error)),
                }
            }

            let Some(model) = model else {
                let Ok(history) = event_log.history().await else {
                    return Ok(ReconcileAction::Stop);
                };
                return self
                    .drive_turn(&agent_role, latest_event, history, session)
                    .await;
            };

            let Outcome::Completed(model_result) = self
                .run_model(
                    &agent_role,
                    latest_event,
                    model.context_window,
                    should_compact,
                    &mut event_log,
                )
                .await?
            else {
                return Ok(ReconcileAction::Stop);
            };

            self.append_model_result(&agent_role, latest_event, state, model_result)
                .await
        })
        .await;

        match result {
            Ok(action) => action,
            Err(stall) => self.stall(agent_id, agent, &stall).await,
        }
    }

    // === Tools ===

    async fn execute_interruptible_tool_call(
        &self,
        agent_id: AgentId,
        tool_call: ToolCall,
        registration: AbortRegistration,
    ) -> Result<Outcome<ToolCallEnd>, ToolCallFailure> {
        let call_id = tool_call.id.clone();
        let execution = Abortable::new(
            self.execute_tool_call(agent_id, tool_call.clone()),
            registration,
        );

        let result = match execution.await {
            Ok(result) => result,
            Err(Aborted) => self.interrupt_tool_call(agent_id, tool_call).await,
        };

        result.map_err(|stall| ToolCallFailure { call_id, stall })
    }

    async fn execute_tool_call(
        &self,
        agent_id: AgentId,
        tool_call: ToolCall,
    ) -> Result<Outcome<ToolCallEnd>, Stall> {
        retry_or_stall!(self, agent_id, async {
            let Outcome::Completed(agent_role) = self.agent_role(agent_id).await? else {
                return Ok(Outcome::Obsolete);
            };

            let context = agent_role.tool_context(&tool_call)?;

            let output = if let Some(context) = context {
                let Outcome::Completed(is_retry) =
                    self.prepare_tool_call(agent_id, &tool_call.id).await
                else {
                    return Ok(Outcome::Obsolete);
                };

                let mut events = pin!(self.tools.execute(&context, is_retry, &tool_call.input));
                let mut detached = false;

                loop {
                    match events.next().await {
                        Some(Ok(ToolEvent::Detached(output))) => {
                            if !detached {
                                self.detach_tool_call(agent_id, &tool_call.id, &output)
                                    .await;
                                detached = true;
                            }
                        }
                        Some(Ok(ToolEvent::Suspended(until))) => {
                            self.suspend_tool_call(agent_id, &tool_call.id, until).await;

                            return Ok(Outcome::Completed(ToolCallEnd::Unresolved(
                                tool_call.id.clone(),
                            )));
                        }
                        Some(Ok(ToolEvent::Output(output))) => break output,
                        Some(Err(source)) => {
                            return Err(OperationError::ExecuteTool {
                                tool: context.tool.clone(),
                                call_id: tool_call.id.clone(),
                                source,
                            });
                        }
                        None => {
                            return Err(OperationError::IncompleteToolOutput {
                                tool: context.tool.clone(),
                                call_id: tool_call.id.clone(),
                            });
                        }
                    }
                }
            } else {
                self.tools
                    .unknown_tool_output(agent_id, &tool_call)
                    .await
                    .map_err(|source| OperationError::ProduceUnknownToolOutput {
                        tool: tool_call.tool.clone(),
                        call_id: tool_call.id.clone(),
                        source,
                    })?
            };

            Ok(Outcome::Completed(ToolCallEnd::Result(ToolResult {
                call_id: tool_call.id.clone(),
                output,
            })))
        })
        .await
    }

    async fn interrupt_tool_call(
        &self,
        agent_id: AgentId,
        tool_call: ToolCall,
    ) -> Result<Outcome<ToolCallEnd>, Stall> {
        retry_or_stall!(self, agent_id, async {
            let Outcome::Completed(agent_role) = self.agent_role(agent_id).await? else {
                return Ok(Outcome::Obsolete);
            };

            let context = agent_role.tool_context(&tool_call)?;

            let output = if let Some(context) = context {
                let Outcome::Completed(_) = self.prepare_tool_call(agent_id, &tool_call.id).await
                else {
                    return Ok(Outcome::Obsolete);
                };

                self.tools
                    .interrupt(&context, &tool_call.input)
                    .await
                    .map_err(|source| OperationError::InterruptTool {
                        tool: context.tool.clone(),
                        call_id: tool_call.id.clone(),
                        source,
                    })?
            } else {
                self.tools
                    .unknown_tool_output(agent_id, &tool_call)
                    .await
                    .map_err(|source| OperationError::ProduceUnknownToolOutput {
                        tool: tool_call.tool.clone(),
                        call_id: tool_call.id.clone(),
                        source,
                    })?
            };

            Ok(Outcome::Completed(ToolCallEnd::Result(ToolResult {
                call_id: tool_call.id.clone(),
                output,
            })))
        })
        .await
    }

    async fn prepare_tool_call(&self, agent_id: AgentId, call_id: &ToolCallId) -> Outcome<bool> {
        self.retry(agent_id, async || {
            match self.store.prepare_tool_call(agent_id, call_id).await {
                Ok(preparation) => Ok(Outcome::Completed(preparation)),
                Err(error) if error.kind() == RuntimeStoreErrorKind::Conflict => {
                    Ok(Outcome::Obsolete)
                }
                Err(source) => Err(OperationError::PrepareToolCall {
                    call_id: call_id.clone(),
                    source,
                }),
            }
        })
        .await
    }

    async fn detach_tool_call(&self, agent_id: AgentId, call_id: &ToolCallId, output: &ToolOutput) {
        self.retry(agent_id, async || {
            match self.store.detach_tool_call(agent_id, call_id, output).await {
                Err(error) if error.kind() == RuntimeStoreErrorKind::Conflict => Ok(()),
                result => result.map_err(|source| OperationError::DetachToolCall {
                    call_id: call_id.clone(),
                    source,
                }),
            }
        })
        .await;
    }

    async fn suspend_tool_call(&self, agent_id: AgentId, call_id: &ToolCallId, until: Timestamp) {
        self.retry(agent_id, async || {
            match self.store.suspend_tool_call(agent_id, call_id, until).await {
                Err(error) if error.kind() == RuntimeStoreErrorKind::Conflict => Ok(()),
                result => result.map_err(|source| OperationError::SuspendToolCall {
                    call_id: call_id.clone(),
                    source,
                }),
            }
        })
        .await;
    }

    async fn abort_interrupted_tool_calls(&self, agent_id: AgentId, state: &ReconcileState) {
        let agent = self
            .retry(agent_id, async || {
                self.store
                    .agent_state(agent_id)
                    .await
                    .map_err(OperationError::LoadAgentState)
            })
            .await;

        if let Some(agent) = agent {
            for task in state.tool_calls.values() {
                if agent.tool_call_interrupt_intents.contains(&task.call.id) {
                    task.abort_handle.abort();
                }
            }
        }
    }

    // === Model ===

    async fn drive_turn(
        &self,
        role: &AgentRole,
        latest_event: EventCursor,
        history: &[Event],
        session: &mut Option<D::Session>,
    ) -> Result<ReconcileAction, OperationError<S::Error, R::Error, M::Error, T::Error>> {
        let context = self.model_context(role).await?;
        let step = self
            .driver
            .step(&context, history, session.take())
            .await
            .map_err(|source| OperationError::DriveTurn {
                model: context.model.name.clone(),
                source: Box::new(source),
            })?;
        let (response, next) = match step {
            TurnStep::Yield(response, next) => (response, Some(next)),
            TurnStep::Complete(response) if has_synchronous_calls(&response) => {
                return Err(OperationError::PrematureTurnEnd {
                    model: context.model.name,
                });
            }
            TurnStep::Complete(response) => (response, None),
        };
        let ends_turn = next.is_none();
        let commit = self
            .retry(context.agent_id, async || {
                match self
                    .store
                    .append_model_response(context.agent_id, latest_event, ends_turn, &response)
                    .await
                {
                    Ok(()) => Ok(Outcome::Completed(())),
                    Err(error) if error.kind() == RuntimeStoreErrorKind::Conflict => {
                        Ok(Outcome::Obsolete)
                    }
                    Err(source) => Err(OperationError::AppendModelResponse {
                        model: context.model.name.clone(),
                        source,
                    }),
                }
            })
            .await;
        if matches!(commit, Outcome::Completed(())) {
            *session = next;
        }
        Ok(ReconcileAction::Continue)
    }

    async fn run_model<L>(
        &self,
        agent_role: &AgentRole,
        latest_event: EventCursor,
        context_window: u32,
        should_compact: bool,
        event_log: &mut EventLog<L>,
    ) -> Result<Outcome<ModelResult>, OperationError<S::Error, R::Error, M::Error, T::Error>>
    where
        L: Stream<Item = Result<Event, AgentNotFound>>,
    {
        let compaction_instructions = agent_role
            .role
            .compaction
            .as_ref()
            .and_then(|compaction| compaction.instructions.as_deref());

        let model_context = self.model_context(agent_role).await?;

        let mut model_request =
            match ModelRequest::prepare(event_log, model_context, context_window, should_compact)
                .await
            {
                Ok(request) => request,
                Err(AgentNotFound) => return Ok(Outcome::Obsolete),
            };

        loop {
            let result = if model_request.should_compact() {
                self.compact_model_input(
                    agent_role.agent.id,
                    latest_event,
                    model_request.context(),
                    model_request.continuation(),
                    model_request.input(),
                    compaction_instructions,
                )
                .await
                .map(ModelResult::Compaction)
            } else {
                self.generate_model_response(
                    agent_role.agent.id,
                    latest_event,
                    model_request.context(),
                    model_request.continuation(),
                    model_request.input(),
                )
                .await
                .map(ModelResult::Response)
            };

            let error = match result {
                Ok(model_result) => return Ok(Outcome::Completed(model_result)),
                Err(error) => error,
            };

            let error_kind = match &error {
                OperationError::GenerateModelResponse { source, .. }
                | OperationError::CompactModelInput { source, .. } => source.kind(),
                _ => return Err(error),
            };

            match model_request.recover(error_kind).await {
                Ok(true) => {}
                Ok(false) => return Err(error),
                Err(AgentNotFound) => return Ok(Outcome::Obsolete),
            }
        }
    }

    async fn generate_model_response(
        &self,
        agent_id: AgentId,
        latest_event: EventCursor,
        context: &ModelContext,
        continuation: Option<&ModelContinuation>,
        input: &[ModelInput],
    ) -> Result<ModelResponse, OperationError<S::Error, R::Error, M::Error, T::Error>> {
        let mut stream = pin!(self.models.generate(context, continuation, input));
        let mut chunk_sequence = Some(0);

        while let Some(chunk) =
            stream
                .try_next()
                .await
                .map_err(|source| OperationError::GenerateModelResponse {
                    model: context.model.name.clone(),
                    source,
                })?
        {
            if let Some(sequence) = chunk_sequence {
                let result = self
                    .store
                    .publish_model_response_chunk(agent_id, latest_event, sequence, &chunk)
                    .await;

                match result {
                    Ok(()) => chunk_sequence = sequence.checked_add(1),
                    Err(error) => {
                        chunk_sequence = None;
                        self.error_handler
                            .handle_error(Self::error(
                                Some(agent_id),
                                OperationError::PublishModelResponseChunk {
                                    model: context.model.name.clone(),
                                    source: error,
                                },
                            ))
                            .await;
                    }
                }
            }

            if let ModelResponseChunk::ResponseEnd(response) = chunk {
                return Ok(response);
            }
        }

        Err(OperationError::IncompleteModelResponse {
            model: context.model.name.clone(),
            latest_event,
        })
    }

    async fn compact_model_input(
        &self,
        agent_id: AgentId,
        latest_event: EventCursor,
        context: &ModelContext,
        continuation: Option<&ModelContinuation>,
        input: &[ModelInput],
        instructions: Option<&str>,
    ) -> Result<ModelCompactionResponse, OperationError<S::Error, R::Error, M::Error, T::Error>>
    {
        if let Err(source) = self
            .store
            .publish_compaction_started(agent_id, latest_event)
            .await
        {
            self.error_handler
                .handle_error(Self::error(
                    Some(agent_id),
                    OperationError::PublishCompactionStarted {
                        model: context.model.name.clone(),
                        source,
                    },
                ))
                .await;
        }

        self.models
            .compact(context, continuation, input, instructions)
            .await
            .map_err(|source| OperationError::CompactModelInput {
                model: context.model.name.clone(),
                source,
            })
    }

    async fn append_model_result(
        &self,
        agent_role: &AgentRole,
        latest_event: EventCursor,
        state: &ReconcileState,
        model_result: ModelResult,
    ) -> Result<ReconcileAction, OperationError<S::Error, R::Error, M::Error, T::Error>> {
        let agent_id = agent_role.agent.id;

        let result = match model_result {
            ModelResult::Response(response) => {
                let ends_turn = !has_synchronous_calls(&response);

                self.store
                    .append_model_response(agent_id, latest_event, ends_turn, &response)
                    .await
                    .map_err(|source| OperationError::AppendModelResponse {
                        model: agent_role.role.model.name.clone(),
                        source,
                    })
            }
            ModelResult::Compaction(response) => {
                let compaction = Compaction {
                    last_event: latest_event,
                    input: response.input,
                    pending_tool_calls: state
                        .tool_calls
                        .values()
                        .map(|task| task.call.clone())
                        .collect(),
                    usage: response.usage,
                };

                self.store
                    .append_compaction(agent_id, latest_event, &compaction)
                    .await
                    .map_err(|source| OperationError::AppendCompaction {
                        model: agent_role.role.model.name.clone(),
                        source,
                    })
            }
        };

        match result {
            Ok(()) => Ok(ReconcileAction::Continue),
            Err(
                OperationError::AppendModelResponse { source, .. }
                | OperationError::AppendCompaction { source, .. },
            ) if source.kind() == RuntimeStoreErrorKind::Conflict => Ok(ReconcileAction::Continue),
            Err(error) => Err(error),
        }
    }

    // === Configuration ===

    async fn agent_role(
        &self,
        agent_id: AgentId,
    ) -> Result<Outcome<AgentRole>, OperationError<S::Error, R::Error, M::Error, T::Error>> {
        let Some(agent) = self
            .store
            .agent(agent_id)
            .await
            .map_err(OperationError::LoadAgent)?
        else {
            return Ok(Outcome::Obsolete);
        };

        let mut role = self
            .roles
            .get(&agent.role.name)
            .await
            .map_err(|source| OperationError::LoadRole {
                role: agent.role.name.clone(),
                source,
            })?
            .ok_or_else(|| OperationError::RoleNotFound {
                role: agent.role.name.clone(),
            })?;

        role.extensions = RoleInstance::new(&role, &agent.role.config)
            .extensions()
            .map_err(|source| OperationError::ApplyExtensionParameters {
                role: agent.role.name.clone(),
                source,
            })?;

        Ok(Outcome::Completed(AgentRole { agent, role }))
    }

    async fn model(
        &self,
        agent_role: &AgentRole,
    ) -> Result<Model, OperationError<S::Error, R::Error, M::Error, T::Error>> {
        self.models
            .get(&agent_role.role.model.name)
            .await
            .map_err(|source| OperationError::LoadModel {
                model: agent_role.role.model.name.clone(),
                source,
            })?
            .ok_or_else(|| OperationError::ModelNotFound {
                role: agent_role.agent.role.name.clone(),
                model: agent_role.role.model.name.clone(),
            })
    }

    async fn model_context(
        &self,
        agent_role: &AgentRole,
    ) -> Result<ModelContext, OperationError<S::Error, R::Error, M::Error, T::Error>> {
        let role_tools = agent_role
            .role
            .tools
            .iter()
            .filter(|(_, tool)| !tool.is_hidden);
        let role_toolkits = agent_role
            .role
            .toolkits
            .iter()
            .filter(|(_, toolkit)| !toolkit.is_hidden);
        let tools = role_tools
            .clone()
            .map(|(_, tool)| tool.tool.name.clone())
            .collect::<Vec<_>>();
        let toolkits = role_toolkits
            .clone()
            .map(|(_, toolkit)| toolkit.toolkit.name.clone())
            .collect::<Vec<_>>();
        let (tools, toolkits) = if tools.is_empty() && toolkits.is_empty() {
            (Vec::new(), Vec::new())
        } else {
            self.tools.load(&tools, &toolkits).await.map_err(|source| {
                OperationError::LoadTools {
                    role: agent_role.agent.role.name.clone(),
                    source,
                }
            })?
        };
        let model_tool = |key, tool: &Tool| ModelTool {
            key,
            description: tool.description.clone(),
            is_async: tool.is_async,
            input_schema: tool.input_schema.clone(),
        };
        let mut model_tools = Vec::new();

        for (alias, role_tool) in role_tools {
            let tool = tools
                .iter()
                .find(|tool| tool.name == role_tool.tool.name)
                .ok_or_else(|| OperationError::ToolNotFound {
                    role: agent_role.agent.role.name.clone(),
                    alias: alias.clone(),
                    tool: role_tool.tool.name.clone(),
                })?;

            model_tools.push(model_tool(ToolKey::Tool(alias.clone()), tool));
        }

        for (alias, role_toolkit) in role_toolkits {
            let toolkit = toolkits
                .iter()
                .find(|toolkit| toolkit.name == role_toolkit.toolkit.name)
                .ok_or_else(|| OperationError::ToolkitNotFound {
                    role: agent_role.agent.role.name.clone(),
                    alias: alias.clone(),
                    toolkit: role_toolkit.toolkit.name.clone(),
                })?;

            for (tool_alias, tool) in &toolkit.tools {
                model_tools.push(model_tool(
                    ToolKey::Toolkit(alias.clone(), tool_alias.clone()),
                    tool,
                ));
            }
        }

        Ok(ModelContext {
            model: agent_role.role.model.clone(),
            agent_id: agent_role.agent.id,
            system_prompt: agent_role.role.system_prompt.clone(),
            tools: model_tools,
            role_extensions: agent_role.role.extensions.clone(),
        })
    }

    // === Utilities ===

    #[expect(
        clippy::type_complexity,
        reason = "a type alias would be less clear and still need to preserve the generics"
    )]
    const fn error(
        agent_id: Option<AgentId>,
        source: OperationError<S::Error, R::Error, M::Error, T::Error>,
    ) -> RuntimeError<OperationError<S::Error, R::Error, M::Error, T::Error>> {
        RuntimeError::new(agent_id, source)
    }

    async fn stall(&self, agent_id: AgentId, agent: &AgentState, stall: &Stall) -> ReconcileAction {
        self.retry(agent_id, async || {
            let result = self
                .store
                .stall(
                    agent_id,
                    agent.latest_event,
                    agent.stall_token,
                    &stall.reason,
                    stall.until,
                )
                .await;

            match result {
                Ok(()) => Ok(ReconcileAction::Stall),
                Err(error) if error.kind() == RuntimeStoreErrorKind::Conflict => {
                    Ok(ReconcileAction::Continue)
                }
                Err(error) => Err(OperationError::StallAgent(error)),
            }
        })
        .await
    }

    async fn retry<U, A>(&self, agent_id: AgentId, mut attempt: impl FnMut() -> A) -> U
    where
        A: Future<Output = Result<U, OperationError<S::Error, R::Error, M::Error, T::Error>>>,
    {
        retry!(self, agent_id, attempt()).await
    }

    fn wakes(&self) -> impl Stream<Item = Wake> {
        struct State<S, H> {
            stream: Pin<Box<S>>,
            backoff: Backoff<H>,
            store_is_idle: bool,
        }

        let state = State {
            stream: Box::pin(self.store.wakes()),
            backoff: Backoff::new(&self.error_handler),
            store_is_idle: false,
        };

        stream::unfold(state, async |mut state| {
            loop {
                let result = state
                    .stream
                    .try_next()
                    .await
                    .map_err(|source| Self::error(None, OperationError::ReadWakes(source)));

                state.backoff.handle_result(&result).await;

                match result {
                    Ok(Some(Wake::Idle)) => {
                        if !state.store_is_idle {
                            state.store_is_idle = true;
                            return Some((Wake::Idle, state));
                        }
                    }
                    Ok(Some(wake)) => {
                        state.store_is_idle = false;
                        return Some((wake, state));
                    }
                    Ok(None) => return None,
                    Err(_) => state.stream = Box::pin(self.store.wakes()),
                }
            }
        })
    }

    fn events(
        &self,
        agent_id: AgentId,
        from: EventCursor,
        until: Option<EventCursor>,
    ) -> impl Stream<Item = Result<Event, AgentNotFound>> {
        struct State<S, H> {
            stream: Pin<Box<S>>,
            backoff: Backoff<H>,
            last_event: Option<EventCursor>,
        }

        let state = State {
            stream: Box::pin(self.store.events(agent_id, from, until)),
            backoff: Backoff::new(&self.error_handler),
            last_event: None,
        };

        stream::try_unfold(state, move |mut state| async move {
            loop {
                let result = match state.stream.try_next().await {
                    Ok(Some(event)) if Some(event.cursor) == state.last_event => continue,
                    Err(error) if error.kind() == RuntimeStoreErrorKind::Conflict => {
                        return Err(AgentNotFound);
                    }
                    result => result,
                }
                .map_err(|source| {
                    Self::error(
                        Some(agent_id),
                        OperationError::ReadEvents {
                            cursor: state.last_event.unwrap_or(from),
                            source,
                        },
                    )
                });

                state.backoff.handle_result(&result).await;

                match result {
                    Ok(Some(event)) => {
                        state.last_event = Some(event.cursor);
                        return Ok(Some((event, state)));
                    }
                    Ok(None) => return Ok(None),
                    Err(_) => {
                        state.stream = Box::pin(self.store.events(
                            agent_id,
                            state.last_event.unwrap_or(from),
                            until,
                        ));
                    }
                }
            }
        })
    }
}

impl ReconcileState {
    const fn new(idle_cursor: Option<EventCursor>) -> Self {
        Self {
            cursor: idle_cursor,
            tool_calls: BTreeMap::new(),
            tool_results: BTreeMap::new(),
        }
    }

    fn has_unread_events(&self, cursor: EventCursor) -> bool {
        self.cursor.is_none_or(|c| c < cursor)
    }

    fn interrupted_tool_calls<'a>(
        &'a self,
        agent: &'a AgentState,
    ) -> impl Iterator<Item = &'a ToolCallTask> {
        self.tool_calls
            .values()
            .filter(|task| task.is_interrupted(agent))
    }

    fn startable_tool_calls(&self, agent: &AgentState) -> Vec<ToolCallId> {
        self.tool_calls
            .values()
            .filter(|task| {
                task.registration.is_some()
                    && (!agent.suspended_tool_calls.contains(&task.call.id)
                        || task.is_interrupted(agent))
            })
            .map(|task| task.call.id.clone())
            .collect()
    }

    fn record_tool_outcome(&mut self, tool_outcome: Result<Outcome<ToolCallEnd>, ToolCallFailure>) {
        match tool_outcome {
            Ok(Outcome::Completed(ToolCallEnd::Result(result)))
                if self.tool_calls.contains_key(&result.call_id) =>
            {
                self.tool_results
                    .entry(result.call_id.clone())
                    .or_insert(result);
            }
            Ok(Outcome::Completed(ToolCallEnd::Unresolved(call_id))) => {
                if let Some(task) = self.tool_calls.get_mut(&call_id) {
                    task.reset();
                }
            }
            Err(failure) => {
                if let Some(task) = self.tool_calls.get_mut(&failure.call_id) {
                    task.reset();
                    task.stall = Some(failure.stall);
                }
            }
            Ok(Outcome::Completed(ToolCallEnd::Result(_)) | Outcome::Obsolete) => {}
        }
    }
}

impl ToolCallTask {
    fn new(call: ToolCall) -> Self {
        let (abort_handle, registration) = AbortHandle::new_pair();

        Self {
            call,
            abort_handle,
            registration: Some(registration),
            stall_token: None,
            stall: None,
        }
    }

    fn reset(&mut self) {
        let (abort_handle, registration) = AbortHandle::new_pair();
        self.abort_handle = abort_handle;
        self.registration = Some(registration);
    }

    fn is_interrupted(&self, agent: &AgentState) -> bool {
        agent.tool_call_interrupt_intents.contains(&self.call.id)
            || (agent.interrupt_intent && !self.call.is_async)
    }

    fn stall(&self, agent: &AgentState) -> Option<&Stall> {
        self.stall
            .as_ref()
            .filter(|_| self.stall_token == Some(agent.stall_token))
    }
}

impl AgentRole {
    fn tool_context<S, R, M, T>(
        &self,
        call: &ToolCall,
    ) -> Result<Option<ToolContext>, OperationError<S, R, M, T>> {
        let is_hidden = match &call.tool {
            ToolKey::Tool(alias) => self
                .role
                .tools
                .get(alias)
                .is_some_and(|tool| tool.is_hidden),
            ToolKey::Toolkit(toolkit, _) => self
                .role
                .toolkits
                .get(toolkit)
                .is_some_and(|toolkit| toolkit.is_hidden),
        };
        if is_hidden {
            return Ok(None);
        }

        let role = RoleInstance::new(&self.role, &self.agent.role.config);
        let tool = match &call.tool {
            ToolKey::Tool(alias) => role
                .tool(alias)
                .map_err(|source| OperationError::ApplyToolParameters {
                    role: self.agent.role.name.clone(),
                    source,
                })?
                .map(ConfiguredTool::Tool),
            ToolKey::Toolkit(toolkit, alias) => role
                .toolkit(toolkit)
                .map_err(|source| OperationError::ApplyToolkitParameters {
                    role: self.agent.role.name.clone(),
                    source,
                })?
                .map(|toolkit| ConfiguredTool::Toolkit(toolkit, alias.clone())),
        };

        let Some(tool) = tool else {
            return Ok(None);
        };

        Ok(Some(ToolContext {
            tool,
            agent_id: self.agent.id,
            call_id: call.id.clone(),
            role_extensions: self.role.extensions.clone(),
        }))
    }
}

fn has_synchronous_calls(response: &ModelResponse) -> bool {
    response
        .output
        .iter()
        .any(|output| matches!(output, ModelOutput::ToolCall(call) if !call.is_async))
}

fn _assert_run_is_send<I, E, S, R, M, T>(
    idle_handler: I,
    error_handler: E,
    store: S,
    roles: R,
    models: M,
    tools: T,
) -> impl Future<Output = ()> + Send
where
    I: IdleHandler + Send + Sync,
    E: ErrorHandler + Send + Sync,
    S: RuntimeStore + Send + Sync,
    S::Error: Send,
    R: Roles + Send + Sync,
    R::Error: Send,
    M: Models + Send + Sync,
    M::Error: Send,
    T: Tools + Send + Sync,
    T::Error: Send,
{
    run(idle_handler, error_handler, store, roles, models, tools)
}
