use super::*;
use fleet_core::{
    Model, ModelCompactionResponse, ModelContext, ModelContinuation, ModelInput,
    ModelResponseChunk as Chunk, Models,
};
use fleet_simulator::ModelsSimulatorError;

#[test]
fn yields_resume_with_steering_before_queued_input() {
    let scheduler = Scheduler::new(0);
    scheduler.disable_faults();
    scheduler.disable_suspensions();
    let mut simulator = Simulator::new(&scheduler, 5);
    let partition = simulator.store.add_partition();
    let agent = agent(simulator.roles.role_names()[0].clone());
    let (tools, _) = scheduler
        .run(simulator.tools.load(&simulator.tools.tool_names(), &[]))
        .unwrap();
    let monitor = tools.iter().find(|tool| tool.is_async).unwrap();
    add_tools(&mut simulator, &agent, [("monitor", &monitor.name)]);
    let hooks = Hooks::new(&simulator, |_, _| false).suspending("a", [100]);
    scheduler
        .run(
            simulator
                .store
                .create_agent("create", &agent, Some(&message(0, MessageMode::Queue))),
        )
        .unwrap();

    scheduler.run(fleet_core::run(
        &hooks,
        &hooks,
        simulator.store.partition(partition),
        &simulator.roles,
        Steps(&simulator),
        &hooks,
    ));

    let snapshot = simulator.store.snapshot().remove(&agent.id).unwrap();
    let events = snapshot
        .events
        .into_iter()
        .map(|event| event.payload)
        .collect::<Vec<_>>();
    assert_matches!(events.as_slice(), [
        EventPayload::Input(..), EventPayload::ModelResponse(_),
        EventPayload::Input(steer, ..), EventPayload::ModelResponse(_),
        EventPayload::ModelResponse(_), EventPayload::TurnEnd(TurnEnd::Completed),
        EventPayload::Input(queue, ..), EventPayload::ModelResponse(_),
        EventPayload::TurnEnd(TurnEnd::Completed),
    ] if *steer == 2.into() && *queue == 1.into());
    assert_eq!(
        snapshot.unresolved_tool_calls[&"a".into()].suspension,
        Some(ToolCallSuspension::Until(100.into()))
    );
}

struct Steps<'a>(&'a Simulator<'a>);

fn step(token: &str, output: ModelOutput) -> ModelResponse {
    ModelResponse {
        output: vec![output],
        usage: ModelUsage {
            input: 1,
            output: 1,
            context: 2,
            cache_read: 0,
            cache_write: 0,
        },
        provenance: ModelProvenance {
            provider_id: "provider".into(),
            model_id: "model".into(),
        },
        continuation_token: Some(token.into()),
    }
}

impl Models for Steps<'_> {
    type Error = ModelsSimulatorError;

    fn get(
        &self,
        name: &ModelName,
    ) -> impl Future<Output = Result<Option<Model>, Self::Error>> + Send {
        self.0.models.get(name)
    }

    fn generate(
        &self,
        _: &ModelContext,
        continuation: Option<&ModelContinuation>,
        input: &[ModelInput],
    ) -> impl Stream<Item = Result<Chunk, Self::Error>> + Send {
        stream::once(async move {
            Ok(match continuation.map(|c| c.token.as_str()) {
                None => {
                    for (key, id, mode) in [
                        ("queue", 1, MessageMode::Queue),
                        ("steer", 2, MessageMode::Steer),
                    ] {
                        self.0
                            .store
                            .send_message(key, 0.into(), &message(id, mode))
                            .await
                            .expect("message is sent");
                    }
                    Chunk::Yield(step("draft", ModelOutput::Text("Draft".into())))
                }
                Some("draft") => {
                    assert_matches!(input, [ModelInput::User(..)]);
                    Chunk::Yield(step("monitor", tool_call("a", "monitor", true)))
                }
                Some("monitor") => {
                    assert!(input.is_empty());
                    Chunk::ResponseEnd(step("answer", ModelOutput::Text("Answer".into())))
                }
                Some("answer") => {
                    assert_matches!(input, [ModelInput::User(..)]);
                    Chunk::ResponseEnd(step("next", ModelOutput::Text("Next".into())))
                }
                _ => unreachable!(),
            })
        })
    }

    fn compact(
        &self,
        context: &ModelContext,
        continuation: Option<&ModelContinuation>,
        input: &[ModelInput],
        instructions: Option<&str>,
    ) -> impl Future<Output = Result<ModelCompactionResponse, Self::Error>> + Send {
        self.0
            .models
            .compact(context, continuation, input, instructions)
    }
}
