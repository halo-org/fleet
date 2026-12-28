//! Tests for the runtime with simulated providers.

use core::{assert_matches, future, pin::pin, task::Poll};
use fleet_core::{
    Agent, AgentId, ClientStore as _, ClientStoreErrorKind, Configured, ContentBlock, Error as _,
    ErrorHandler, EventPayload, IdleHandler, JsonObject, Message, MessageMode, MessageOrigin,
    Model, ModelName, ModelOutput, ModelProvenance, ModelResponse, ModelUsage, Recovery,
    RoleCompaction, RoleName, RoleParameter, RoleParameterTarget, RoleTool, RoleToolkit,
    RuntimeStore as _, StallReason, Timestamp, Tool, ToolCall, ToolCallId, ToolContext, ToolEvent,
    ToolKey, ToolName, ToolOutput, Toolkit, ToolkitName, Tools, TurnEnd,
};
use fleet_simulator::{PartitionId, Scheduler, Simulator, ToolCallSuspension, ToolsSimulatorError};
use futures_util::{Stream, StreamExt as _, future::join, stream};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Mutex,
};

fn agent(role: RoleName) -> Agent {
    Agent {
        id: 0.into(),
        role: Configured {
            name: role,
            config: JsonObject::new(),
        },
        extensions: JsonObject::new(),
    }
}

fn message(id: u128, mode: MessageMode) -> Message {
    Message {
        id: id.into(),
        origin: MessageOrigin::Client,
        mode,
        content: vec![ContentBlock::Text("Hello".into())],
    }
}

#[test]
fn run_returns_when_store_is_empty() {
    for seed in 0..10 {
        println!("seed: {seed}");

        let scheduler = Scheduler::new(seed);
        let simulator = Simulator::new(&scheduler, seed);
        let partition = simulator.store.add_partition();

        scheduler.run(simulator.run(partition));
        assert_eq!(simulator.store.snapshot(), BTreeMap::new());
    }
}

#[test]
fn run_processes_a_message() {
    for seed in 0..10 {
        println!("seed: {seed}");

        let scheduler = Scheduler::new(seed);
        let simulator = Simulator::new(&scheduler, seed);
        let partition = simulator.store.add_partition();
        let agent = agent(simulator.roles.role_names()[0].clone());
        let message = message(0, MessageMode::Queue);

        scheduler.run(async {
            while let Err(error) = simulator
                .store
                .create_agent("create", &agent, Some(&message))
                .await
            {
                assert_eq!(error.kind(), ClientStoreErrorKind::Other);
            }

            simulator.run(partition).await;
        });

        let snapshot = simulator.store.snapshot().remove(&agent.id).unwrap();
        let mut inputs = Vec::new();
        let mut last_response = None;
        let mut tool_calls = BTreeSet::new();
        let mut detached_tool_calls = BTreeSet::new();
        let mut tool_results = BTreeSet::new();

        for event in &snapshot.events {
            match &event.payload {
                EventPayload::Input(id, origin, content) => inputs.push((id, origin, content)),
                EventPayload::ModelResponse(response) => {
                    last_response = Some(response);

                    for output in &response.output {
                        if let ModelOutput::ToolCall(tool_call) = output {
                            assert!(tool_calls.insert(&tool_call.id));
                        }
                    }
                }
                EventPayload::ToolCallDetached(call_id, _) => {
                    assert!(tool_calls.contains(call_id));
                    assert!(!tool_results.contains(call_id));
                    assert!(detached_tool_calls.insert(call_id));
                }
                EventPayload::ToolResult(tool_result) => {
                    assert!(tool_calls.contains(&tool_result.call_id));
                    assert!(tool_results.insert(&tool_result.call_id));
                }
                EventPayload::Compaction(_) => {}
                EventPayload::TurnEnd(turn_end) => assert_eq!(*turn_end, TurnEnd::Completed),
            }
        }

        let last_response = last_response.unwrap();
        assert_eq!(inputs, [(&message.id, &message.origin, &message.content)]);
        assert_matches!(&snapshot.events[0].payload, EventPayload::Input(..));
        assert!(
            last_response
                .output
                .iter()
                .all(|output| !matches!(output, ModelOutput::ToolCall(_)))
        );
        assert_eq!(tool_calls, tool_results);
        assert_eq!(snapshot.unresolved_tool_calls, BTreeMap::new());
        assert_eq!(snapshot.pending_messages, []);
        assert_eq!(
            snapshot.parked_at,
            snapshot.events.last().map(|event| event.cursor)
        );
    }
}

#[test]
fn run_finishes_steering_turn_before_queued_message() {
    for seed in 0..10 {
        println!("seed: {seed}");

        let scheduler = Scheduler::new(seed);
        scheduler.disable_faults();
        let simulator = Simulator::new(&scheduler, seed);
        let partition = simulator.store.add_partition();
        let agent = agent(simulator.roles.role_names()[0].clone());
        let steering_a = message(0, MessageMode::Steer);
        let steering_b = message(1, MessageMode::Steer);
        let queued = message(2, MessageMode::Queue);

        scheduler.run(async {
            simulator
                .store
                .create_agent("create", &agent, Some(&steering_a))
                .await
                .unwrap();
            simulator
                .store
                .send_message("steer", agent.id, &steering_b)
                .await
                .unwrap();
            simulator
                .store
                .send_message("queue", agent.id, &queued)
                .await
                .unwrap();

            simulator.run(partition).await;
        });

        let snapshot = simulator.store.snapshot().remove(&agent.id).unwrap();
        let mut first_turn_finished = false;
        let inputs = snapshot
            .events
            .iter()
            .filter_map(|event| match &event.payload {
                EventPayload::Input(id, ..) => Some((*id, first_turn_finished)),
                EventPayload::TurnEnd(_) => {
                    first_turn_finished = true;
                    None
                }
                _ => None,
            })
            .collect::<Vec<_>>();

        assert_eq!(
            inputs,
            [
                (steering_a.id, false),
                (steering_b.id, false),
                (queued.id, true)
            ]
        );
        assert_eq!(snapshot.pending_messages, []);
    }
}

#[test]
fn run_applies_the_role_threshold_only_to_models_with_a_threshold() {
    let scheduler = Scheduler::new(0);
    scheduler.disable_faults();
    let mut simulator = Simulator::new(&scheduler, 0);
    let partition = simulator.store.add_partition();
    let agent = agent(simulator.roles.role_names()[0].clone());
    let mut role = simulator.roles.role(&agent.role.name).unwrap().clone();
    role.tools.clear();
    role.compaction = Some(RoleCompaction {
        threshold: Some(100),
        instructions: None,
    });
    let ordinary = role.model.name.clone();
    role.model.name = "native".into();
    simulator.models.insert(Model {
        name: role.model.name.clone(),
        context_window: 100_000,
        compaction_threshold: None,
        extensions: JsonObject::new(),
    });
    simulator.roles.insert(role.clone());

    scheduler.run(async {
        let mut first = message(0, MessageMode::Queue);
        first.content = vec![ContentBlock::Text("x".repeat(500))];
        simulator
            .store
            .create_agent("create", &agent, Some(&first))
            .await
            .unwrap();
        for id in 1..=2 {
            simulator
                .store
                .send_message(&id.to_string(), agent.id, &message(id, MessageMode::Queue))
                .await
                .unwrap();
        }
        simulator.run(partition).await;
    });

    let snapshot = simulator.store.snapshot().remove(&agent.id).unwrap();
    assert_eq!(snapshot.events.len(), 9);
    for [_, response, end] in snapshot.events.as_chunks::<3>().0 {
        assert_matches!(&response.payload, EventPayload::ModelResponse(response) if response.usage.context >= 100);
        assert_eq!(end.payload, EventPayload::TurnEnd(TurnEnd::Completed));
    }

    role.model.name = ordinary;
    simulator.roles.insert(role);
    scheduler.run(async {
        simulator
            .store
            .send_message("switch", agent.id, &message(3, MessageMode::Queue))
            .await
            .unwrap();
        simulator.run(partition).await;
    });

    let snapshot = simulator.store.snapshot().remove(&agent.id).unwrap();
    assert_matches!(&snapshot.events[9].payload, EventPayload::Compaction(_));
    assert_matches!(&snapshot.events[10].payload, EventPayload::Input(..));
}

#[test]
fn run_compacts_oversized_context_without_a_threshold() {
    let scheduler = Scheduler::new(0);
    scheduler.disable_faults();
    let mut simulator = Simulator::new(&scheduler, 0);
    let partition = simulator.store.add_partition();
    let agent = agent(simulator.roles.role_names()[0].clone());
    let role = simulator.roles.role(&agent.role.name).unwrap();
    simulator.models.insert(Model {
        name: role.model.name.clone(),
        context_window: 8192,
        compaction_threshold: None,
        extensions: JsonObject::new(),
    });

    scheduler.run(async {
        let output = ModelOutput::Text("x".repeat(8192));
        start_turn(&simulator, partition, &agent, [output]).await;
        simulator.run(partition).await;
    });

    let snapshot = simulator.store.snapshot().remove(&agent.id).unwrap();
    assert_matches!(&snapshot.events[3].payload, EventPayload::Input(..));
    assert_matches!(&snapshot.events[4].payload, EventPayload::Compaction(_));
    assert_eq!(
        snapshot.events.last().unwrap().payload,
        EventPayload::TurnEnd(TurnEnd::Completed)
    );
}

