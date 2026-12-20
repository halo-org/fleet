use super::*;
use fleet_core::{
    EventPayload::{
        Input, ModelResponse as Response, ToolCallDetached, ToolResult, TurnEnd as End,
    },
    Model, ModelCompactionResponse, ModelContext, ModelContinuation, ModelInput,
    ModelResponseChunk::{self, ContinueTurn, ResponseEnd},
    Models, ModelsErrorKind,
    TurnEnd::{Completed, Interrupted},
};
use fleet_simulator::AgentSnapshot;
use futures_util::FutureExt as _;

#[test]
fn identical_async_batches_can_finish_or_continue_before_the_queue() {
    for more in [false, true] {
        let scheduler = Scheduler::new(0);
        let (sim, partition) = setup(&scheduler);
        let hooks = Hooks::new(&sim, |_, _| false).suspending("a", [100]);
        send(&scheduler, &sim, 1, MessageMode::Queue);
        let batch = response([background()]);
        let model = if more {
            Harness::new([ContinueTurn(batch), done(), done()])
        } else {
            Harness::new([ResponseEnd(batch), done()])
        };

        scheduler.run(model.run(&hooks, partition));

        let state = snapshot(&sim);
        assert_eq!(
            state.unresolved_tool_calls[&"a".into()].suspended_until,
            Some(100.into())
        );
        assert_eq!(state.pending_messages, []);
        assert!(is_parked(&sim, &state.agent));
        if more {
            assert_matches!(
                events(&sim).as_slice(),
                [
                    Input(..),
                    Response(_),
                    Response(_),
                    End(Completed),
                    Input(..),
                    Response(_),
                    End(Completed)
                ]
            );
            assert_matches!(
                model.input(1).as_slice(),
                [ModelInput::User(..), ModelInput::Assistant(..)]
            );
        } else {
            assert_matches!(
                events(&sim).as_slice(),
                [
                    Input(..),
                    Response(_),
                    End(Completed),
                    Input(..),
                    Response(_),
                    End(Completed)
                ]
            );
            assert_matches!(
                model.input(1).as_slice(),
                [
                    ModelInput::User(..),
                    ModelInput::Assistant(..),
                    ModelInput::User(..)
                ]
            );
        }

        sim.store.wake_tool_calls(100.into());
        let late = Harness::new([done()]);
        scheduler.run(late.run(&hooks, partition));
        assert_matches!(
            late.input(0).last(),
            Some(ModelInput::ToolResult(r)) if r.call_id == "a".into()
        );
        assert_eq!(hooks.executions("a"), [false, false]);
    }
}

#[test]
fn steering_during_generation_can_land_in_the_same_turn() {
    for more in [false, true] {
        let scheduler = Scheduler::new(0);
        let (sim, partition) = setup(&scheduler);
        let hooks = Hooks::new(&sim, |_, _| false).suspending("a", [100]);
        send(&scheduler, &sim, 1, MessageMode::Queue);
        let batch = response([background()]);
        let terminal = if more { ContinueTurn } else { ResponseEnd };
        let mut model = Harness::new([terminal(batch), done(), done()]);
        let steer = |input: &[ModelInput]| {
            if input.len() == 1 {
                sim.store
                    .send_message("steer", 0.into(), &message(2, MessageMode::Steer))
                    .now_or_never()
                    .unwrap()
                    .unwrap();
            } else {
                assert!(!snapshot(&sim).unresolved_tool_calls[&"a".into()].has_been_prepared);
            }
        };
        model.on_generate = &steer;

        scheduler.run(model.run(&hooks, partition));

        let log = events(&sim);
        let index = if more { 2 } else { 3 };
        if !more {
            assert_eq!(log[2], End(Completed));
        }
        assert_matches!(&log[index], Input(id, ..) if *id == 2.into());
        assert_matches!(
            &log[index..],
            [Input(..), Response(_), End(Completed), Input(id, ..), Response(_), End(Completed)]
                if *id == 1.into()
        );
    }
}

#[test]
fn another_generation_needs_neither_a_tool_nor_a_token() {
    let scheduler = Scheduler::new(0);
    let (sim, partition) = setup(&scheduler);
    let hooks = Hooks::new(&sim, |_, _| false);
    let progress = response([ModelOutput::Text("partial".into())]);
    let mut final_answer = response([ModelOutput::Text("done".into())]);
    final_answer.continuation_token = Some("cached prefix".into());
    let model = Harness::new([
        ContinueTurn(progress.clone()),
        ResponseEnd(final_answer.clone()),
    ]);

    scheduler.run(model.run(&hooks, partition));

    assert_eq!(
        &events(&sim)[1..],
        [Response(progress), Response(final_answer), End(Completed)]
    );
}