#[test]
fn run_defers_compaction_after_an_interrupt_until_a_message_arrives() {
    for seed in 0..10 {
        println!("seed: {seed}");

        let scheduler = Scheduler::new(seed);
        scheduler.disable_faults();
        let simulator = Simulator::new(&scheduler, seed);
        let partition = simulator.store.add_partition();
        let store = simulator.store.partition(partition);
        let agent = agent(simulator.roles.role_names()[0].clone());
        let first_message = message(0, MessageMode::Queue);
        let next_message = message(1, MessageMode::Queue);
        let response = ModelResponse {
            output: vec![ModelOutput::Text("Done".into())],
            usage: ModelUsage {
                input: u32::MAX,
                output: 1,
                cache_read: 0,
                cache_write: 0,
                context: u32::MAX,
            },
            provenance: ModelProvenance {
                provider_id: "provider".into(),
                model_id: "model".into(),
            },
            continuation_token: None,
        };

        scheduler.run(async {
            simulator
                .store
                .create_agent("create", &agent, Some(&first_message))
                .await
                .unwrap();
            store.consume_messages(agent.id, None, true).await.unwrap();
            store
                .append_model_response(agent.id, 0.into(), true, &response)
                .await
                .unwrap();
            simulator
                .store
                .interrupt_agent("interrupt", agent.id, true, None)
                .await
                .unwrap();

            simulator.run(partition).await;
        });

        let snapshot = simulator.store.snapshot().remove(&agent.id).unwrap();
        assert_eq!(snapshot.events.len(), 4);
        assert_eq!(
            snapshot.events[3].payload,
            EventPayload::TurnEnd(TurnEnd::Interrupted)
        );
        assert_eq!(snapshot.parked_at, Some(3.into()));
        assert!(!snapshot.interrupt_intent);

        scheduler.run(async {
            simulator
                .store
                .send_message("send", agent.id, &next_message)
                .await
                .unwrap();

            simulator.run(partition).await;
        });

        let snapshot = simulator.store.snapshot().remove(&agent.id).unwrap();
        assert_matches!(
            &snapshot.events[4].payload,
            EventPayload::Compaction(compaction) if compaction.last_event == 3.into()
        );
        assert_eq!(
            snapshot.events[5].payload,
            EventPayload::Input(next_message.id, next_message.origin, next_message.content)
        );
        assert_eq!(snapshot.pending_messages, []);
    }
}

#[test]
fn run_interrupts_a_turn_without_its_async_tool_calls() {
    for seed in 0..10 {
        println!("seed: {seed}");

        let scheduler = Scheduler::new(seed);
        scheduler.disable_faults();
        let simulator = Simulator::new(&scheduler, seed);
        let partition = simulator.store.add_partition();
        let store = simulator.store.partition(partition);
        let agent = agent(simulator.roles.role_names()[0].clone());
        let tool_call = |id: &str, is_async| {
            ModelOutput::ToolCall(ToolCall {
                id: id.into(),
                tool: ToolKey::Tool("missing".into()),
                is_async,
                input: JsonObject::new(),
            })
        };
        let response = ModelResponse {
            output: vec![tool_call("sync", false), tool_call("async", true)],
            usage: ModelUsage {
                input: 1,
                output: 1,
                cache_read: 0,
                cache_write: 0,
                context: 2,
            },
            provenance: ModelProvenance {
                provider_id: "provider".into(),
                model_id: "model".into(),
            },
            continuation_token: None,
        };

        scheduler.run(async {
            simulator
                .store
                .create_agent("create", &agent, Some(&message(0, MessageMode::Queue)))
                .await
                .unwrap();
            store.consume_messages(agent.id, None, true).await.unwrap();
            store
                .append_model_response(agent.id, 0.into(), false, &response)
                .await
                .unwrap();
            simulator
                .store
                .interrupt_agent("interrupt", agent.id, false, None)
                .await
                .unwrap();

            simulator.run(partition).await;
        });

        let snapshot = simulator.store.snapshot().remove(&agent.id).unwrap();
        assert_matches!(
            &snapshot.events[2].payload,
            EventPayload::ToolResult(result) if result.call_id == "sync".into()
        );
        assert_eq!(
            snapshot.events[3].payload,
            EventPayload::TurnEnd(TurnEnd::Interrupted)
        );
        assert_matches!(
            &snapshot.events[4].payload,
            EventPayload::ToolResult(result) if result.call_id == "async".into()
        );
    }
}

#[test]
fn run_stalls_agents_on_errors_that_retrying_cannot_fix() {
    for seed in 0..10 {
        println!("seed: {seed}");

        let scheduler = Scheduler::new(seed);
        scheduler.disable_faults();
        let simulator = Simulator::new(&scheduler, seed);
        let partition = simulator.store.add_partition();
        let agent = agent("missing".into());

        scheduler.run(async {
            simulator
                .store
                .create_agent("create", &agent, Some(&message(0, MessageMode::Queue)))
                .await
                .unwrap();

            simulator.run(partition).await;
        });

        let snapshot = simulator.store.snapshot().remove(&agent.id).unwrap();
        assert_eq!(
            snapshot.stalled,
            Some(StallReason::RoleNotFound {
                role: "missing".into()
            })
        );
    }
}

#[test]
fn run_retries_stalled_agents_only_after_they_are_resumed() {
    for seed in 0..10 {
        println!("seed: {seed}");

        let scheduler = Scheduler::new(seed);
        scheduler.disable_faults();
        let mut simulator = Simulator::new(&scheduler, seed);
        let partition = simulator.store.add_partition();
        let agent = agent("missing".into());

        scheduler.run(async {
            simulator
                .store
                .create_agent("create", &agent, Some(&message(0, MessageMode::Queue)))
                .await
                .unwrap();

            simulator.run(partition).await;
        });

        let stalled = simulator.store.snapshot().remove(&agent.id).unwrap();
        let name = simulator.roles.role_names()[0].clone();
        let mut role = simulator.roles.role(&name).unwrap().clone();
        role.name = "missing".into();
        simulator.roles.insert(role);

        scheduler.run(simulator.run(partition));
        assert_eq!(simulator.store.snapshot()[&agent.id], stalled);

        scheduler.run(async {
            simulator
                .store
                .resume_agent("resume", agent.id)
                .await
                .unwrap();

            simulator.run(partition).await;
        });

        let snapshot = simulator.store.snapshot().remove(&agent.id).unwrap();
        assert_eq!(snapshot.stalled, None);
        assert_eq!(
            snapshot.events.last().unwrap().payload,
            EventPayload::TurnEnd(TurnEnd::Completed)
        );
    }
}

#[test]
fn run_stalls_agents_on_tool_errors_until_they_are_resumed() {
    for (seed, until) in (0..10).zip([None, Some(Timestamp::from(1_000))].into_iter().cycle()) {
        println!("seed: {seed}");

        let scheduler = Scheduler::new(seed);
        scheduler.disable_faults();
        let mut simulator = Simulator::new(&scheduler, seed);
        let partition = simulator.store.add_partition();
        let store = simulator.store.partition(partition);
        let Some(tool) = simulator.tools.tool_names().first().cloned() else {
            continue;
        };
        let agent = agent(simulator.roles.role_names()[0].clone());
        let mut role = simulator.roles.role(&agent.role.name).unwrap().clone();
        let tool_config = Configured {
            name: tool.clone(),
            config: JsonObject::new(),
        };
        role.tools.insert(
            "tool".into(),
            RoleTool {
                tool: tool_config,
                is_hidden: false,
            },
        );
        simulator.roles.insert(role);
        let response = ModelResponse {
            output: vec![ModelOutput::ToolCall(ToolCall {
                id: "call".into(),
                tool: ToolKey::Tool("tool".into()),
                is_async: false,
                input: JsonObject::from_iter([("input".into(), "input".into())]),
            })],
            usage: ModelUsage {
                input: 1,
                output: 1,
                cache_read: 0,
                cache_write: 0,
                context: 2,
            },
            provenance: ModelProvenance {
                provider_id: "provider".into(),
                model_id: "model".into(),
            },
            continuation_token: None,
        };
        let recovery = until.map_or(Recovery::Never, Recovery::At);
        simulator.tools.set_error(&tool, Some(recovery));

        scheduler.run(async {
            simulator
                .store
                .create_agent("create", &agent, Some(&message(0, MessageMode::Queue)))
                .await
                .unwrap();
            store.consume_messages(agent.id, None, true).await.unwrap();
            store
                .append_model_response(agent.id, 0.into(), false, &response)
                .await
                .unwrap();

            simulator.run(partition).await;
        });

        let snapshot = simulator.store.snapshot().remove(&agent.id).unwrap();
        assert_eq!(
            snapshot.stalled,
            Some(StallReason::ToolError { tool: tool.clone() })
        );
        assert_eq!(snapshot.stalled_until, until);
        assert_eq!(snapshot.events.len(), 2);

        simulator.tools.set_error(&tool, None);
        scheduler.run(async {
            simulator
                .store
                .resume_agent("resume", agent.id)
                .await
                .unwrap();

            simulator.run(partition).await;
        });

        let snapshot = simulator.store.snapshot().remove(&agent.id).unwrap();
        assert!(snapshot.events[2..].iter().any(|event| {
            matches!(&event.payload, EventPayload::ToolResult(result) if result.call_id == "call".into())
        }));
        assert_eq!(
            snapshot.events.last().unwrap().payload,
            EventPayload::TurnEnd(TurnEnd::Completed)
        );
    }
}

#[test]
fn run_does_not_generate_calls_to_hidden_tools() {
    for seed in 0..10 {
        println!("seed: {seed}");

        let scheduler = Scheduler::new(seed);
        scheduler.disable_faults();
        let mut simulator = Simulator::new(&scheduler, seed);
        let partition = simulator.store.add_partition();
        let Some(tool) = simulator.tools.tool_names().first().cloned() else {
            continue;
        };
        let agent = agent(simulator.roles.role_names()[0].clone());
        let mut role = simulator.roles.role(&agent.role.name).unwrap().clone();
        let visible_tool = RoleTool {
            tool: Configured {
                name: tool.clone(),
                config: JsonObject::new(),
            },
            is_hidden: false,
        };
        let hidden_tool = RoleTool {
            tool: Configured {
                name: tool,
                config: JsonObject::new(),
            },
            is_hidden: true,
        };
        let hidden_toolkit = RoleToolkit {
            toolkit: Configured {
                name: "missing".into(),
                config: JsonObject::new(),
            },
            is_hidden: true,
        };
        role.tools = BTreeMap::from([
            ("visible".into(), visible_tool),
            ("hidden".into(), hidden_tool),
        ]);
        role.toolkits = BTreeMap::from([("kit".into(), hidden_toolkit)]);
        simulator.roles.insert(role);

        scheduler.run(async {
            simulator
                .store
                .create_agent("create", &agent, Some(&message(0, MessageMode::Queue)))
                .await
                .unwrap();

            simulator.run(partition).await;
        });

        let snapshot = simulator.store.snapshot().remove(&agent.id).unwrap();
        assert_eq!(snapshot.stalled, None);

        for event in &snapshot.events {
            if let EventPayload::ModelResponse(response) = &event.payload {
                for output in &response.output {
                    if let ModelOutput::ToolCall(tool_call) = output {
                        assert_ne!(tool_call.tool, ToolKey::Tool("hidden".into()));
                    }
                }
            }
        }
    }
}

#[test]
fn run_answers_direct_calls_to_hidden_tools_as_unknown() {
    for seed in 0..10 {
        println!("seed: {seed}");

        let scheduler = Scheduler::new(seed);
        scheduler.disable_faults();
        let mut simulator = Simulator::new(&scheduler, seed);
        let partition = simulator.store.add_partition();
        let store = simulator.store.partition(partition);
        let Some(tool) = simulator.tools.tool_names().first().cloned() else {
            continue;
        };
        let mut agent = agent(simulator.roles.role_names()[0].clone());
        agent.role.config = JsonObject::from_iter([("invalid".into(), false.into())]);
        let mut role = simulator.roles.role(&agent.role.name).unwrap().clone();
        let parameter = RoleParameter {
            target: RoleParameterTarget::Tool("hidden".into(), vec![]),
            extensions: JsonObject::new(),
        };
        let hidden_tool = RoleTool {
            tool: Configured {
                name: tool,
                config: JsonObject::new(),
            },
            is_hidden: true,
        };
        role.parameters = BTreeMap::from([("invalid".into(), parameter)]);
        role.tools = BTreeMap::from([("hidden".into(), hidden_tool)]);
        simulator.roles.insert(role);
        let response = ModelResponse {
            output: vec![ModelOutput::ToolCall(ToolCall {
                id: "call".into(),
                tool: ToolKey::Tool("hidden".into()),
                is_async: false,
                input: JsonObject::from_iter([("input".into(), "input".into())]),
            })],
            usage: ModelUsage {
                input: 1,
                output: 1,
                cache_read: 0,
                cache_write: 0,
                context: 2,
            },
            provenance: ModelProvenance {
                provider_id: "provider".into(),
                model_id: "model".into(),
            },
            continuation_token: None,
        };

        scheduler.run(async {
            simulator
                .store
                .create_agent("create", &agent, Some(&message(0, MessageMode::Queue)))
                .await
                .unwrap();
            store.consume_messages(agent.id, None, true).await.unwrap();
            store
                .append_model_response(agent.id, 0.into(), false, &response)
                .await
                .unwrap();

            simulator.run(partition).await;
        });

        let snapshot = simulator.store.snapshot().remove(&agent.id).unwrap();
        assert_eq!(snapshot.stalled, None);
        assert_matches!(
            &snapshot.events[2].payload,
            EventPayload::ToolResult(result) if result.call_id == "call".into()
                && result.output.content == [ContentBlock::Text("Unknown tool: hidden".into())]
        );
    }
}

#[test]
fn run_stalls_agents_until_models_can_be_retried() {
    for seed in 0..10 {
        for clear in 0..3 {
            println!("seed: {seed}, clear: {clear}");

            let scheduler = Scheduler::new(seed);
            scheduler.disable_faults();
            let simulator = Simulator::new(&scheduler, seed);
            let partition = simulator.store.add_partition();
            let agent = agent(simulator.roles.role_names()[0].clone());
            let model = simulator
                .roles
                .role(&agent.role.name)
                .unwrap()
                .model
                .name
                .clone();
            let until = Timestamp::from(1_000);
            simulator
                .models
                .set_error(&model, Some(Recovery::At(until)));

            scheduler.run(async {
                simulator
                    .store
                    .create_agent("create", &agent, Some(&message(0, MessageMode::Queue)))
                    .await
                    .unwrap();

                simulator.run(partition).await;
            });

            let snapshot = simulator.store.snapshot().remove(&agent.id).unwrap();
            assert_eq!(
                snapshot.stalled,
                Some(StallReason::ModelError {
                    model: model.clone()
                })
            );
            assert_eq!(snapshot.stalled_until, Some(until));

            simulator.models.set_error(&model, None);
            scheduler.run(async {
                let store = &simulator.store;
                match clear {
                    0 => store
                        .send_message("clear", agent.id, &message(1, MessageMode::Steer))
                        .await
                        .unwrap(),
                    1 => store
                        .interrupt_agent("clear", agent.id, false, None)
                        .await
                        .unwrap(),
                    _ => store.resume_agent("clear", agent.id).await.unwrap(),
                }

                simulator.run(partition).await;
            });

            let snapshot = simulator.store.snapshot().remove(&agent.id).unwrap();
            assert_eq!((snapshot.stalled, snapshot.stalled_until), (None, None));
            assert_matches!(
                snapshot.events.last().unwrap().payload,
                EventPayload::TurnEnd(_)
            );
        }
    }
}

#[test]
fn run_finishes_async_tool_calls_while_the_model_is_stalled() {
    for (seed, until) in (0..10).zip([None, Some(Timestamp::from(1_000))].into_iter().cycle()) {
        println!("seed: {seed}");

        let scheduler = Scheduler::new(seed);
        scheduler.disable_faults();
        scheduler.disable_suspensions();
        let mut simulator = Simulator::new(&scheduler, seed);
        let partition = simulator.store.add_partition();
        let Some(tool) = simulator.tools.tool_names().first().cloned() else {
            continue;
        };
        let agent = agent(simulator.roles.role_names()[0].clone());
        let model = add_tools(&mut simulator, &agent, [("tool", &tool)]);
        let recovery = until.map_or(Recovery::Never, Recovery::At);
        simulator.models.set_error(&model, Some(recovery));
        let call = ToolCallId::from("call");
        let hooks = Hooks::new(&simulator, |hold, log| match hold {
            Hold::ToolCall(id) => *id == call && !is_stalled(&simulator, &agent),
            Hold::Detach(_) | Hold::Idle => false,
            Hold::Error => log.executions.is_empty(),
        });

        scheduler.run(async {
            start_turn(
                &simulator,
                partition,
                &agent,
                [tool_call("call", "tool", true)],
            )
            .await;
            hooks.run(partition).await;
        });

        let snapshot = simulator.store.snapshot().remove(&agent.id).unwrap();
        assert_eq!(
            snapshot.stalled,
            Some(StallReason::ModelError {
                model: model.clone()
            })
        );
        assert_eq!(snapshot.stalled_until, until);
        assert_eq!(snapshot.events.len(), 5);
        assert_matches!(&snapshot.events[3].payload, EventPayload::Input(..));
        assert_matches!(
            &snapshot.events[4].payload,
            EventPayload::ToolResult(result) if result.call_id == "call".into()
        );

        simulator.models.set_error(&model, None);
        scheduler.run(async {
            simulator
                .store
                .resume_agent("resume", agent.id)
                .await
                .unwrap();

            hooks.run(partition).await;
        });

        let snapshot = simulator.store.snapshot().remove(&agent.id).unwrap();
        assert_matches!(&snapshot.events[5].payload, EventPayload::ModelResponse(_));
        assert_eq!(
            snapshot.events.last().unwrap().payload,
            EventPayload::TurnEnd(TurnEnd::Completed)
        );
        assert_eq!(hooks.executions("call"), [false]);
    }
}

#[test]
fn run_keeps_tool_results_that_complete_while_stalling() {
    for seed in 0..10 {
        println!("seed: {seed}");

        let scheduler = Scheduler::new(seed);
        scheduler.disable_faults();
        scheduler.disable_suspensions();
        let mut simulator = Simulator::new(&scheduler, seed);
        let partition = simulator.store.add_partition();
        let Some(tool) = simulator.tools.tool_names().first().cloned() else {
            continue;
        };
        let agent = agent(simulator.roles.role_names()[0].clone());
        let model = add_tools(&mut simulator, &agent, [("tool", &tool)]);
        simulator.models.set_error(&model, Some(Recovery::Never));
        let hooks = Hooks::new(&simulator, |hold, log| match hold {
            Hold::ToolCall(_) => log.errors.is_empty(),
            Hold::Detach(_) | Hold::Idle => false,
            Hold::Error => log.completions.is_empty(),
        });

        scheduler.run(async {
            start_turn(
                &simulator,
                partition,
                &agent,
                [tool_call("call", "tool", true)],
            )
            .await;
            hooks.run(partition).await;
        });

        let snapshot = simulator.store.snapshot().remove(&agent.id).unwrap();
        assert_eq!(snapshot.stalled, Some(StallReason::ModelError { model }));
        assert_eq!(snapshot.events.len(), 5);
        assert_matches!(
            &snapshot.events[4].payload,
            EventPayload::ToolResult(result) if result.call_id == "call".into()
        );
        assert_eq!(hooks.executions("call"), [false]);
    }
}

#[test]
fn run_finishes_sibling_tool_calls_while_a_tool_call_is_stalled() {
    for (seed, until) in (0..20).zip([None, Some(Timestamp::from(1_000))].into_iter().cycle()) {
        println!("seed: {seed}");

        let scheduler = Scheduler::new(seed);
        scheduler.disable_faults();
        scheduler.disable_suspensions();
        let mut simulator = Simulator::new(&scheduler, seed);
        let partition = simulator.store.add_partition();
        let tools = simulator.tools.tool_names();
        let [failing, running, ..] = tools.as_slice() else {
            continue;
        };
        let agent = agent(simulator.roles.role_names()[0].clone());
        let model = add_tools(
            &mut simulator,
            &agent,
            [("failing", failing), ("running", running)],
        );
        let recovery = until.map_or(Recovery::Never, Recovery::At);
        simulator.tools.set_error(failing, Some(recovery));
        simulator.models.set_error(&model, Some(Recovery::Never));
        let running_call = ToolCallId::from("running");
        let hooks = Hooks::new(&simulator, |hold, log| match hold {
            Hold::ToolCall(id) => *id == running_call && !is_stalled(&simulator, &agent),
            Hold::Detach(_) | Hold::Idle => false,
            Hold::Error => !log.executions.iter().any(|(id, _)| *id == running_call),
        });
        let calls = [
            tool_call("failing", "failing", false),
            tool_call("running", "running", false),
        ];

        scheduler.run(async {
            start_turn(&simulator, partition, &agent, calls).await;
            hooks.run(partition).await;
        });

        let snapshot = simulator.store.snapshot().remove(&agent.id).unwrap();
        assert_eq!(
            snapshot.stalled,
            Some(StallReason::ToolError {
                tool: failing.clone()
            })
        );
        assert_eq!(snapshot.stalled_until, until);
        assert_eq!(snapshot.events.len(), 3);
        assert_matches!(
            &snapshot.events[2].payload,
            EventPayload::ToolResult(result) if result.call_id == "running".into()
        );

        simulator.tools.set_error(failing, None);
        scheduler.run(async {
            simulator
                .store
                .resume_agent("resume", agent.id)
                .await
                .unwrap();

            hooks.run(partition).await;
        });

        let snapshot = simulator.store.snapshot().remove(&agent.id).unwrap();
        assert_eq!(snapshot.stalled, Some(StallReason::ModelError { model }));
        assert_eq!(snapshot.events.len(), 4);
        assert_matches!(
            &snapshot.events[3].payload,
            EventPayload::ToolResult(result) if result.call_id == "failing".into()
        );
        assert_eq!(hooks.executions("failing"), [false, true]);
        assert_eq!(hooks.executions("running"), [false]);
    }
}