#[test]
fn mixed_batch_blocks_even_steering_until_the_sync_call_resumes() {
    for terminal in [ResponseEnd, ContinueTurn] {
        let scheduler = Scheduler::new(0);
        let (sim, partition) = setup(&scheduler);
        let hooks = Hooks::new(&sim, |_, _| false)
            .suspending("a", [200])
            .suspending("s", [100]);
        let model = Harness::new([terminal(response([background(), blocking()]))]);
        scheduler.run(model.run(&hooks, partition));
        send(&scheduler, &sim, 1, MessageMode::Queue);
        send(&scheduler, &sim, 2, MessageMode::Steer);
        scheduler.run(model.run(&hooks, partition));
        assert_matches!(events(&sim).as_slice(), [Input(..), Response(_)]);
        assert_eq!(snapshot(&sim).pending_messages.len(), 2);

        sim.store.wake_tool_calls(100.into());
        let resumed = Harness::new([done(), done()]);
        scheduler.run(resumed.run(&hooks, partition));

        let log = events(&sim);
        assert_matches!(&log[2], ToolResult(r) if r.call_id == "s".into());
        assert_matches!(&log[3], Input(id, ..) if *id == 2.into());
        assert_matches!(
            &log[4..],
            [Response(_), End(Completed), Input(id, ..), Response(_), End(Completed)]
                if *id == 1.into()
        );
        assert_matches!(
            resumed.input(0).as_slice(),
            [.., ModelInput::ToolResult(_), ModelInput::User(..)]
        );
        assert_eq!(hooks.executions("s"), [false, false]);
        assert_eq!(hooks.executions("a"), [false]);
    }
}

#[test]
fn detach_releases_generation_but_is_not_the_result() {
    for terminal in [ResponseEnd, ContinueTurn] {
        let scheduler = Scheduler::new(0);
        let (sim, partition) = setup(&scheduler);
        let hooks = Hooks::new(&sim, |_, _| false)
            .detaching(["s"])
            .suspending("s", [100]);
        let model = Harness::new([terminal(response([blocking()])), done(), done()]);
        scheduler.run(model.run(&hooks, partition));
        assert_matches!(
            events(&sim).as_slice(),
            [
                Input(..),
                Response(_),
                ToolCallDetached(..),
                Response(_),
                End(Completed)
            ]
        );
        assert_matches!(
            model.input(1).last(),
            Some(ModelInput::ToolCallDetached(r)) if r.output == text("Detached")
        );

        sim.store.wake_tool_calls(100.into());
        scheduler.run(model.run(&hooks, partition));
        assert_matches!(
            model.input(2).as_slice(),
            [.., ModelInput::ToolCallDetached(d), _, ModelInput::ToolResult(r)]
                if d.call_id == r.call_id
        );
        assert_eq!(hooks.executions("s"), [false, false]);
    }
}

#[test]
fn restart_loses_the_session_not_the_request_to_continue() {
    let scheduler = Scheduler::new(0);
    let (sim, partition) = setup(&scheduler);
    let hooks = Hooks::new(&sim, |_, _| false).suspending("a", [100]);
    let mut batch = response([background()]);
    batch.continuation_token = Some("live".into());
    let first = Harness::new([ContinueTurn(batch.clone())]);
    assert!(first.run(&hooks, partition).now_or_never().is_none());
    assert_eq!(first.input(1), []);
    assert_eq!(events(&sim)[1], Response(batch.clone()));
    assert_eq!(
        snapshot(&sim).unresolved_tool_calls[&"a".into()].suspended_until,
        Some(100.into())
    );

    sim.store.remove_partition(partition);
    let cold = Harness::new([done()]);
    scheduler.run(cold.run(&hooks, sim.store.add_partition()));

    assert_eq!(cold.input(0), []);
    assert_eq!(
        cold.input(1),
        [
            ModelInput::User(
                MessageOrigin::Client,
                message(0, MessageMode::Queue).content
            ),
            ModelInput::Assistant(batch.provenance, batch.output)
        ]
    );
    assert_matches!(
        events(&sim).as_slice(),
        [Input(..), Response(_), Response(_), End(Completed)]
    );
    assert_eq!(hooks.executions("a"), [false]);
}