#[test]
fn run_interrupts_tool_calls_running_while_stalled() {
    for seed in 0..10 {
        println!("seed: {seed}");

        let scheduler = Scheduler::new(seed);
        scheduler.disable_faults();
        scheduler.disable_suspensions();
        let mut simulator = Simulator::new(&scheduler, seed);
        let partition = simulator.store.add_partition();
        let Some(tool) = simulator.tools.tool_names().first().cloned() else {
            continue;
        };
        let agent = agent(simulator.roles.role_names()[0].clone());
        let model = add_tools(&mut simulator, &agent, [("tool", &tool)]);
        simulator.models.set_error(&model, Some(Recovery::Never));
        let hooks = Hooks::new(&simulator, |hold, log| match hold {
            Hold::ToolCall(_) => true,
            Hold::Detach(_) | Hold::Idle => false,
            Hold::Error => log.executions.is_empty(),
        });

        scheduler.run(async {
            start_turn(
                &simulator,
                partition,
                &agent,
                [tool_call("call", "tool", true)],
            )
            .await;
            let interrupt = async {
                until(|| is_stalled(&simulator, &agent)).await;
                simulator
                    .store
                    .interrupt_agent("interrupt", agent.id, true, None)
                    .await
                    .unwrap();
            };

            join(hooks.run(partition), interrupt).await;
        });

        let snapshot = simulator.store.snapshot().remove(&agent.id).unwrap();
        assert_eq!(snapshot.stalled, None);
        assert_eq!(snapshot.events.len(), 6);
        assert_matches!(
            &snapshot.events[4].payload,
            EventPayload::ToolResult(result) if result.call_id == "call".into()
                && result.output.content
                    == [ContentBlock::Text(format!("Tool call interrupted: {tool}"))]
        );
        assert_eq!(
            snapshot.events[5].payload,
            EventPayload::TurnEnd(TurnEnd::Interrupted)
        );
        assert_eq!(hooks.executions("call"), [false]);
    }
}

#[test]
fn run_appends_spared_tool_results_after_a_stalled_interrupt_settles() {
    for seed in 0..20 {
        println!("seed: {seed}");

        let scheduler = Scheduler::new(seed);
        scheduler.disable_faults();
        scheduler.disable_suspensions();
        let mut simulator = Simulator::new(&scheduler, seed);
        let partition = simulator.store.add_partition();
        let tools = simulator.tools.tool_names();
        let [interrupted, spared, ..] = tools.as_slice() else {
            continue;
        };
        let agent = agent(simulator.roles.role_names()[0].clone());
        let model = add_tools(
            &mut simulator,
            &agent,
            [("interrupted", interrupted), ("spared", spared)],
        );
        simulator.models.set_error(&model, Some(Recovery::Never));
        let hooks = Hooks::new(&simulator, |hold, _| match hold {
            Hold::ToolCall(_) => !is_stalled(&simulator, &agent),
            Hold::Detach(_) | Hold::Error | Hold::Idle => false,
        });
        let calls = [
            tool_call("interrupted", "interrupted", false),
            tool_call("spared", "spared", true),
        ];

        scheduler.run(async {
            start_turn(&simulator, partition, &agent, calls).await;
            let interrupt = async {
                until(|| hooks.executions("interrupted").len() == 1).await;
                until(|| hooks.executions("spared").len() == 1).await;
                simulator
                    .tools
                    .set_error(interrupted, Some(Recovery::Never));
                simulator
                    .store
                    .interrupt_agent("interrupt", agent.id, false, None)
                    .await
                    .unwrap();

                until(|| hooks.is_completed("spared")).await;
                let snapshot = simulator.store.snapshot().remove(&agent.id).unwrap();
                assert!(snapshot.interrupt_intent);
                assert_eq!(snapshot.events.len(), 2);

                simulator.tools.set_error(interrupted, None);
                simulator
                    .store
                    .resume_agent("resume", agent.id)
                    .await
                    .unwrap();
            };

            join(hooks.run(partition), interrupt).await;
        });

        let snapshot = simulator.store.snapshot().remove(&agent.id).unwrap();
        assert_eq!(snapshot.stalled, Some(StallReason::ModelError { model }));
        assert_eq!(snapshot.events.len(), 5);
        assert_matches!(
            &snapshot.events[2].payload,
            EventPayload::ToolResult(result) if result.call_id == "interrupted".into()
        );
        assert_eq!(
            snapshot.events[3].payload,
            EventPayload::TurnEnd(TurnEnd::Interrupted)
        );
        assert_matches!(
            &snapshot.events[4].payload,
            EventPayload::ToolResult(result) if result.call_id == "spared".into()
        );
        assert_eq!(hooks.executions("interrupted"), [false]);
        assert_eq!(hooks.executions("spared"), [false]);
    }
}

#[test]
fn run_continues_while_a_detached_tool_call_runs() {
    for seed in 0..10 {
        println!("seed: {seed}");

        let scheduler = Scheduler::new(seed);
        scheduler.disable_faults();
        scheduler.disable_suspensions();
        let mut simulator = Simulator::new(&scheduler, seed);
        let partition = simulator.store.add_partition();
        let Some(tool) = simulator.tools.tool_names().first().cloned() else {
            continue;
        };
        let agent = agent(simulator.roles.role_names()[0].clone());
        add_tools(&mut simulator, &agent, [("tool", &tool)]);
        let call = ToolCallId::from("call");
        let hooks = Hooks::new(&simulator, |hold, _| match hold {
            Hold::ToolCall(id) => *id == call && !is_parked(&simulator, &agent),
            Hold::Detach(_) | Hold::Error | Hold::Idle => false,
        })
        .detaching(["call"]);

        scheduler.run(async {
            start_turn(
                &simulator,
                partition,
                &agent,
                [tool_call("call", "tool", false)],
            )
            .await;
            hooks.run(partition).await;
        });

        let snapshot = simulator.store.snapshot().remove(&agent.id).unwrap();
        let payloads = snapshot
            .events
            .iter()
            .map(|event| &event.payload)
            .collect::<Vec<_>>();
        let result = payloads
            .iter()
            .position(|payload| {
                matches!(payload, EventPayload::ToolResult(result) if result.call_id == call)
            })
            .unwrap();
        assert_eq!(
            payloads[2],
            &EventPayload::ToolCallDetached(call.clone(), text("Detached"))
        );
        assert_matches!(payloads[3], EventPayload::ModelResponse(_));
        assert_eq!(
            payloads[result - 1],
            &EventPayload::TurnEnd(TurnEnd::Completed)
        );
        assert_matches!(payloads[result + 1], EventPayload::ModelResponse(_));
        assert_eq!(
            payloads.last(),
            Some(&&EventPayload::TurnEnd(TurnEnd::Completed))
        );
        assert_eq!(hooks.executions("call"), [false]);
    }
}

#[test]
fn run_interrupts_detached_tool_calls_only_for_their_own_intents() {
    for seed in 0..10 {
        println!("seed: {seed}");

        let scheduler = Scheduler::new(seed);
        scheduler.disable_faults();
        scheduler.disable_suspensions();
        let mut simulator = Simulator::new(&scheduler, seed);
        let partition = simulator.store.add_partition();
        let Some(tool) = simulator.tools.tool_names().first().cloned() else {
            continue;
        };
        let agent = agent(simulator.roles.role_names()[0].clone());
        add_tools(&mut simulator, &agent, [("tool", &tool)]);
        let hooks = Hooks::new(&simulator, |hold, _| match hold {
            Hold::ToolCall(id) => ["detached", "blocked"].contains(&id.as_ref()),
            Hold::Detach(_) | Hold::Error | Hold::Idle => false,
        })
        .detaching(["detached"]);
        let calls = [
            tool_call("detached", "tool", false),
            tool_call("blocked", "tool", false),
        ];

        scheduler.run(async {
            start_turn(&simulator, partition, &agent, calls).await;
            let interrupt = async {
                until(|| hooks.executions("blocked").len() == 1).await;
                until(|| {
                    has_event(&simulator, &agent, |payload| {
                        matches!(payload, EventPayload::ToolCallDetached(..))
                    })
                })
                .await;
                simulator
                    .store
                    .interrupt_agent("interrupt", agent.id, false, None)
                    .await
                    .unwrap();

                until(|| {
                    has_event(&simulator, &agent, |payload| {
                        matches!(payload, EventPayload::TurnEnd(_))
                    })
                })
                .await;
                simulator
                    .store
                    .interrupt_tool_calls("cancel", agent.id, &["detached".into()])
                    .await
                    .unwrap();
            };

            join(hooks.run(partition), interrupt).await;
        });

        let snapshot = simulator.store.snapshot().remove(&agent.id).unwrap();
        assert_matches!(
            &snapshot.events[2].payload,
            EventPayload::ToolCallDetached(call_id, _) if *call_id == "detached".into()
        );
        assert_matches!(
            &snapshot.events[3].payload,
            EventPayload::ToolResult(result) if result.call_id == "blocked".into()
        );
        assert_eq!(
            snapshot.events[4].payload,
            EventPayload::TurnEnd(TurnEnd::Interrupted)
        );
        assert_matches!(
            &snapshot.events[5].payload,
            EventPayload::ToolResult(result) if result.call_id == "detached".into()
                && result.output.content
                    == [ContentBlock::Text(format!("Tool call interrupted: {tool}"))]
        );
        assert_eq!(hooks.interruptions("blocked"), 1);
        assert_eq!(hooks.interruptions("detached"), 1);
    }
}

#[test]
fn run_keeps_tool_calls_blocking_when_they_detach_after_an_interrupt() {
    for seed in 0..10 {
        println!("seed: {seed}");

        let scheduler = Scheduler::new(seed);
        scheduler.disable_faults();
        scheduler.disable_suspensions();
        let mut simulator = Simulator::new(&scheduler, seed);
        let partition = simulator.store.add_partition();
        let Some(tool) = simulator.tools.tool_names().first().cloned() else {
            continue;
        };
        let agent = agent(simulator.roles.role_names()[0].clone());
        add_tools(&mut simulator, &agent, [("tool", &tool)]);
        let hooks = Hooks::new(&simulator, |hold, _| match hold {
            Hold::Detach(_) => !simulator.store.snapshot()[&agent.id].interrupt_intent,
            Hold::ToolCall(_) | Hold::Error | Hold::Idle => false,
        })
        .detaching(["call"]);

        scheduler.run(async {
            start_turn(
                &simulator,
                partition,
                &agent,
                [tool_call("call", "tool", false)],
            )
            .await;
            let interrupt = async {
                until(|| hooks.executions("call").len() == 1).await;
                simulator
                    .store
                    .interrupt_agent("interrupt", agent.id, false, None)
                    .await
                    .unwrap();
            };

            join(hooks.run(partition), interrupt).await;
        });

        let snapshot = simulator.store.snapshot().remove(&agent.id).unwrap();
        assert!(hooks.is_completed("call"));
        assert_matches!(
            &snapshot.events[2].payload,
            EventPayload::ToolResult(result) if result.call_id == "call".into()
        );
        assert_eq!(
            snapshot.events[3].payload,
            EventPayload::TurnEnd(TurnEnd::Interrupted)
        );
        assert_eq!(snapshot.events.len(), 4);
        assert_eq!(hooks.interruptions("call"), 0);
    }
}

#[test]
fn run_does_not_report_detaches_of_async_tool_calls() {
    for seed in 0..10 {
        println!("seed: {seed}");

        let scheduler = Scheduler::new(seed);
        scheduler.disable_faults();
        scheduler.disable_suspensions();
        let mut simulator = Simulator::new(&scheduler, seed);
        let partition = simulator.store.add_partition();
        let Some(tool) = simulator.tools.tool_names().first().cloned() else {
            continue;
        };
        let agent = agent(simulator.roles.role_names()[0].clone());
        add_tools(&mut simulator, &agent, [("tool", &tool)]);
        simulator.tools.set_error(&tool, Some(Recovery::Never));
        let hooks = Hooks::new(&simulator, |_, _| false).detaching(["call"]);

        scheduler.run(async {
            start_turn(
                &simulator,
                partition,
                &agent,
                [tool_call("call", "tool", true)],
            )
            .await;
            hooks.run(partition).await;
        });

        let snapshot = simulator.store.snapshot().remove(&agent.id).unwrap();
        assert_eq!(
            snapshot.stalled,
            Some(StallReason::ToolError { tool: tool.clone() })
        );

        simulator.tools.set_error(&tool, None);
        scheduler.run(async {
            simulator
                .store
                .resume_agent("resume", agent.id)
                .await
                .unwrap();

            hooks.run(partition).await;
        });

        let snapshot = simulator.store.snapshot().remove(&agent.id).unwrap();
        assert!(
            !snapshot
                .events
                .iter()
                .any(|event| matches!(event.payload, EventPayload::ToolCallDetached(..)))
        );
        assert!(snapshot.events.iter().any(|event| {
            matches!(&event.payload, EventPayload::ToolResult(result) if result.call_id == "call".into())
        }));
        assert_eq!(hooks.executions("call"), [false, true]);
    }
}

#[test]
fn run_resumes_detached_tool_calls_from_compactions() {
    for seed in 0..10 {
        println!("seed: {seed}");

        let scheduler = Scheduler::new(seed);
        scheduler.disable_faults();
        scheduler.disable_suspensions();
        let mut simulator = Simulator::new(&scheduler, seed);
        let partition = simulator.store.add_partition();
        let Some(tool) = simulator.tools.tool_names().first().cloned() else {
            continue;
        };
        let agent = agent(simulator.roles.role_names()[0].clone());
        add_tools(&mut simulator, &agent, [("tool", &tool)]);
        simulator.tools.set_error(&tool, Some(Recovery::Never));
        let store = simulator.store.partition(partition);
        let hooks = Hooks::new(&simulator, |hold, _| match hold {
            Hold::ToolCall(id) => {
                *id == "call".into()
                    && !has_event(&simulator, &agent, |payload| {
                        matches!(payload, EventPayload::Compaction(_))
                    })
            }
            Hold::Detach(_) | Hold::Error | Hold::Idle => false,
        })
        .detaching(["call"]);
        let ModelOutput::ToolCall(call) = tool_call("call", "tool", false) else {
            unreachable!();
        };
        let response = ModelResponse {
            output: vec![ModelOutput::ToolCall(call.clone())],
            usage: ModelUsage {
                input: u32::MAX,
                output: 1,
                cache_read: 0,
                cache_write: 0,
                context: u32::MAX,
            },
            provenance: ModelProvenance {
                provider_id: "provider".into(),
                model_id: "model".into(),
            },
            continuation_token: None,
        };

        scheduler.run(async {
            simulator
                .store
                .create_agent("create", &agent, Some(&message(0, MessageMode::Queue)))
                .await
                .unwrap();
            store.consume_messages(agent.id, None, true).await.unwrap();
            store
                .append_model_response(agent.id, 0.into(), false, &response)
                .await
                .unwrap();

            hooks.run(partition).await;
        });

        let snapshot = simulator.store.snapshot().remove(&agent.id).unwrap();
        assert_eq!(
            snapshot.stalled,
            Some(StallReason::ToolError { tool: tool.clone() })
        );
        assert_matches!(
            &snapshot.events[3].payload,
            EventPayload::Compaction(compaction)
                if compaction.pending_tool_calls == [ToolCall { is_async: true, ..call }]
        );

        simulator.tools.set_error(&tool, None);
        scheduler.run(async {
            simulator
                .store
                .resume_agent("resume", agent.id)
                .await
                .unwrap();

            hooks.run(partition).await;
        });

        let snapshot = simulator.store.snapshot().remove(&agent.id).unwrap();
        let detaches = snapshot
            .events
            .iter()
            .filter(|event| matches!(event.payload, EventPayload::ToolCallDetached(..)))
            .count();
        assert_eq!(detaches, 1);
        assert!(snapshot.events[4..].iter().any(|event| {
            matches!(&event.payload, EventPayload::ToolResult(result) if result.call_id == "call".into())
        }));
        assert_eq!(
            snapshot.events.last().unwrap().payload,
            EventPayload::TurnEnd(TurnEnd::Completed)
        );
        assert_eq!(hooks.executions("call"), [false, true]);
    }
}

#[test]
fn tool_end_can_override_a_yield() {
    use fleet_core::{
        ModelCompactionResponse, ModelContext, ModelContinuation, ModelInput, ModelResponseChunk,
        Models,
    };
    use fleet_simulator::{ModelsSimulator, ModelsSimulatorError};

    struct YieldOnce<'a>(&'a ModelsSimulator<'a>);

    impl Models for YieldOnce<'_> {
        type Error = ModelsSimulatorError;

        async fn get(&self, name: &ModelName) -> Result<Option<Model>, Self::Error> {
            self.0.get(name).await
        }

        fn generate(
            &self,
            _: &ModelContext,
            _: Option<&ModelContinuation>,
            input: &[ModelInput],
        ) -> impl Stream<Item = Result<ModelResponseChunk, Self::Error>> + Send {
            assert_matches!(input, [ModelInput::User(..)]);
            stream::iter([Ok(ModelResponseChunk::Yield(response_for([tool_call(
                "call", "tool", false,
            )])))])
        }

        async fn compact(
            &self,
            context: &ModelContext,
            continuation: Option<&ModelContinuation>,
            input: &[ModelInput],
            instructions: Option<&str>,
        ) -> Result<ModelCompactionResponse, Self::Error> {
            self.0
                .compact(context, continuation, input, instructions)
                .await
        }
    }

    let scheduler = Scheduler::new(0);
    scheduler.disable_faults();
    let mut simulator = Simulator::new(&scheduler, 0);
    let partition = simulator.store.add_partition();
    let tool = simulator.tools.tool_names()[0].clone();
    let agent = agent(simulator.roles.role_names()[0].clone());
    add_tools(&mut simulator, &agent, [("tool", &tool)]);
    let mut hooks = Hooks::new(&simulator, |_, _| false);
    hooks.endings.insert("call".into(), vec![Ending::EndTurn]);
    scheduler.run(async {
        simulator
            .store
            .create_agent("create", &agent, Some(&message(0, MessageMode::Queue)))
            .await
            .unwrap();
        fleet_core::run(
            &hooks,
            &hooks,
            simulator.store.partition(partition),
            &simulator.roles,
            YieldOnce(&simulator.models),
            &hooks,
        )
        .await;
    });
    let snapshot = simulator.store.snapshot().remove(&agent.id).unwrap();
    assert_eq!(snapshot.events.len(), 4);
    assert_eq!(
        snapshot.events[3].payload,
        EventPayload::TurnEnd(TurnEnd::ToolRequested)
    );
}

#[test]
fn tool_end_skips_generation_only_without_new_input() {
    use EventPayload::{Input, ModelResponse, ToolResult, TurnEnd as End};

    for (origin, mode) in [
        (None, MessageMode::Queue),
        (Some(MessageOrigin::Client), MessageMode::Queue),
        (Some(MessageOrigin::Client), MessageMode::Steer),
        (
            Some(MessageOrigin::ToolCall("call".into())),
            MessageMode::Queue,
        ),
        (
            Some(MessageOrigin::ToolCall("call".into())),
            MessageMode::Steer,
        ),
    ] {
        let scheduler = Scheduler::new(0);
        scheduler.disable_faults();
        let mut simulator = Simulator::new(&scheduler, 0);
        let partition = simulator.store.add_partition();
        let tool = simulator.tools.tool_names()[0].clone();
        let agent = agent(simulator.roles.role_names()[0].clone());
        add_tools(&mut simulator, &agent, [("tool", &tool)]);
        let mut hooks = Hooks::new(&simulator, |_, _| false);
        hooks
            .endings
            .insert("call".into(), vec![Ending::Incomplete, Ending::EndTurn]);

        scheduler.run(async {
            start_turn(
                &simulator,
                partition,
                &agent,
                [tool_call("call", "tool", false)],
            )
            .await;
            if let Some(origin) = origin.clone() {
                let input = Message {
                    origin,
                    ..message(1, mode)
                };
                simulator
                    .store
                    .send_message("new", agent.id, &input)
                    .await
                    .unwrap();
            }
            hooks.run(partition).await;
        });

        let snapshot = simulator.store.snapshot().remove(&agent.id).unwrap();
        assert_eq!(hooks.executions("call"), [false, true]);
        assert!(snapshot.pending_messages.is_empty());
        assert!(is_parked(&simulator, &agent));
        let tail = snapshot.events[2..]
            .iter()
            .map(|e| &e.payload)
            .collect::<Vec<_>>();

        match (origin, mode) {
            (None, _) => {
                assert_matches!(tail.as_slice(), [ToolResult(result), End(TurnEnd::ToolRequested)] if result.output == text("done"));
            }
            (Some(MessageOrigin::Client), MessageMode::Queue) => assert_matches!(
                tail.as_slice(),
                [
                    ToolResult(_),
                    End(TurnEnd::ToolRequested),
                    Input(..),
                    ModelResponse(_),
                    ..
                ]
            ),
            (Some(MessageOrigin::Client), MessageMode::Steer) => assert_matches!(
                tail.as_slice(),
                [ToolResult(_), Input(..), ModelResponse(_), ..]
            ),
            (Some(MessageOrigin::ToolCall(_)), _) => assert_matches!(
                tail.as_slice(),
                [Input(..), ToolResult(_), ModelResponse(_), ..]
            ),
        }
    }
}