#[test]
fn interrupt_aborts_a_pending_generation_with_or_without_background_work() {
    for include_async in [false, true] {
        let scheduler = Scheduler::new(0);
        let (sim, partition) = setup(&scheduler);
        let hooks = Hooks::new(&sim, |_, _| false).suspending("a", [100]);
        let model = Harness::new([ContinueTurn(response([background()]))]);
        let mut runtime = pin!(model.run(&hooks, partition));
        assert!(runtime.as_mut().now_or_never().is_none());
        assert_eq!(model.input(1).len(), 2);

        scheduler
            .run(
                sim.store
                    .interrupt_agent("stop", 0.into(), include_async, None),
            )
            .unwrap();
        scheduler.run(runtime);

        if include_async {
            assert_matches!(
                events(&sim).as_slice(),
                [Input(..), Response(_), ToolResult(_), End(Interrupted)]
            );
            assert_eq!(hooks.interruptions("a"), 1);
            assert!(snapshot(&sim).unresolved_tool_calls.is_empty());
        } else {
            assert_matches!(
                events(&sim).as_slice(),
                [Input(..), Response(_), End(Interrupted)]
            );
            assert_eq!(hooks.interruptions("a"), 0);
            assert!(
                snapshot(&sim)
                    .unresolved_tool_calls
                    .contains_key(&"a".into())
            );
        }
    }
}

#[test]
fn eviction_cannot_distinguish_steering_from_a_new_turn_after_interrupt() {
    let run = |mode| {
        let scheduler = Scheduler::new(0);
        let (sim, partition) = setup(&scheduler);
        let hooks = Hooks::new(&sim, |_, _| false).suspending("s", [100]);
        let mut batch = response([blocking()]);
        batch.continuation_token = Some("live".into());
        let first = Harness::new([ResponseEnd(batch)]);
        scheduler.run(first.run(&hooks, partition));
        assert_matches!(events(&sim).as_slice(), [Input(..), Response(_)]);

        send(&scheduler, &sim, 1, mode);
        match mode {
            MessageMode::Steer => scheduler.run(sim.store.interrupt_tool_calls(
                "stop",
                0.into(),
                &["s".into()],
            )),
            MessageMode::Queue => {
                scheduler.run(sim.store.interrupt_agent("stop", 0.into(), false, None))
            }
        }
        .unwrap();
        let cold = Harness::new([done()]);
        scheduler.run(cold.run(&hooks, partition));

        let interrupted = events(&sim).contains(&End(Interrupted));
        assert_eq!(interrupted, mode == MessageMode::Queue);
        assert_matches!(
            cold.input(0).as_slice(),
            [ModelInput::ToolResult(_), ModelInput::User(..)]
        );
        assert_eq!(hooks.interruptions("s"), 1);
        (cold.input(0), cold.input(1))
    };

    assert_eq!(run(MessageMode::Steer), run(MessageMode::Queue));
}

#[test]
fn steering_cannot_preempt_generation_or_force_a_result_commit() {
    let scheduler = Scheduler::new(0);
    let (sim, partition) = setup(&scheduler);
    let hooks = Hooks::new(&sim, |_, _| false);
    let model = Harness::new([ContinueTurn(response([background()]))]);
    let mut runtime = pin!(model.run(&hooks, partition));
    assert!(runtime.as_mut().now_or_never().is_none());
    assert!(hooks.is_completed("a"));

    send(&scheduler, &sim, 1, MessageMode::Steer);
    assert!(runtime.as_mut().now_or_never().is_none());
    assert_eq!(snapshot(&sim).pending_messages.len(), 1);
    assert_matches!(events(&sim).as_slice(), [Input(..), Response(_)]);
}

fn setup(scheduler: &Scheduler) -> (Simulator<'_>, PartitionId) {
    scheduler.disable_faults();
    scheduler.disable_suspensions();
    let mut sim = Simulator::new(scheduler, 5);
    let partition = sim.store.add_partition();
    let agent = agent(sim.roles.role_names()[0].clone());
    let (tools, _) = scheduler
        .run(sim.tools.load(&sim.tools.tool_names(), &[]))
        .unwrap();
    let sync = tools.iter().find(|tool| !tool.is_async).unwrap();
    let background = tools.iter().find(|tool| tool.is_async).unwrap();
    add_tools(
        &mut sim,
        &agent,
        [("sync", &sync.name), ("async", &background.name)],
    );
    scheduler
        .run(
            sim.store
                .create_agent("create", &agent, Some(&message(0, MessageMode::Queue))),
        )
        .unwrap();
    (sim, partition)
}

fn send(scheduler: &Scheduler, sim: &Simulator<'_>, id: u128, mode: MessageMode) {
    scheduler
        .run(
            sim.store
                .send_message(&id.to_string(), 0.into(), &message(id, mode)),
        )
        .unwrap();
}