#[test]
fn tool_end_never_hides_a_sibling_result() {
    use EventPayload::{Input, ModelResponse, ToolResult, TurnEnd as End};

    for sibling_async in [false, true] {
        for first in ["call", "sibling"] {
            let scheduler = Scheduler::new(0);
            scheduler.disable_faults();
            scheduler.disable_suspensions();
            let mut simulator = Simulator::new(&scheduler, 0);
            let partition = simulator.store.add_partition();
            let tool = simulator.tools.tool_names()[0].clone();
            let agent = agent(simulator.roles.role_names()[0].clone());
            add_tools(&mut simulator, &agent, [("tool", &tool)]);
            let mut hooks = Hooks::new(&simulator, |hold, _| {
                matches!(hold, Hold::ToolCall(id) if *id != first.into())
                    && !has_event(&simulator, &agent, |e| {
                        matches!(e, EventPayload::ToolResult(_))
                    })
            });
            for id in ["call", "sibling"] {
                hooks.endings.insert(id.into(), vec![Ending::EndTurn]);
            }
            scheduler.run(async {
                let calls = [
                    tool_call("call", "tool", false),
                    tool_call("sibling", "tool", sibling_async),
                ];
                start_turn(&simulator, partition, &agent, calls).await;
                let tick = Message {
                    origin: MessageOrigin::ToolCall("sibling".into()),
                    ..message(1, MessageMode::Queue)
                };
                simulator
                    .store
                    .send_message("tick", agent.id, &tick)
                    .await
                    .unwrap();
                hooks.run(partition).await;
            });

            let snapshot = simulator.store.snapshot().remove(&agent.id).unwrap();
            let tail = snapshot.events[2..]
                .iter()
                .map(|e| &e.payload)
                .collect::<Vec<_>>();

            match (sibling_async, first) {
                (true, "call") => {
                    assert_matches!(
                        tail.as_slice(),
                        [ToolResult(_), End(TurnEnd::ToolRequested), Input(..), ..]
                    );
                    let sibling = tail.iter().position(|e| matches!(e, ToolResult(result) if result.call_id == "sibling".into())).unwrap();
                    assert!(
                        tail[sibling + 1..]
                            .iter()
                            .any(|e| matches!(e, ModelResponse(_)))
                    );
                }
                (false, "call") => assert_matches!(
                    tail.as_slice(),
                    [
                        ToolResult(_),
                        Input(..),
                        ToolResult(_),
                        ModelResponse(_),
                        ..
                    ]
                ),
                _ => assert_matches!(
                    tail.as_slice(),
                    [
                        Input(..),
                        ToolResult(_),
                        ToolResult(_),
                        ModelResponse(_),
                        ..
                    ]
                ),
            }
            assert!(is_parked(&simulator, &agent));
        }
    }
}

#[test]
fn run_retries_incomplete_output_but_stalls_on_a_missing_suspension_deadline() {
    for seed in 0..10 {
        println!("seed: {seed}");

        let scheduler = Scheduler::new(seed);
        scheduler.disable_faults();
        let mut simulator = Simulator::new(&scheduler, seed);
        let partition = simulator.store.add_partition();
        let Some(tool) = simulator.tools.tool_names().first().cloned() else {
            continue;
        };
        let agent = agent(simulator.roles.role_names()[0].clone());
        add_tools(&mut simulator, &agent, [("tool", &tool)]);
        let mut hooks = Hooks::new(&simulator, |_, _| false);
        hooks.endings.insert(
            "call".into(),
            vec![Ending::Incomplete, Ending::Suspended(None)],
        );

        scheduler.run(async {
            start_turn(
                &simulator,
                partition,
                &agent,
                [tool_call("call", "tool", false)],
            )
            .await;
            hooks.run(partition).await;
        });

        let stalled = simulator.store.snapshot().remove(&agent.id).unwrap();
        assert_eq!(
            stalled.stalled,
            Some(StallReason::ToolError { tool: tool.clone() })
        );
        assert_eq!(stalled.stalled_until, None);
        assert_eq!(stalled.events.len(), 2);
        assert_eq!(
            stalled.unresolved_tool_calls[&"call".into()].suspension,
            None
        );

        assert_eq!(hooks.executions("call"), [false, true]);
        let log = hooks.log.into_inner().unwrap();
        assert_eq!(
            log.backoff_errors,
            [format!(
                r#"tool "{tool}" finished streaming without an output for tool call "call""#
            )]
        );
        assert_eq!(
            log.errors,
            [format!(
                r#"tool "{tool}" attempted to suspend blocking tool call "call" without a deadline"#
            )]
        );

        let mut hooks = Hooks::new(&simulator, |_, _| false);
        hooks
            .endings
            .insert("call".into(), vec![Ending::Output("done")]);
        scheduler.run(hooks.run(partition));
        assert_eq!(hooks.executions("call"), [] as [bool; 0]);

        scheduler.run(async {
            simulator
                .store
                .resume_agent("resume", agent.id)
                .await
                .unwrap();
            hooks.run(partition).await;
        });

        let snapshot = simulator.store.snapshot().remove(&agent.id).unwrap();
        assert_eq!(snapshot.stalled, None);
        assert_eq!(hooks.executions("call"), [true]);
        assert_matches!(
            &snapshot.events[2].payload,
            EventPayload::ToolResult(result)
                if result.call_id == "call".into() && result.output == text("done")
        );
        assert_eq!(
            snapshot.events.last().unwrap().payload,
            EventPayload::TurnEnd(TurnEnd::Completed)
        );
    }
}

#[test]
fn run_allows_a_detached_call_to_suspend_without_a_time_on_retry() {
    for seed in 0..10 {
        println!("seed: {seed}");

        let scheduler = Scheduler::new(seed);
        scheduler.disable_faults();
        let mut simulator = Simulator::new(&scheduler, seed);
        let partition = simulator.store.add_partition();
        let Some(tool) = simulator.tools.tool_names().first().cloned() else {
            continue;
        };
        let agent = agent(simulator.roles.role_names()[0].clone());
        add_tools(&mut simulator, &agent, [("tool", &tool)]);
        let mut hooks = Hooks::new(&simulator, |_, _| false);
        hooks.endings.insert(
            "call".into(),
            vec![Ending::IncompleteAfterDetach, Ending::Suspended(None)],
        );

        scheduler.run(async {
            start_turn(
                &simulator,
                partition,
                &agent,
                [tool_call("call", "tool", false)],
            )
            .await;
            hooks.run(partition).await;
        });

        let snapshot = simulator.store.snapshot().remove(&agent.id).unwrap();
        assert_eq!(hooks.executions("call"), [false, true]);
        assert_eq!(snapshot.stalled, None);
        assert_eq!(
            snapshot.unresolved_tool_calls[&"call".into()].suspension,
            Some(ToolCallSuspension::Indefinite)
        );
        assert_eq!(
            snapshot.events.last().unwrap().payload,
            EventPayload::TurnEnd(TurnEnd::Completed)
        );
    }
}

#[test]
fn run_waits_for_blocking_tool_calls_until_their_time_passes() {
    for seed in 0..10 {
        println!("seed: {seed}");

        let scheduler = Scheduler::new(seed);
        scheduler.disable_faults();
        let mut simulator = Simulator::new(&scheduler, seed);
        let partition = simulator.store.add_partition();
        let Some(tool) = simulator.tools.tool_names().first().cloned() else {
            continue;
        };
        let agent = agent(simulator.roles.role_names()[0].clone());
        add_tools(&mut simulator, &agent, [("tool", &tool)]);
        let hooks = Hooks::new(&simulator, |_, _| false).suspending("call", [1_000]);

        scheduler.run(async {
            start_turn(
                &simulator,
                partition,
                &agent,
                [tool_call("call", "tool", false)],
            )
            .await;
            hooks.run(partition).await;
        });
        let suspended = simulator.store.snapshot().remove(&agent.id).unwrap();

        simulator.store.wake_tool_calls(999.into());
        scheduler.run(hooks.run(partition));
        let early = simulator.store.snapshot().remove(&agent.id).unwrap();

        simulator.store.wake_tool_calls(1_000.into());
        scheduler.run(hooks.run(partition));

        let snapshot = simulator.store.snapshot().remove(&agent.id).unwrap();
        assert_eq!(suspended.events.len(), 2);
        assert_eq!(
            suspended.unresolved_tool_calls[&"call".into()].suspension,
            Some(ToolCallSuspension::Until(1_000.into()))
        );
        assert_eq!(early, suspended);
        assert_matches!(
            &snapshot.events[2].payload,
            EventPayload::ToolResult(result) if result.call_id == "call".into()
        );
        assert_eq!(
            snapshot.events.last().unwrap().payload,
            EventPayload::TurnEnd(TurnEnd::Completed)
        );
        assert_eq!(hooks.executions("call"), [false, false]);
    }
}

#[test]
fn run_wakes_suspended_tool_calls_of_agents_it_has_left_idle() {
    for seed in 0..10 {
        println!("seed: {seed}");

        let scheduler = Scheduler::new(seed);
        scheduler.disable_faults();
        scheduler.disable_suspensions();
        let mut simulator = Simulator::new(&scheduler, seed);
        let partition = simulator.store.add_partition();
        let Some(tool) = simulator.tools.tool_names().first().cloned() else {
            continue;
        };
        let agent = agent(simulator.roles.role_names()[0].clone());
        add_tools(&mut simulator, &agent, [("tool", &tool)]);
        let hooks = Hooks::new(&simulator, |hold, log| {
            hold == Hold::Idle && log.executions.len() < 2
        })
        .suspending("call", [1_000]);

        scheduler.run(async {
            start_turn(
                &simulator,
                partition,
                &agent,
                [tool_call("call", "tool", false)],
            )
            .await;
            let wake = async {
                until(|| hooks.has_idled()).await;
                simulator.store.wake_tool_calls(1_000.into());
            };

            join(hooks.run(partition), wake).await;
        });

        let snapshot = simulator.store.snapshot().remove(&agent.id).unwrap();
        assert_eq!(
            snapshot.events.last().unwrap().payload,
            EventPayload::TurnEnd(TurnEnd::Completed)
        );
        assert_eq!(hooks.executions("call"), [false, false]);
    }
}

#[test]
fn run_continues_while_an_async_tool_call_is_suspended() {
    for seed in 0..10 {
        println!("seed: {seed}");

        let scheduler = Scheduler::new(seed);
        scheduler.disable_faults();
        let mut simulator = Simulator::new(&scheduler, seed);
        let partition = simulator.store.add_partition();
        let Some(tool) = simulator.tools.tool_names().first().cloned() else {
            continue;
        };
        let agent = agent(simulator.roles.role_names()[0].clone());
        add_tools(&mut simulator, &agent, [("tool", &tool)]);
        let hooks = Hooks::new(&simulator, |_, _| false).suspending("call", [1_000]);

        scheduler.run(async {
            start_turn(
                &simulator,
                partition,
                &agent,
                [tool_call("call", "tool", true)],
            )
            .await;
            hooks.run(partition).await;
        });
        let suspended = simulator.store.snapshot().remove(&agent.id).unwrap();
        let parked = is_parked(&simulator, &agent);

        simulator.store.wake_tool_calls(1_000.into());
        scheduler.run(hooks.run(partition));

        let snapshot = simulator.store.snapshot().remove(&agent.id).unwrap();
        let payloads = snapshot
            .events
            .iter()
            .map(|event| &event.payload)
            .collect::<Vec<_>>();
        assert!(parked);
        assert!(suspended.unresolved_tool_calls.contains_key(&"call".into()));
        assert_eq!(suspended.pending_messages, []);
        assert_matches!(
            payloads[suspended.events.len()],
            EventPayload::ToolResult(result) if result.call_id == "call".into()
        );
        assert_eq!(
            payloads.last(),
            Some(&&EventPayload::TurnEnd(TurnEnd::Completed))
        );
        assert_eq!(hooks.executions("call"), [false, false]);
    }
}

#[test]
fn run_can_suspend_a_detached_call_repeatedly() {
    for seed in 0..10 {
        println!("seed: {seed}");

        let scheduler = Scheduler::new(seed);
        scheduler.disable_faults();
        let mut simulator = Simulator::new(&scheduler, seed);
        let partition = simulator.store.add_partition();
        let Some(tool) = simulator.tools.tool_names().first().cloned() else {
            continue;
        };
        let agent = agent(simulator.roles.role_names()[0].clone());
        add_tools(&mut simulator, &agent, [("tool", &tool)]);
        let hooks = Hooks::new(&simulator, |_, _| false)
            .detaching(["call"])
            .suspending("call", [1_000, 2_000]);

        scheduler.run(async {
            start_turn(
                &simulator,
                partition,
                &agent,
                [tool_call("call", "tool", false)],
            )
            .await;
            hooks.run(partition).await;
        });
        simulator.store.wake_tool_calls(1_000.into());
        scheduler.run(hooks.run(partition));
        simulator.store.wake_tool_calls(2_000.into());
        scheduler.run(hooks.run(partition));

        let snapshot = simulator.store.snapshot().remove(&agent.id).unwrap();
        let detaches = snapshot
            .events
            .iter()
            .filter(|event| matches!(event.payload, EventPayload::ToolCallDetached(..)))
            .count();
        assert_eq!(detaches, 1);
        assert!(snapshot.events.iter().any(|event| {
            matches!(&event.payload, EventPayload::ToolResult(result) if result.call_id == "call".into())
        }));
        assert_eq!(hooks.executions("call"), [false, false, false]);
    }
}

#[test]
fn run_retries_woken_tool_calls_only_after_they_start() {
    for seed in 0..10 {
        println!("seed: {seed}");

        let scheduler = Scheduler::new(seed);
        scheduler.disable_faults();
        let mut simulator = Simulator::new(&scheduler, seed);
        let partition = simulator.store.add_partition();
        let Some(tool) = simulator.tools.tool_names().first().cloned() else {
            continue;
        };
        let agent = agent(simulator.roles.role_names()[0].clone());
        add_tools(&mut simulator, &agent, [("tool", &tool)]);
        simulator.tools.set_error(&tool, Some(Recovery::Never));
        let hooks = Hooks::new(&simulator, |_, _| false).suspending("call", [0]);

        scheduler.run(async {
            start_turn(
                &simulator,
                partition,
                &agent,
                [tool_call("call", "tool", false)],
            )
            .await;
            hooks.run(partition).await;
        });

        let stalled = simulator.store.snapshot().remove(&agent.id).unwrap();
        assert_eq!(
            stalled.stalled,
            Some(StallReason::ToolError { tool: tool.clone() })
        );

        simulator.tools.set_error(&tool, None);
        scheduler.run(async {
            simulator
                .store
                .resume_agent("resume", agent.id)
                .await
                .unwrap();

            hooks.run(partition).await;
        });

        let snapshot = simulator.store.snapshot().remove(&agent.id).unwrap();
        assert_eq!(
            snapshot.events.last().unwrap().payload,
            EventPayload::TurnEnd(TurnEnd::Completed)
        );
        assert_eq!(hooks.executions("call"), [false, false, true]);
    }
}

#[test]
fn run_holds_woken_tool_calls_while_stalled() {
    for seed in 0..10 {
        println!("seed: {seed}");

        let scheduler = Scheduler::new(seed);
        scheduler.disable_faults();
        let mut simulator = Simulator::new(&scheduler, seed);
        let partition = simulator.store.add_partition();
        let Some(tool) = simulator.tools.tool_names().first().cloned() else {
            continue;
        };
        let agent = agent(simulator.roles.role_names()[0].clone());
        add_tools(&mut simulator, &agent, [("tool", &tool)]);
        let store = simulator.store.partition(partition);
        let hooks = Hooks::new(&simulator, |_, _| false).suspending("call", [1_000]);

        scheduler.run(async {
            start_turn(
                &simulator,
                partition,
                &agent,
                [tool_call("call", "tool", false)],
            )
            .await;
            hooks.run(partition).await;

            let state = store.agent_state(agent.id).await.unwrap().unwrap();
            store
                .stall(
                    agent.id,
                    state.latest_event,
                    state.stall_token,
                    &StallReason::ToolError { tool: tool.clone() },
                    None,
                )
                .await
                .unwrap();
        });
        simulator.store.wake_tool_calls(1_000.into());
        scheduler.run(hooks.run(partition));
        let held = hooks.executions("call");

        scheduler.run(async {
            simulator
                .store
                .resume_agent("resume", agent.id)
                .await
                .unwrap();

            hooks.run(partition).await;
        });

        let snapshot = simulator.store.snapshot().remove(&agent.id).unwrap();
        assert_eq!(held, [false]);
        assert_eq!(
            snapshot.events.last().unwrap().payload,
            EventPayload::TurnEnd(TurnEnd::Completed)
        );
        assert_eq!(hooks.executions("call"), [false, false]);
    }
}