fn snapshot(sim: &Simulator<'_>) -> AgentSnapshot {
    sim.store.snapshot().remove(&0.into()).unwrap()
}

fn events(sim: &Simulator<'_>) -> Vec<EventPayload> {
    snapshot(sim)
        .events
        .into_iter()
        .map(|e| e.payload)
        .collect()
}

fn background() -> ModelOutput {
    tool_call("a", "async", true)
}

fn blocking() -> ModelOutput {
    tool_call("s", "sync", false)
}

fn response(output: impl IntoIterator<Item = ModelOutput>) -> ModelResponse {
    ModelResponse {
        output: output.into_iter().collect(),
        provenance: ModelProvenance {
            provider_id: "test".into(),
            model_id: "loop".into(),
        },
        usage: ModelUsage {
            input: 0,
            output: 0,
            cache_read: 0,
            cache_write: 0,
            context: 0,
        },
        continuation_token: None,
    }
}

fn done() -> ModelResponseChunk {
    ResponseEnd(response([ModelOutput::Text("done".into())]))
}

/// One live session. Dropping the adapter evicts it. With no more replies, generation blocks.
struct Harness<'a> {
    on_generate: &'a (dyn Fn(&[ModelInput]) + Sync),
    replies: Mutex<std::vec::IntoIter<ModelResponseChunk>>,
    inputs: Mutex<Vec<Vec<ModelInput>>>,
    session: Mutex<Option<ModelContinuation>>,
}

impl Harness<'_> {
    fn new(replies: impl Into<Vec<ModelResponseChunk>>) -> Self {
        Self {
            on_generate: &|_| {},
            replies: Mutex::new(replies.into().into_iter()),
            inputs: Mutex::default(),
            session: Mutex::default(),
        }
    }

    fn run(
        &self,
        hooks: &Hooks<'_, '_, impl Fn(Hold<'_>, &Log) -> bool + Sync>,
        partition: PartitionId,
    ) -> impl Future<Output = ()> {
        let sim = hooks.simulator;
        fleet_core::run(
            hooks,
            hooks,
            sim.store.partition(partition),
            &sim.roles,
            self,
            hooks,
        )
    }

    fn input(&self, index: usize) -> Vec<ModelInput> {
        self.inputs.lock().unwrap()[index].clone()
    }
}

#[derive(Debug)]
struct Expired;

impl core::fmt::Display for Expired {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("session evicted")
    }
}

impl core::error::Error for Expired {}

impl fleet_core::Error<ModelsErrorKind> for Expired {
    fn kind(&self) -> ModelsErrorKind {
        ModelsErrorKind::InvalidContinuation
    }
}

impl Models for Harness<'_> {
    type Error = Expired;

    fn get(&self, name: &ModelName) -> impl Future<Output = Result<Option<Model>, Expired>> + Send {
        future::ready(Ok(Some(Model {
            name: name.clone(),
            context_window: u32::MAX,
            compaction_threshold: u32::MAX,
            extensions: JsonObject::new(),
        })))
    }

    fn generate(
        &self,
        context: &ModelContext,
        continuation: Option<&ModelContinuation>,
        input: &[ModelInput],
    ) -> impl Stream<Item = Result<ModelResponseChunk, Expired>> + Send {
        stream::once(async move {
            (self.on_generate)(input);
            self.inputs.lock().unwrap().push(input.to_vec());
            if continuation.is_some()
                && continuation != self.session.lock().unwrap().take().as_ref()
            {
                return Err(Expired);
            }
            let next = self.replies.lock().unwrap().next();
            let Some(reply) = next else {
                return future::pending().await;
            };
            let (ResponseEnd(response) | ContinueTurn(response)) = &reply else {
                unreachable!()
            };
            for output in &response.output {
                if let ModelOutput::ToolCall(call) = output {
                    let tool = context.tools.iter().find(|t| t.key == call.tool).unwrap();
                    assert_eq!(tool.is_async, call.is_async);
                }
            }
            *self.session.lock().unwrap() =
                response
                    .continuation_token
                    .as_ref()
                    .map(|token| ModelContinuation {
                        token: token.clone(),
                        provenance: response.provenance.clone(),
                    });
            Ok(reply)
        })
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "compaction is not exercised"
    )]
    async fn compact(
        &self,
        _: &ModelContext,
        _: Option<&ModelContinuation>,
        _: &[ModelInput],
        _: Option<&str>,
    ) -> Result<ModelCompactionResponse, Expired> {
        unreachable!("no compaction requested")
    }
}