#[test]
fn run_interrupts_suspended_tool_calls_like_running_ones() {
    for seed in 0..10 {
        println!("seed: {seed}");

        let scheduler = Scheduler::new(seed);
        scheduler.disable_faults();
        let mut simulator = Simulator::new(&scheduler, seed);
        let partition = simulator.store.add_partition();
        let Some(tool) = simulator.tools.tool_names().first().cloned() else {
            continue;
        };
        let agent = agent(simulator.roles.role_names()[0].clone());
        add_tools(&mut simulator, &agent, [("tool", &tool)]);
        let mut hooks = Hooks::new(&simulator, |_, _| false).suspending("blocking", [1_000]);
        hooks
            .endings
            .insert("async".into(), vec![Ending::Suspended(None)]);
        let calls = [
            tool_call("blocking", "tool", false),
            tool_call("async", "tool", true),
        ];

        scheduler.run(async {
            start_turn(&simulator, partition, &agent, calls).await;
            hooks.run(partition).await;
            simulator
                .store
                .interrupt_agent("interrupt", agent.id, false, None)
                .await
                .unwrap();

            hooks.run(partition).await;
        });
        let interrupted = simulator.store.snapshot().remove(&agent.id).unwrap();
        let spared = hooks.interruptions("async");

        scheduler.run(async {
            simulator
                .store
                .interrupt_tool_calls("cancel", agent.id, &["async".into()])
                .await
                .unwrap();

            hooks.run(partition).await;
        });

        let snapshot = simulator.store.snapshot().remove(&agent.id).unwrap();
        assert_matches!(
            &interrupted.events[2].payload,
            EventPayload::ToolResult(result) if result.call_id == "blocking".into()
        );
        assert_eq!(
            interrupted.events[3].payload,
            EventPayload::TurnEnd(TurnEnd::Interrupted)
        );
        let call = &interrupted.unresolved_tool_calls[&"async".into()];
        assert_eq!(call.suspension, Some(ToolCallSuspension::Indefinite));
        assert_eq!(spared, 0);
        assert_matches!(
            &snapshot.events[4].payload,
            EventPayload::ToolResult(result) if result.call_id == "async".into()
        );
        assert_eq!(hooks.executions("blocking"), [false]);
        assert_eq!(hooks.executions("async"), [false]);
        assert_eq!(hooks.interruptions("blocking"), 1);
        assert_eq!(hooks.interruptions("async"), 1);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hold<'a> {
    ToolCall(&'a ToolCallId),
    Detach(&'a ToolCallId),
    Error,
    Idle,
}

#[derive(Clone, Copy)]
enum Ending {
    Suspended(Option<Timestamp>),
    Output(&'static str),
    EndTurn,
    Incomplete,
    IncompleteAfterDetach,
}

#[derive(Default)]
struct Log {
    executions: Vec<(ToolCallId, bool)>,
    interruptions: Vec<ToolCallId>,
    completions: BTreeSet<ToolCallId>,
    errors: Vec<String>,
    backoff_errors: Vec<String>,
    has_idled: bool,
}

/// Simulated tools, error handling and idle handling that record tool calls and hold them, their
/// detaches, the handling of errors, or the end of idleness, while `is_held` returns true.
///
/// Calls with detaching IDs detach first. Calls with configured endings use them for their
/// first executions instead of the simulated tool.
struct Hooks<'a, 'sim, H> {
    simulator: &'a Simulator<'sim>,
    is_held: H,
    detaching: BTreeSet<ToolCallId>,
    endings: BTreeMap<ToolCallId, Vec<Ending>>,
    log: Mutex<Log>,
}

impl<'a, 'sim, H> Hooks<'a, 'sim, H>
where
    H: Fn(Hold<'_>, &Log) -> bool + Sync,
{
    fn new(simulator: &'a Simulator<'sim>, is_held: H) -> Self {
        Self {
            simulator,
            is_held,
            detaching: BTreeSet::new(),
            endings: BTreeMap::new(),
            log: Mutex::new(Log::default()),
        }
    }

    fn detaching<const N: usize>(mut self, call_ids: [&str; N]) -> Self {
        self.detaching = call_ids.into_iter().map(Into::into).collect();
        self
    }

    fn suspending<const N: usize>(mut self, call_id: &str, suspensions: [u64; N]) -> Self {
        let endings = suspensions
            .into_iter()
            .map(|time| Ending::Suspended(Some(time.into())))
            .collect();
        self.endings.insert(call_id.into(), endings);
        self
    }

    fn run(&self, partition: PartitionId) -> impl Future<Output = ()> {
        fleet_core::run(
            self,
            self,
            self.simulator.store.partition(partition),
            &self.simulator.roles,
            &self.simulator.models,
            self,
        )
    }

    fn is_completed(&self, call_id: &str) -> bool {
        self.log
            .lock()
            .expect("never poisoned")
            .completions
            .contains(&call_id.into())
    }

    fn executions(&self, call_id: &str) -> Vec<bool> {
        let log = self.log.lock().expect("never poisoned");
        log.executions
            .iter()
            .filter(|(id, _)| *id == call_id.into())
            .map(|(_, is_retry)| *is_retry)
            .collect()
    }

    fn has_idled(&self) -> bool {
        self.log.lock().expect("never poisoned").has_idled
    }

    fn interruptions(&self, call_id: &str) -> usize {
        let log = self.log.lock().expect("never poisoned");
        log.interruptions
            .iter()
            .filter(|id| **id == call_id.into())
            .count()
    }

    async fn hold(&self, hold: Hold<'_>) {
        until(|| !(self.is_held)(hold, &self.log.lock().expect("never poisoned"))).await;
    }
}

impl<H> Tools for Hooks<'_, '_, H>
where
    H: Fn(Hold<'_>, &Log) -> bool + Sync,
{
    type Error = ToolsSimulatorError;

    fn load(
        &self,
        tools: &[ToolName],
        toolkits: &[ToolkitName],
    ) -> impl Future<Output = Result<(Vec<Tool>, Vec<Toolkit>), Self::Error>> + Send {
        self.simulator.tools.load(tools, toolkits)
    }

    fn execute(
        &self,
        context: &ToolContext,
        is_retry: bool,
        input: &JsonObject,
    ) -> impl Stream<Item = Result<ToolEvent, Self::Error>> + Send {
        let call_id = &context.call_id;
        let mut log = self.log.lock().expect("never poisoned");
        let execution = log
            .executions
            .iter()
            .filter(|(id, _)| id == call_id)
            .count();
        let ending = self
            .endings
            .get(call_id)
            .and_then(|endings| endings.get(execution))
            .copied();
        log.executions.push((call_id.clone(), is_retry));
        drop(log);
        let detach = self.detaching.contains(call_id).then_some(async move {
            self.hold(Hold::Detach(call_id)).await;
            Ok(ToolEvent::Detached(text("Detached")))
        });
        let output = async move {
            match ending {
                Some(Ending::Suspended(until)) => return Some(Ok(ToolEvent::Suspended(until))),
                Some(Ending::Output(output)) => return Some(Ok(ToolEvent::Output(text(output)))),
                Some(Ending::EndTurn) => {
                    self.hold(Hold::ToolCall(call_id)).await;
                    return Some(Ok(ToolEvent::EndTurn(text("done"))));
                }
                Some(Ending::Incomplete) => return None,
                Some(Ending::IncompleteAfterDetach) => {
                    return Some(Ok(ToolEvent::Detached(text("Detached"))));
                }
                None => {}
            }

            let mut events = pin!(self.simulator.tools.execute(context, is_retry, input));
            let output = loop {
                match events
                    .next()
                    .await
                    .expect("simulated tools end with an output")
                {
                    Ok(ToolEvent::Detached(_)) => {}
                    Ok(ToolEvent::Suspended(_)) => unreachable!("simulated tools do not suspend"),
                    Ok(event @ (ToolEvent::Output(_) | ToolEvent::EndTurn(_))) => break Ok(event),
                    Err(error) => break Err(error),
                }
            };
            self.hold(Hold::ToolCall(call_id)).await;
            self.log
                .lock()
                .expect("never poisoned")
                .completions
                .insert(call_id.clone());
            Some(output)
        };

        stream::iter(detach)
            .then(|detach| detach)
            .chain(stream::once(output).filter_map(future::ready))
    }

    fn interrupt(
        &self,
        context: &ToolContext,
        input: &JsonObject,
    ) -> impl Future<Output = Result<ToolOutput, Self::Error>> + Send {
        self.log
            .lock()
            .expect("never poisoned")
            .interruptions
            .push(context.call_id.clone());
        self.simulator.tools.interrupt(context, input)
    }

    fn unknown_tool_output(
        &self,
        agent_id: AgentId,
        call: &ToolCall,
    ) -> impl Future<Output = Result<ToolOutput, Self::Error>> + Send {
        self.simulator.tools.unknown_tool_output(agent_id, call)
    }
}

impl<H> ErrorHandler for Hooks<'_, '_, H>
where
    H: Fn(Hold<'_>, &Log) -> bool + Sync,
{
    fn handle_error<E>(&self, error: E) -> impl Future<Output = ()> + Send
    where
        E: core::error::Error,
    {
        let source = error.source().expect("runtime errors have a source");
        self.log
            .lock()
            .expect("never poisoned")
            .errors
            .push(source.to_string());
        let handled = self.simulator.error_handler.handle_error(error);

        async move {
            self.hold(Hold::Error).await;
            handled.await;
        }
    }

    fn handle_error_with_backoff<E>(
        &self,
        error: E,
        retries: u32,
    ) -> impl Future<Output = ()> + Send
    where
        E: core::error::Error,
    {
        let source = error.source().expect("runtime errors have a source");
        self.log
            .lock()
            .expect("never poisoned")
            .backoff_errors
            .push(source.to_string());
        self.simulator
            .error_handler
            .handle_error_with_backoff(error, retries)
    }
}

impl<H> IdleHandler for Hooks<'_, '_, H>
where
    H: Fn(Hold<'_>, &Log) -> bool + Sync,
{
    fn on_idle(&self) -> impl Future<Output = ()> + Send {
        self.log.lock().expect("never poisoned").has_idled = true;
        let idle = self.simulator.idle_handler.on_idle();

        async move {
            self.hold(Hold::Idle).await;
            idle.await;
        }
    }
}

fn add_tools<'a>(
    simulator: &mut Simulator<'_>,
    agent: &Agent,
    tools: impl IntoIterator<Item = (&'a str, &'a ToolName)>,
) -> ModelName {
    let mut role = simulator
        .roles
        .role(&agent.role.name)
        .expect("role exists")
        .clone();

    for (alias, tool) in tools {
        let tool = RoleTool {
            tool: Configured {
                name: tool.clone(),
                config: JsonObject::new(),
            },
            is_hidden: false,
        };
        role.tools.insert(alias.into(), tool);
    }

    let model = role.model.name.clone();
    simulator.roles.insert(role);
    model
}

fn text(text: &str) -> ToolOutput {
    ToolOutput {
        content: vec![ContentBlock::Text(text.into())],
        structured_content: None,
        is_error: false,
    }
}

fn tool_call(id: &str, alias: &str, is_async: bool) -> ModelOutput {
    ModelOutput::ToolCall(ToolCall {
        id: id.into(),
        tool: ToolKey::Tool(alias.into()),
        is_async,
        input: JsonObject::from_iter([("input".into(), "input".into())]),
    })
}

fn response_for(output: impl IntoIterator<Item = ModelOutput>) -> ModelResponse {
    ModelResponse {
        output: output.into_iter().collect(),
        usage: ModelUsage {
            input: 1,
            output: 1,
            cache_read: 0,
            cache_write: 0,
            context: 2,
        },
        provenance: ModelProvenance {
            provider_id: "provider".into(),
            model_id: "model".into(),
        },
        continuation_token: None,
    }
}

/// Answers a first message with the given output and, if that ends the turn, sends another.
async fn start_turn(
    simulator: &Simulator<'_>,
    partition: PartitionId,
    agent: &Agent,
    output: impl IntoIterator<Item = ModelOutput>,
) {
    let store = simulator.store.partition(partition);
    let response = response_for(output);
    let ends_turn = !response
        .output
        .iter()
        .any(|output| matches!(output, ModelOutput::ToolCall(call) if !call.is_async));

    simulator
        .store
        .create_agent("create", agent, Some(&message(0, MessageMode::Queue)))
        .await
        .expect("agent is created");
    store
        .consume_messages(agent.id, None, true)
        .await
        .expect("message is consumed");
    store
        .append_model_response(agent.id, 0.into(), ends_turn, &response)
        .await
        .expect("response is appended");

    if ends_turn {
        simulator
            .store
            .send_message("send", agent.id, &message(1, MessageMode::Queue))
            .await
            .expect("message is sent");
    }
}

fn until(condition: impl Fn() -> bool) -> impl Future<Output = ()> {
    future::poll_fn(move |cx| {
        if condition() {
            Poll::Ready(())
        } else {
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    })
}

fn has_event(
    simulator: &Simulator<'_>,
    agent: &Agent,
    is_match: impl Fn(&EventPayload) -> bool,
) -> bool {
    simulator
        .store
        .snapshot()
        .get(&agent.id)
        .is_some_and(|snapshot| snapshot.events.iter().any(|event| is_match(&event.payload)))
}

fn is_stalled(simulator: &Simulator<'_>, agent: &Agent) -> bool {
    simulator
        .store
        .snapshot()
        .get(&agent.id)
        .is_some_and(|snapshot| snapshot.stalled.is_some())
}

fn is_parked(simulator: &Simulator<'_>, agent: &Agent) -> bool {
    simulator
        .store
        .snapshot()
        .get(&agent.id)
        .is_some_and(|snapshot| {
            snapshot.parked_at == snapshot.events.last().map(|event| event.cursor)
        })
}
