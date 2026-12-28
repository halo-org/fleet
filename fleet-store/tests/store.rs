//! Tests for persistent store operations.

use core::{assert_matches, pin::pin};
use fleet_core::{
    Agent, AgentId, ClientStore as _, Compaction, Configured, ContentBlock, EventPayload,
    JsonObject, Message, MessageMode, MessageOrigin, ModelInput, ModelOutput, ModelProvenance,
    ModelProviderToolCall, ModelReasoning, ModelRefusal, ModelResponse, ModelUsage,
    RuntimeStore as _, StallReason, ToolCall, ToolKey, ToolOutput, ToolResult, TurnEnd, Wake,
};
use fleet_store::{Store, StoreError, TurnEndIntent};
use futures_util::{FutureExt as _, StreamExt as _, TryStreamExt as _};
use serde_json::json;
use std::collections::BTreeSet;

#[path = "store/turn_end.rs"]
mod turn_end;

fn agent() -> Agent {
    Agent {
        id: u128::MAX.into(),
        role: Configured {
            name: "assistant".into(),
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

fn response(output: Vec<ModelOutput>) -> ModelResponse {
    ModelResponse {
        output,
        usage: ModelUsage {
            input: 8,
            output: 4,
            cache_read: 2,
            cache_write: 1,
            context: 9,
        },
        provenance: ModelProvenance {
            provider_id: "provider".into(),
            model_id: "model".into(),
        },
        continuation_token: Some("continuation".into()),
    }
}

fn tool_call(id: &str, is_async: bool) -> ToolCall {
    ToolCall {
        id: id.into(),
        tool: ToolKey::Tool("shell".into()),
        is_async,
        input: JsonObject::new(),
    }
}

fn tool_result(id: &str) -> ToolResult {
    ToolResult {
        call_id: id.into(),
        output: ToolOutput {
            content: vec![ContentBlock::Text("Done".into())],
            structured_content: None,
            is_error: false,
        },
    }
}

#[test]
fn open_preserves_records_and_idempotency() {
    let path = std::env::temp_dir().join(format!("fleet-store-{}.redb", std::process::id()));
    let agent = agent();
    let message = message(u128::MAX, MessageMode::Steer);
    let response = response(vec![
        ModelOutput::Reasoning(ModelReasoning {
            content: Some("Thinking".into()),
            redacted_content: Some("opaque".into()),
            attestation: Some("signature".into()),
        }),
        ModelOutput::Opaque("replay data".into()),
        ModelOutput::ProviderToolCall(ModelProviderToolCall {
            call_id: "search-1".into(),
            name: "search".into(),
            content: Some("Found results".into()),
            payload: "opaque call".into(),
        }),
        ModelOutput::Text("Hello".into()),
        ModelOutput::ToolCall(tool_call("async", true)),
    ]);

    futures_executor::block_on(async {
        {
            let store = Store::open(&path).unwrap();
            store
                .create_agent("create", &agent, Some(&message))
                .await
                .unwrap();
            store.consume_messages(agent.id, None, true).await.unwrap();
            store
                .append_model_response(agent.id, 0.into(), true, &response)
                .await
                .unwrap();
            let prepared = store
                .prepare_tool_call(agent.id, &"async".into())
                .await
                .unwrap();
            assert!(!prepared);
        }

        let store = Store::open(&path).unwrap();
        store
            .create_agent("create", &agent, Some(&message))
            .await
            .unwrap();
        let prepared = store
            .prepare_tool_call(agent.id, &"async".into())
            .await
            .unwrap();
        assert!(prepared);
        let stored_agent = store.agent(agent.id).await.unwrap().unwrap();
        assert_eq!(stored_agent, agent);
        let events = store
            .events(agent.id, 2.into(), None)
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        assert_eq!(events.len(), 3);
        assert_eq!(events[1].payload, EventPayload::ModelResponse(response));
        assert_eq!(
            events[2].payload,
            EventPayload::Input(message.id, message.origin, message.content)
        );

        let error = store
            .prepare_tool_call(agent.id, &"search-1".into())
            .await
            .unwrap_err();
        assert_matches!(error, StoreError::Conflict(_));

        let mut wakes = pin!(store.wakes());
        let wake = wakes.next().await.unwrap().unwrap();
        assert_eq!(wake, Wake::Reconcile(agent.id));
        let wake = wakes.next().await.unwrap().unwrap();
        assert_eq!(wake, Wake::Idle);
    });

    std::fs::remove_file(path).unwrap();
}

#[test]
fn open_preserves_message_origins_and_compacted_turn_ends() {
    let path =
        std::env::temp_dir().join(format!("fleet-store-origins-{}.redb", std::process::id()));
    let agent = agent();
    let origin = MessageOrigin::ToolCall("monitor".into());
    let message = Message {
        origin: origin.clone(),
        ..message(1, MessageMode::Queue)
    };
    let response = response(vec![]);
    let compaction = Compaction {
        last_event: 0.into(),
        input: vec![
            ModelInput::TurnEnd(TurnEnd::Completed),
            ModelInput::User(origin.clone(), message.content.clone()),
            ModelInput::TurnEnd(TurnEnd::Refused(ModelRefusal {
                message: "Request declined.".into(),
                provenance: response.provenance,
                usage: Some(response.usage),
            })),
            ModelInput::User(MessageOrigin::Client, message.content.clone()),
            ModelInput::TurnEnd(TurnEnd::Interrupted),
        ],
        pending_tool_calls: vec![],
        usage: response.usage,
    };

    futures_executor::block_on(async {
        {
            let store = Store::open(&path).unwrap();
            store.create_agent("create", &agent, None).await.unwrap();
            store
                .send_message("send", agent.id, &message)
                .await
                .unwrap();
        }
        {
            let store = Store::open(&path).unwrap();
            store.consume_messages(agent.id, None, true).await.unwrap();
            store.park(agent.id, Some(0.into())).await.unwrap();
            store
                .append_compaction(agent.id, 0.into(), &compaction)
                .await
                .unwrap();
        }

        let store = Store::open(&path).unwrap();
        let events = store
            .events(agent.id, 1.into(), None)
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        assert_eq!(
            events[1].payload,
            EventPayload::Input(message.id, origin, message.content)
        );
        assert_eq!(events[0].payload, EventPayload::Compaction(compaction));
    });

    std::fs::remove_file(path).unwrap();
}

async fn start_calls(store: &Store, calls: &[(&str, bool)]) -> AgentId {
    let agent = agent();
    let id = agent.id;
    let output = calls
        .iter()
        .map(|(name, background)| ModelOutput::ToolCall(tool_call(name, *background)))
        .collect();
    store
        .create_agent("create", &agent, Some(&message(0, MessageMode::Queue)))
        .await
        .expect("agent created");
    store
        .consume_messages(id, None, true)
        .await
        .expect("input consumed");
    store
        .append_model_response(id, 0.into(), false, &response(output))
        .await
        .expect("calls appended");
    id
}

async fn call_events(store: &Store, id: AgentId) -> Vec<EventPayload> {
    let latest = store
        .agent_state(id)
        .await
        .expect("state loaded")
        .expect("agent exists")
        .latest_event
        .expect("turn started");
    let mut tail = store
        .events(id, latest, Some(1.into()))
        .map_ok(|event| event.payload)
        .try_collect::<Vec<_>>()
        .await
        .expect("events loaded");
    tail.reverse();
    tail
}

#[test]
fn tool_end_survives_reopen_and_rejects_late_results() {
    futures_executor::block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("turn.redb");
        let store = Store::open(&path).unwrap();
        let id = start_calls(&store, &[("a", false)]).await;
        let result = tool_result("a");
        store
            .turn_end_access(id, "a".into())
            .request(1)
            .await
            .unwrap();
        drop(store.append_tool_result(id, &result).now_or_never());
        drop(store);

        let store = Store::open(&path).unwrap();
        let duplicate = store.append_tool_result(id, &result).await.unwrap_err();
        assert_matches!(duplicate, StoreError::Conflict(_));
        let stale = store
            .append_model_response(id, 2.into(), true, &response(vec![]))
            .await
            .unwrap_err();
        assert_matches!(stale, StoreError::Conflict(_));
        let tail = call_events(&store, id).await;
        assert_eq!(
            tail,
            [
                EventPayload::ToolResult(result),
                EventPayload::TurnEnd(TurnEnd::ToolRequested)
            ]
        );
        #[cfg(feature = "notifications")]
        assert_eq!(store.next_notification().await.unwrap(), None);
    });
}

#[test]
fn tool_end_checks_messages_and_interrupts_at_commit() {
    use EventPayload::{Input, ToolCallDetached, ToolResult, TurnEnd as End};

    futures_executor::block_on(async {
        for case in [
            "queue",
            "own queue",
            "steer",
            "agent interrupt",
            "call interrupt",
            "error",
            "detach",
        ] {
            let store = Store::memory().unwrap();
            let id = start_calls(&store, &[("a", false)]).await;
            let mut result = tool_result("a");
            let access = store.turn_end_access(id, "a".into());
            assert_eq!(access.request(1).await.unwrap(), TurnEndIntent::Requested);
            match case {
                "agent interrupt" => store
                    .interrupt_agent("stop", id, false, None)
                    .await
                    .unwrap(),
                "call interrupt" => store
                    .interrupt_tool_calls("stop", id, &["a".into()])
                    .await
                    .unwrap(),
                "error" => result.output.is_error = true,
                "detach" => store
                    .detach_tool_call(id, &result.call_id, &result.output)
                    .await
                    .unwrap(),
                _ => {
                    let mut input = message(1, MessageMode::Queue);
                    if case == "own queue" {
                        input.origin = MessageOrigin::ToolCall("a".into());
                    }
                    if case == "steer" {
                        input.mode = MessageMode::Steer;
                    }
                    store.send_message("send", id, &input).await.unwrap();
                }
            }
            if matches!(case, "agent interrupt" | "call interrupt" | "detach") {
                assert_matches!(
                    access.request(2).await.unwrap_err(),
                    StoreError::ScopeClosed
                );
                assert_matches!(
                    access.withdraw(1).await.unwrap_err(),
                    StoreError::ScopeClosed
                );
            }
            store.append_tool_result(id, &result).await.unwrap();
            let tail = call_events(&store, id).await;
            match case {
                "queue" => assert_matches!(
                    tail.as_slice(),
                    [ToolResult(_), End(TurnEnd::ToolRequested)]
                ),
                "own queue" => assert_matches!(tail.as_slice(), [Input(..), ToolResult(_)]),
                "detach" => assert_matches!(tail.as_slice(), [ToolCallDetached(..), ToolResult(_)]),
                _ => assert_eq!(tail, [ToolResult(result)]),
            }
            if case == "agent interrupt" {
                store
                    .settle_interrupt(id, Some(2.into()), &[])
                    .await
                    .unwrap();
                let tail = call_events(&store, id).await;
                assert_matches!(tail.as_slice(), [ToolResult(_), End(TurnEnd::Interrupted)]);
            }
        }
    });
}

#[test]
fn tool_end_depends_on_commit_order_only_for_background_work() {
    use EventPayload::{ToolResult, TurnEnd as End};

    futures_executor::block_on(async {
        for background in [false, true] {
            for order in [["a", "b"], ["b", "a"]] {
                let store = Store::memory().unwrap();
                let id = start_calls(&store, &[("a", false), ("b", background)]).await;
                store
                    .turn_end_access(id, "a".into())
                    .request(1)
                    .await
                    .unwrap();
                let sibling = store.turn_end_access(id, "b".into());
                if background {
                    assert_matches!(
                        sibling.request(1).await.unwrap_err(),
                        StoreError::ScopeClosed
                    );
                } else {
                    sibling.request(1).await.unwrap();
                }
                for name in order {
                    store
                        .append_tool_result(id, &tool_result(name))
                        .await
                        .unwrap();
                }
                let tail = call_events(&store, id).await;
                if background && order[0] == "a" {
                    assert_matches!(
                        tail.as_slice(),
                        [ToolResult(_), End(TurnEnd::ToolRequested), ToolResult(_)]
                    );
                } else {
                    assert_matches!(tail.as_slice(), [ToolResult(_), ToolResult(_)]);
                }
            }
        }
    });
}

#[test]
fn append_tool_result_preserves_structured_content() {
    let store = Store::memory().unwrap();
    let agent = agent();
    let message = message(1, MessageMode::Steer);
    let results = [
        None,
        Some(json!({
            "ok": true,
        })),
        Some(json!(["a", "b"])),
        Some(json!("done")),
        Some(json!(1.5)),
        Some(json!(false)),
        Some(json!(null)),
    ]
    .into_iter()
    .enumerate()
    .map(|(index, structured_content)| ToolResult {
        call_id: index.to_string().into(),
        output: ToolOutput {
            content: vec![],
            structured_content,
            is_error: false,
        },
    })
    .collect::<Vec<_>>();
    let response = response(
        results
            .iter()
            .map(|result| ModelOutput::ToolCall(tool_call(result.call_id.as_ref(), true)))
            .collect(),
    );

    futures_executor::block_on(async {
        store
            .create_agent("create", &agent, Some(&message))
            .await
            .unwrap();
        store.consume_messages(agent.id, None, true).await.unwrap();
        store
            .append_model_response(agent.id, 0.into(), false, &response)
            .await
            .unwrap();
        for result in &results {
            store.append_tool_result(agent.id, result).await.unwrap();
        }

        let events = store
            .events(agent.id, 8.into(), Some(1.into()))
            .map_ok(|event| event.payload)
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        assert_eq!(
            events,
            results
                .into_iter()
                .rev()
                .map(EventPayload::ToolResult)
                .collect::<Vec<_>>()
        );
    });
}

#[test]
fn consume_messages_prioritizes_steering_and_preserves_queue_order() {
    let store = Store::memory().unwrap();
    let agent = agent();
    let queued_a = message(1, MessageMode::Queue);
    let queued_b = message(2, MessageMode::Queue);
    let steering_a = message(3, MessageMode::Steer);
    let steering_b = message(4, MessageMode::Steer);

    futures_executor::block_on(async {
        store
            .create_agent("create", &agent, Some(&queued_a))
            .await
            .unwrap();
        store
            .send_message("steer-a", agent.id, &steering_a)
            .await
            .unwrap();
        store
            .send_message("queue", agent.id, &queued_b)
            .await
            .unwrap();
        store
            .send_message("steer-b", agent.id, &steering_b)
            .await
            .unwrap();
        let error = store
            .consume_messages(agent.id, Some(0.into()), true)
            .await
            .unwrap_err();
        assert_matches!(error, StoreError::Conflict(_));
        let state = store.agent_state(agent.id).await.unwrap().unwrap();
        assert!(state.has_pending_messages);

        let consumed = store.consume_messages(agent.id, None, true).await.unwrap();
        assert!(consumed);
        let state = store.agent_state(agent.id).await.unwrap().unwrap();
        assert!(state.has_pending_messages);
        let consumed = store
            .consume_messages(agent.id, Some(1.into()), false)
            .await
            .unwrap();
        assert!(!consumed);
        let consumed = store
            .consume_messages(agent.id, Some(1.into()), true)
            .await
            .unwrap();
        assert!(consumed);
        let consumed = store
            .consume_messages(agent.id, Some(2.into()), true)
            .await
            .unwrap();
        assert!(consumed);
        let state = store.agent_state(agent.id).await.unwrap().unwrap();
        assert!(!state.has_pending_messages);
        let consumed = store
            .consume_messages(agent.id, Some(3.into()), true)
            .await
            .unwrap();
        assert!(!consumed);
        let events = store
            .events(agent.id, 3.into(), None)
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        let inputs = events
            .into_iter()
            .map(|event| event.payload)
            .collect::<Vec<_>>();
        assert_eq!(
            inputs,
            vec![
                EventPayload::Input(queued_b.id, queued_b.origin, queued_b.content),
                EventPayload::Input(queued_a.id, queued_a.origin, queued_a.content),
                EventPayload::Input(steering_b.id, steering_b.origin, steering_b.content),
                EventPayload::Input(steering_a.id, steering_a.origin, steering_a.content),
            ]
        );
    });
}

#[test]
fn append_model_response_rejects_duplicate_calls_atomically() {
    let store = Store::memory().unwrap();
    let agent = agent();
    let message = message(1, MessageMode::Steer);
    let call = tool_call("sync", false);
    let invalid = response(vec![
        ModelOutput::ToolCall(call.clone()),
        ModelOutput::ToolCall(call.clone()),
    ]);
    let valid = response(vec![ModelOutput::ToolCall(call)]);

    futures_executor::block_on(async {
        store
            .create_agent("create", &agent, Some(&message))
            .await
            .unwrap();
        store.consume_messages(agent.id, None, true).await.unwrap();
        let error = store
            .append_model_response(agent.id, 0.into(), false, &invalid)
            .await
            .unwrap_err();
        assert_matches!(error, StoreError::Conflict(_));
        let state = store.agent_state(agent.id).await.unwrap().unwrap();
        assert_eq!(state.latest_event, Some(0.into()));

        store
            .append_model_response(agent.id, 0.into(), false, &valid)
            .await
            .unwrap();
        let error = store
            .append_model_response(agent.id, 1.into(), true, &response(vec![]))
            .await
            .unwrap_err();
        assert_matches!(error, StoreError::Conflict(_));
        store
            .append_tool_result(agent.id, &tool_result("sync"))
            .await
            .unwrap();
        let error = store
            .append_tool_result(agent.id, &tool_result("sync"))
            .await
            .unwrap_err();
        assert_matches!(error, StoreError::Conflict(_));
        store
            .append_model_response(agent.id, 2.into(), true, &response(vec![]))
            .await
            .unwrap();
    });
}

#[test]
fn append_compaction_validates_calls_at_its_boundary() {
    let store = Store::memory().unwrap();
    let agent = agent();
    let message = message(1, MessageMode::Steer);
    let call = tool_call("async", true);
    let response = response(vec![ModelOutput::ToolCall(call.clone())]);
    let tick = from_call(2, "async");
    let compaction = Compaction {
        last_event: 2.into(),
        input: vec![ModelInput::User(tick.origin.clone(), tick.content.clone())],
        pending_tool_calls: vec![call],
        usage: response.usage,
    };

    futures_executor::block_on(async {
        store
            .create_agent("create", &agent, Some(&message))
            .await
            .unwrap();
        store.consume_messages(agent.id, None, true).await.unwrap();
        store
            .append_model_response(agent.id, 0.into(), false, &response)
            .await
            .unwrap();
        store.send_message("tick", agent.id, &tick).await.unwrap();
        store
            .append_tool_result(agent.id, &tool_result("async"))
            .await
            .unwrap();
        store.park(agent.id, Some(3.into())).await.unwrap();
        store
            .append_compaction(agent.id, 3.into(), &compaction)
            .await
            .unwrap();
        let state = store.agent_state(agent.id).await.unwrap().unwrap();
        assert_eq!(state.latest_event, Some(4.into()));
        assert_eq!(state.parked_at, state.latest_event);

        let invalid = Compaction {
            pending_tool_calls: vec![],
            ..compaction
        };
        let error = store
            .append_compaction(agent.id, 4.into(), &invalid)
            .await
            .unwrap_err();
        assert_matches!(error, StoreError::Conflict(_));
    });
}

#[test]
fn detached_result_consumes_only_its_pending_messages_in_queue_order() {
    let store = Store::memory().unwrap();
    let agent = agent();
    let id = agent.id;
    let calls = response(vec![
        ModelOutput::ToolCall(tool_call("task", false)),
        ModelOutput::ToolCall(tool_call("other", true)),
    ]);
    let mut result = tool_result("task");
    result.output.is_error = true;
    let edited = vec![ContentBlock::Text("tick 5".into())];

    futures_executor::block_on(async {
        store
            .create_agent("create", &agent, Some(&message(1, MessageMode::Queue)))
            .await
            .unwrap();
        store.consume_messages(id, None, true).await.unwrap();
        store
            .append_model_response(id, 0.into(), false, &calls)
            .await
            .unwrap();
        store
            .detach_tool_call(id, &"task".into(), &tool_result("task").output)
            .await
            .unwrap();
        for message in [
            from_call(2, "task"),
            from_call(3, "other"),
            message(4, MessageMode::Queue),
            from_call(5, "task"),
            from_call(6, "task"),
            message(7, MessageMode::Steer),
        ] {
            store
                .send_message(&format!("send {}", message.id), id, &message)
                .await
                .unwrap();
        }
        store
            .move_message("move", id, 5.into(), Some(2.into()))
            .await
            .unwrap();
        store
            .edit_message("edit", id, 2.into(), &edited)
            .await
            .unwrap();
        store
            .withdraw_message("withdraw", id, 6.into())
            .await
            .unwrap();

        store.append_tool_result(id, &result).await.unwrap();
        let events = store
            .events(id, 5.into(), Some(2.into()))
            .map_ok(|event| event.payload)
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        let origin = MessageOrigin::ToolCall("task".into());
        assert_eq!(
            events,
            [
                EventPayload::ToolResult(result),
                EventPayload::Input(2.into(), origin.clone(), edited),
                EventPayload::Input(5.into(), origin, from_call(5, "task").content),
            ]
        );
        store
            .send_message("send 2", id, &from_call(2, "task"))
            .await
            .unwrap();
        let late = store
            .send_message("late", id, &from_call(8, "task"))
            .await
            .unwrap_err();
        assert_matches!(late, StoreError::Conflict(_));
        let edit = store
            .edit_message("late edit", id, 2.into(), &[])
            .await
            .unwrap_err();
        assert_matches!(edit, StoreError::MessageNotPending);
        assert_eq!(message_ids(&consume_all(&store, id).await), [7, 4, 3]);
    });
}

#[test]
fn detach_tool_call_unblocks_synchronous_calls_once() {
    let store = Store::memory().unwrap();
    let agent = agent();
    let message = message(1, MessageMode::Steer);
    let calls = response(vec![
        ModelOutput::ToolCall(tool_call("sync", false)),
        ModelOutput::ToolCall(tool_call("async", true)),
    ]);
    let detach = tool_result("sync").output;
    let compaction = |last_event: u128, is_async| Compaction {
        last_event: last_event.into(),
        input: vec![],
        pending_tool_calls: vec![tool_call("async", true), tool_call("sync", is_async)],
        usage: calls.usage,
    };

    futures_executor::block_on(async {
        store
            .create_agent("create", &agent, Some(&message))
            .await
            .unwrap();
        store.consume_messages(agent.id, None, true).await.unwrap();
        store
            .append_model_response(agent.id, 0.into(), false, &calls)
            .await
            .unwrap();
        store
            .detach_tool_call(agent.id, &"async".into(), &detach)
            .await
            .unwrap();
        let blocked = store
            .append_model_response(agent.id, 1.into(), false, &response(vec![]))
            .await
            .unwrap_err();
        store
            .detach_tool_call(agent.id, &"sync".into(), &detach)
            .await
            .unwrap();
        store
            .detach_tool_call(agent.id, &"sync".into(), &tool_result("again").output)
            .await
            .unwrap();
        let prepared = [
            store
                .prepare_tool_call(agent.id, &"sync".into())
                .await
                .unwrap(),
            store
                .prepare_tool_call(agent.id, &"async".into())
                .await
                .unwrap(),
        ];
        let synchronous = store
            .append_compaction(agent.id, 2.into(), &compaction(1, false))
            .await
            .unwrap_err();
        store
            .append_compaction(agent.id, 2.into(), &compaction(2, true))
            .await
            .unwrap();
        store
            .append_model_response(agent.id, 3.into(), true, &response(vec![]))
            .await
            .unwrap();
        store
            .append_tool_result(agent.id, &tool_result("sync"))
            .await
            .unwrap();
        let resolved = store
            .detach_tool_call(agent.id, &"sync".into(), &detach)
            .await
            .unwrap_err();
        let events = store
            .events(agent.id, 6.into(), None)
            .try_collect::<Vec<_>>()
            .await
            .unwrap();

        assert_matches!(blocked, StoreError::Conflict(_));
        assert_eq!(prepared, [false, false]);
        assert_matches!(synchronous, StoreError::Conflict(_));
        assert_matches!(resolved, StoreError::Conflict(_));
        assert_eq!(events.len(), 7);
        assert_eq!(
            events[4].payload,
            EventPayload::ToolCallDetached("sync".into(), detach)
        );
    });
}

#[test]
fn detach_tool_call_wakes_agents_unless_calls_are_interrupted() {
    let store = Store::memory().unwrap();
    let agent = agent();
    let message = message(1, MessageMode::Steer);
    let calls = response(vec![
        ModelOutput::ToolCall(tool_call("sync", false)),
        ModelOutput::ToolCall(tool_call("cancelled", false)),
        ModelOutput::ToolCall(tool_call("interrupted", false)),
        ModelOutput::ToolCall(tool_call("async", true)),
        ModelOutput::ToolCall(tool_call("all", true)),
    ]);
    let detach = tool_result("sync").output;

    futures_executor::block_on(async {
        store
            .create_agent("create", &agent, Some(&message))
            .await
            .unwrap();
        store.consume_messages(agent.id, None, true).await.unwrap();
        store
            .append_model_response(agent.id, 0.into(), false, &calls)
            .await
            .unwrap();
        let mut wakes = pin!(store.wakes());
        while wakes.next().await.unwrap().unwrap() != Wake::Idle {}
        store
            .detach_tool_call(agent.id, &"sync".into(), &detach)
            .await
            .unwrap();
        let wake = wakes.next().await.unwrap().unwrap();
        store
            .interrupt_tool_calls("cancel", agent.id, &["cancelled".into()])
            .await
            .unwrap();
        let cancelled = store
            .detach_tool_call(agent.id, &"cancelled".into(), &detach)
            .await
            .unwrap_err();
        store
            .interrupt_agent("interrupt", agent.id, false, None)
            .await
            .unwrap();
        let interrupted = store
            .detach_tool_call(agent.id, &"interrupted".into(), &detach)
            .await
            .unwrap_err();
        store
            .detach_tool_call(agent.id, &"sync".into(), &detach)
            .await
            .unwrap();
        store
            .detach_tool_call(agent.id, &"async".into(), &detach)
            .await
            .unwrap();
        let interrupt_wake = wakes.next().await.unwrap().unwrap();
        store
            .interrupt_agent("interrupt all", agent.id, true, None)
            .await
            .unwrap();
        let all = store
            .detach_tool_call(agent.id, &"all".into(), &detach)
            .await
            .unwrap_err();
        let mut prepared = Vec::new();
        for call_id in ["cancelled", "interrupted", "async", "all"] {
            let preparation = store
                .prepare_tool_call(agent.id, &call_id.into())
                .await
                .unwrap();
            prepared.push(preparation);
        }
        let state = store.agent_state(agent.id).await.unwrap().unwrap();
        let events = store
            .events(agent.id, 2.into(), None)
            .try_collect::<Vec<_>>()
            .await
            .unwrap();

        assert_eq!(wake, Wake::Reconcile(agent.id));
        assert_eq!(interrupt_wake, Wake::Interrupt(agent.id));
        assert_matches!(cancelled, StoreError::Conflict(_));
        assert_matches!(interrupted, StoreError::Conflict(_));
        assert_matches!(all, StoreError::Conflict(_));
        assert_eq!(prepared, [false; 4]);
        assert_eq!(state.latest_event, Some(2.into()));
        assert_eq!(
            events[0].payload,
            EventPayload::ToolCallDetached("sync".into(), detach)
        );
    });
}

#[test]
fn suspend_tool_call_restarts_preparation() {
    let store = Store::memory().unwrap();
    let agent = agent();
    let message = message(1, MessageMode::Steer);
    let calls = response(vec![
        ModelOutput::ToolCall(tool_call("sync", false)),
        ModelOutput::ToolCall(tool_call("async", true)),
    ]);
    let detach = tool_result("sync").output;

    futures_executor::block_on(async {
        store
            .create_agent("create", &agent, Some(&message))
            .await
            .unwrap();
        store.consume_messages(agent.id, None, true).await.unwrap();
        store
            .append_model_response(agent.id, 0.into(), false, &calls)
            .await
            .unwrap();
        let prepare = async |call_id: &str| {
            store
                .prepare_tool_call(agent.id, &call_id.into())
                .await
                .unwrap()
        };
        prepare("sync").await;
        let error = store
            .suspend_tool_call(agent.id, &"sync".into(), None)
            .await
            .unwrap_err();
        assert_matches!(error, StoreError::Conflict(_));
        store
            .detach_tool_call(agent.id, &"sync".into(), &detach)
            .await
            .unwrap();
        store
            .suspend_tool_call(agent.id, &"sync".into(), Some(u64::MAX.into()))
            .await
            .unwrap();
        store
            .suspend_tool_call(agent.id, &"sync".into(), None)
            .await
            .unwrap();
        assert_eq!(store.next_tool_call_wake().await.unwrap(), None);
        store.wake_tool_calls(u64::MAX).await.unwrap();
        let suspended = store.agent_state(agent.id).await.unwrap().unwrap();
        store
            .suspend_tool_call(agent.id, &"sync".into(), Some(u64::MAX.into()))
            .await
            .unwrap();
        store.wake_tool_calls(u64::MAX).await.unwrap();
        let woken = [prepare("sync").await, prepare("sync").await];
        store
            .suspend_tool_call(agent.id, &"sync".into(), Some(1.into()))
            .await
            .unwrap();
        store
            .detach_tool_call(agent.id, &"sync".into(), &detach)
            .await
            .unwrap();
        let passed = store.agent_state(agent.id).await.unwrap().unwrap();
        let replaced = prepare("sync").await;
        store
            .suspend_tool_call(agent.id, &"async".into(), Some(1.into()))
            .await
            .unwrap();
        store
            .detach_tool_call(agent.id, &"async".into(), &detach)
            .await
            .unwrap();
        let detached = prepare("async").await;
        store
            .append_tool_result(agent.id, &tool_result("sync"))
            .await
            .unwrap();
        let resolved = store
            .suspend_tool_call(agent.id, &"sync".into(), Some(1.into()))
            .await
            .unwrap_err();
        let events = store
            .events(agent.id, 3.into(), None)
            .try_collect::<Vec<_>>()
            .await
            .unwrap();

        assert_eq!(
            suspended.suspended_tool_calls,
            BTreeSet::from(["sync".into()])
        );
        assert_eq!(woken, [false, true]);
        assert_eq!(passed.suspended_tool_calls, BTreeSet::new());
        assert!(!replaced);
        assert!(!detached);
        assert_matches!(resolved, StoreError::Conflict(_));
        assert_eq!(events.len(), 4);
    });
}

#[test]
fn suspended_tool_calls_wake_at_their_time_unless_stalled() {
    const LATER: u64 = 4_000_000_000_000;
    let store = Store::memory().unwrap();
    let agent = agent();
    let message = message(1, MessageMode::Steer);
    let calls = response(vec![ModelOutput::ToolCall(tool_call("call", false))]);
    let reason = StallReason::RoleNotFound {
        role: "assistant".into(),
    };

    futures_executor::block_on(async {
        store
            .create_agent("create", &agent, Some(&message))
            .await
            .unwrap();
        store.consume_messages(agent.id, None, true).await.unwrap();
        store
            .append_model_response(agent.id, 0.into(), false, &calls)
            .await
            .unwrap();
        let mut wakes = pin!(store.wakes());
        let mut drain = async || {
            let mut woken = Vec::new();
            loop {
                match wakes.next().await.unwrap().unwrap() {
                    Wake::Idle => return woken,
                    wake => woken.push(wake),
                }
            }
        };
        drain().await;
        store
            .suspend_tool_call(agent.id, &"call".into(), Some(1.into()))
            .await
            .unwrap();
        let passed = drain().await;
        let changed = store.tool_call_wake_changed();
        store
            .suspend_tool_call(agent.id, &"call".into(), Some(LATER.into()))
            .await
            .unwrap();
        let next = store.next_tool_call_wake().await.unwrap();
        store.wake_tool_calls(LATER - 1).await.unwrap();
        let early = store.agent_state(agent.id).await.unwrap().unwrap();
        store.wake_tool_calls(LATER).await.unwrap();
        let woken = drain().await;
        let state = store.agent_state(agent.id).await.unwrap().unwrap();

        store
            .suspend_tool_call(agent.id, &"call".into(), Some(LATER.into()))
            .await
            .unwrap();
        store
            .stall(
                agent.id,
                state.latest_event,
                state.stall_token,
                &reason,
                None,
            )
            .await
            .unwrap();
        store.wake_tool_calls(LATER).await.unwrap();
        let other = Agent {
            id: 1.into(),
            ..agent.clone()
        };
        store
            .create_agent("other", &other, Some(&message))
            .await
            .unwrap();
        let held = drain().await;
        let stalled = store.agent_state(agent.id).await.unwrap().unwrap();
        store.resume_agent("resume", agent.id).await.unwrap();
        let released = drain().await;

        store
            .suspend_tool_call(agent.id, &"call".into(), Some(LATER.into()))
            .await
            .unwrap();
        store
            .append_tool_result(agent.id, &tool_result("call"))
            .await
            .unwrap();
        let resolved = store.next_tool_call_wake().await.unwrap();

        assert_eq!(passed, [Wake::Reconcile(agent.id)]);
        assert_eq!(changed.now_or_never(), Some(()));
        assert_eq!(next, Some(LATER));
        assert_eq!(early.suspended_tool_calls, BTreeSet::from(["call".into()]));
        assert_eq!(woken, [Wake::Reconcile(agent.id)]);
        assert_eq!(state.suspended_tool_calls, BTreeSet::new());
        assert_eq!(held, [Wake::Reconcile(other.id)]);
        assert_eq!(stalled.suspended_tool_calls, BTreeSet::new());
        assert_eq!(released, [Wake::Reconcile(agent.id)]);
        assert_eq!(resolved, None);
    });
}

#[test]
fn deleting_agents_removes_their_tool_call_wakes() {
    let store = Store::memory().unwrap();
    let agent = agent();
    let calls = response(vec![ModelOutput::ToolCall(tool_call("call", true))]);

    futures_executor::block_on(async {
        store
            .create_agent("create", &agent, Some(&message(1, MessageMode::Steer)))
            .await
            .unwrap();
        store.consume_messages(agent.id, None, true).await.unwrap();
        store
            .append_model_response(agent.id, 0.into(), true, &calls)
            .await
            .unwrap();
        store
            .suspend_tool_call(agent.id, &"call".into(), Some(u64::MAX.into()))
            .await
            .unwrap();
        store.delete_agent(agent.id).await.unwrap();

        assert_eq!(store.next_tool_call_wake().await.unwrap(), None);
    });
}

#[test]
fn passed_tool_call_wakes_wake_calls_after_reopening() {
    let path = std::env::temp_dir().join(format!("fleet-wakes-{}.redb", std::process::id()));
    let agent = agent();
    let calls = response(vec![ModelOutput::ToolCall(tool_call("call", false))]);

    futures_executor::block_on(async {
        {
            let store = Store::open(&path).unwrap();
            store
                .create_agent("create", &agent, Some(&message(1, MessageMode::Steer)))
                .await
                .unwrap();
            store.consume_messages(agent.id, None, true).await.unwrap();
            store
                .append_model_response(agent.id, 0.into(), false, &calls)
                .await
                .unwrap();
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap();
            let until = u64::try_from(now.as_millis()).unwrap() + 50;
            store
                .suspend_tool_call(agent.id, &"call".into(), Some(until.into()))
                .await
                .unwrap();
            assert_eq!(store.next_tool_call_wake().await.unwrap(), Some(until));
            std::thread::sleep(core::time::Duration::from_millis(100));
        }
        let store = Store::open(&path).unwrap();
        let wakes = store
            .wakes()
            .take_while(|wake| core::future::ready(!matches!(wake, Ok(Wake::Idle))))
            .map(Result::unwrap)
            .collect::<Vec<_>>()
            .await;
        let state = store.agent_state(agent.id).await.unwrap().unwrap();
        let prepared = store
            .prepare_tool_call(agent.id, &"call".into())
            .await
            .unwrap();

        assert_eq!(wakes, [Wake::Reconcile(agent.id)]);
        assert_eq!(state.suspended_tool_calls, BTreeSet::new());
        assert_eq!(store.next_tool_call_wake().await.unwrap(), None);
        assert!(!prepared);
    });

    std::fs::remove_file(path).unwrap();
}

#[test]
fn settle_interrupt_requires_all_pending_results() {
    let store = Store::memory().unwrap();
    let agent = agent();
    let message = message(1, MessageMode::Steer);
    let response = response(vec![
        ModelOutput::ToolCall(tool_call("a", false)),
        ModelOutput::ToolCall(tool_call("b", true)),
    ]);

    futures_executor::block_on(async {
        store
            .create_agent("create", &agent, Some(&message))
            .await
            .unwrap();
        store.consume_messages(agent.id, None, true).await.unwrap();
        store
            .append_model_response(agent.id, 0.into(), false, &response)
            .await
            .unwrap();
        let b = from_call(2, "b");
        let a = Message {
            mode: MessageMode::Steer,
            ..from_call(3, "a")
        };
        store.send_message("b", agent.id, &b).await.unwrap();
        store.send_message("a", agent.id, &a).await.unwrap();
        store
            .interrupt_agent("interrupt", agent.id, true, None)
            .await
            .unwrap();
        let error = store
            .settle_interrupt(agent.id, Some(1.into()), &[tool_result("a")])
            .await
            .unwrap_err();
        assert_matches!(error, StoreError::Conflict(_));
        let state = store.agent_state(agent.id).await.unwrap().unwrap();
        assert!(state.interrupt_intent);
        assert_eq!(
            state.tool_call_interrupt_intents,
            BTreeSet::from(["a".into(), "b".into()])
        );
        assert_eq!(state.latest_event, Some(1.into()));

        store
            .settle_interrupt(
                agent.id,
                Some(1.into()),
                &[tool_result("a"), tool_result("b")],
            )
            .await
            .unwrap();
        let state = store.agent_state(agent.id).await.unwrap().unwrap();
        assert!(!state.interrupt_intent);
        assert!(!state.has_pending_messages);
        assert_eq!(state.latest_event, Some(6.into()));
        assert_eq!(state.parked_at, state.latest_event);
        let events = store
            .events(agent.id, 6.into(), Some(1.into()))
            .map_ok(|event| event.payload)
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        assert_eq!(
            events,
            [
                EventPayload::TurnEnd(TurnEnd::Interrupted),
                EventPayload::ToolResult(tool_result("b")),
                EventPayload::Input(b.id, b.origin, b.content),
                EventPayload::ToolResult(tool_result("a")),
                EventPayload::Input(a.id, a.origin, a.content),
            ]
        );
    });
}

#[test]
fn settle_interrupt_without_async_tool_calls_requires_synchronous_results() {
    let store = Store::memory().unwrap();
    let agent = agent();
    let message = message(1, MessageMode::Steer);
    let response = response(vec![
        ModelOutput::ToolCall(tool_call("a", false)),
        ModelOutput::ToolCall(tool_call("b", true)),
    ]);

    futures_executor::block_on(async {
        store
            .create_agent("create", &agent, Some(&message))
            .await
            .unwrap();
        store.consume_messages(agent.id, None, true).await.unwrap();
        store
            .append_model_response(agent.id, 0.into(), false, &response)
            .await
            .unwrap();
        store
            .interrupt_agent("interrupt", agent.id, false, None)
            .await
            .unwrap();
        let error = store
            .settle_interrupt(
                agent.id,
                Some(1.into()),
                &[tool_result("a"), tool_result("b")],
            )
            .await
            .unwrap_err();
        assert_matches!(error, StoreError::Conflict(_));

        store
            .settle_interrupt(agent.id, Some(1.into()), &[tool_result("a")])
            .await
            .unwrap();
        store
            .append_tool_result(agent.id, &tool_result("b"))
            .await
            .unwrap();
        let state = store.agent_state(agent.id).await.unwrap().unwrap();
        assert!(!state.interrupt_intent);
        assert_eq!(state.latest_event, Some(4.into()));
        assert_eq!(state.parked_at, Some(3.into()));
    });
}

#[test]
fn interrupt_tool_calls_sets_intents_until_results() {
    let store = Store::memory().unwrap();
    let agent = agent();
    let message = message(1, MessageMode::Steer);
    let response = response(vec![
        ModelOutput::ToolCall(tool_call("a", true)),
        ModelOutput::ToolCall(tool_call("b", true)),
    ]);

    futures_executor::block_on(async {
        store
            .create_agent("create", &agent, Some(&message))
            .await
            .unwrap();
        store.consume_messages(agent.id, None, true).await.unwrap();
        store
            .append_model_response(agent.id, 0.into(), true, &response)
            .await
            .unwrap();
        let error = store
            .interrupt_tool_calls("missing", agent.id, &["missing".into()])
            .await
            .unwrap_err();
        assert_matches!(error, StoreError::Conflict(_));

        store
            .interrupt_tool_calls("interrupt", agent.id, &["a".into()])
            .await
            .unwrap();
        let state = store.agent_state(agent.id).await.unwrap().unwrap();
        assert_eq!(
            state.tool_call_interrupt_intents,
            BTreeSet::from(["a".into()])
        );

        store
            .append_tool_result(agent.id, &tool_result("a"))
            .await
            .unwrap();
        store
            .interrupt_tool_calls("interrupt again", agent.id, &["a".into(), "b".into()])
            .await
            .unwrap();
        let state = store.agent_state(agent.id).await.unwrap().unwrap();
        assert!(!state.interrupt_intent);
        assert_eq!(
            state.tool_call_interrupt_intents,
            BTreeSet::from(["b".into()])
        );
    });
}

#[test]
fn wakes_deliver_interrupts_before_idle() {
    let store = Store::memory().unwrap();
    let agent = agent();
    let message = message(1, MessageMode::Steer);
    let mut wakes = pin!(store.wakes());

    futures_executor::block_on(async {
        store.create_agent("create", &agent, None).await.unwrap();
        let wake = wakes.next().await.unwrap().unwrap();
        assert_eq!(wake, Wake::Idle);
        store
            .send_message("send", agent.id, &message)
            .await
            .unwrap();
        let wake = wakes.next().await.unwrap().unwrap();
        assert_eq!(wake, Wake::Reconcile(agent.id));
        store
            .interrupt_agent("interrupt", agent.id, true, None)
            .await
            .unwrap();
        store
            .send_message(
                "send again",
                agent.id,
                &Message {
                    id: 2.into(),
                    origin: MessageOrigin::Client,
                    ..message
                },
            )
            .await
            .unwrap();
        let wake = wakes.next().await.unwrap().unwrap();
        assert_eq!(wake, Wake::Interrupt(agent.id));
        let wake = wakes.next().await.unwrap().unwrap();
        assert_eq!(wake, Wake::Idle);
    });
}

fn from_call(id: u128, call: &str) -> Message {
    Message {
        origin: MessageOrigin::ToolCall(call.into()),
        ..message(id, MessageMode::Queue)
    }
}

/// Consumes the agent's pending messages and returns their inputs in the order consumed.
async fn consume_all(store: &Store, agent: AgentId) -> Vec<EventPayload> {
    let latest_event = async || {
        let state = store
            .agent_state(agent)
            .await
            .expect("agent state can be read");
        state.expect("agent exists").latest_event
    };
    let first = latest_event().await;
    let mut latest = first;
    while store
        .consume_messages(agent, latest, true)
        .await
        .expect("messages can be consumed")
    {
        latest = latest_event().await;
    }
    let Some(latest) = latest.filter(|latest| Some(*latest) != first) else {
        return Vec::new();
    };
    let mut inputs = store
        .events(agent, latest, first)
        .map_ok(|event| event.payload)
        .try_collect::<Vec<_>>()
        .await
        .expect("events can be read");
    inputs.reverse();
    inputs
}

/// Returns the IDs of the messages in the inputs.
fn message_ids(inputs: &[EventPayload]) -> Vec<u128> {
    inputs
        .iter()
        .map(|input| match input {
            EventPayload::Input(id, ..) => u128::from(*id),
            _ => panic!("event is not an input"),
        })
        .collect()
}

#[test]
fn queued_messages_from_clients_come_before_those_from_tool_calls() {
    let store = Store::memory().unwrap();
    let agent = agent();
    let messages = [
        from_call(1, "timer"),
        message(2, MessageMode::Queue),
        message(3, MessageMode::Steer),
        from_call(4, "monitor"),
        message(5, MessageMode::Queue),
    ];

    futures_executor::block_on(async {
        store.create_agent("create", &agent, None).await.unwrap();
        for message in &messages {
            let key = format!("send {}", message.id);
            store.send_message(&key, agent.id, message).await.unwrap();
        }

        let inputs = consume_all(&store, agent.id).await;
        assert_eq!(message_ids(&inputs), [3, 2, 5, 1, 4]);
    });
}

#[test]
fn moved_messages_keep_their_place_as_others_arrive() {
    let store = Store::memory().unwrap();
    let agent = agent();

    futures_executor::block_on(async {
        store.create_agent("create", &agent, None).await.unwrap();
        for message in [
            message(1, MessageMode::Queue),
            message(2, MessageMode::Queue),
            from_call(3, "timer"),
        ] {
            let key = format!("send {}", message.id);
            store.send_message(&key, agent.id, &message).await.unwrap();
        }
        store
            .move_message("first", agent.id, 3.into(), Some(1.into()))
            .await
            .unwrap();
        store
            .move_message("last", agent.id, 1.into(), None)
            .await
            .unwrap();
        store
            .move_message("last", agent.id, 1.into(), None)
            .await
            .unwrap();
        store
            .send_message("client", agent.id, &message(4, MessageMode::Queue))
            .await
            .unwrap();
        store
            .send_message("call", agent.id, &from_call(5, "timer"))
            .await
            .unwrap();

        let inputs = consume_all(&store, agent.id).await;
        assert_eq!(message_ids(&inputs), [3, 2, 1, 4, 5]);
    });
}

#[test]
fn pending_messages_can_be_edited_and_withdrawn() {
    let store = Store::memory().unwrap();
    let agent = agent();
    let edited = vec![ContentBlock::Text("Edited".into())];

    futures_executor::block_on(async {
        store
            .create_agent("create", &agent, Some(&message(1, MessageMode::Queue)))
            .await
            .unwrap();
        store
            .send_message("send", agent.id, &from_call(2, "timer"))
            .await
            .unwrap();
        store
            .edit_message("edit", agent.id, 1.into(), &edited)
            .await
            .unwrap();
        let error = store
            .edit_message(
                "image",
                agent.id,
                1.into(),
                &[ContentBlock::Attachment(fleet_core::Attachment {
                    blob_id: 1.into(),
                    media_type: "image/png".into(),
                    name: None,
                })],
            )
            .await
            .unwrap_err();
        assert_matches!(error, StoreError::BlobNotFound);
        store
            .withdraw_message("withdraw", agent.id, 2.into())
            .await
            .unwrap();
        store
            .withdraw_message("withdraw", agent.id, 2.into())
            .await
            .unwrap();
        let error = store
            .withdraw_message("withdraw again", agent.id, 2.into())
            .await
            .unwrap_err();
        assert_matches!(error, StoreError::MessageNotPending);

        let inputs = consume_all(&store, agent.id).await;
        assert_eq!(
            inputs,
            [EventPayload::Input(1.into(), MessageOrigin::Client, edited)]
        );
        let state = store.agent_state(agent.id).await.unwrap().unwrap();
        assert!(!state.has_pending_messages);
    });
}

#[test]
fn consumed_messages_cannot_be_changed() {
    let store = Store::memory().unwrap();
    let agent = agent();
    let message = message(1, MessageMode::Queue);
    let edited = [ContentBlock::Text("Edited".into())];

    futures_executor::block_on(async {
        store
            .create_agent("create", &agent, Some(&message))
            .await
            .unwrap();
        store
            .send_message("send", agent.id, &from_call(2, "timer"))
            .await
            .unwrap();
        store.consume_messages(agent.id, None, true).await.unwrap();

        for id in [1, 3] {
            let error = store
                .edit_message("edit", agent.id, id.into(), &edited)
                .await
                .unwrap_err();
            assert_matches!(error, StoreError::MessageNotPending);
            let error = store
                .withdraw_message("withdraw", agent.id, id.into())
                .await
                .unwrap_err();
            assert_matches!(error, StoreError::MessageNotPending);
            let error = store
                .move_message("move", agent.id, id.into(), None)
                .await
                .unwrap_err();
            assert_matches!(error, StoreError::MessageNotPending);
        }
        for before in [1, 2] {
            let error = store
                .move_message("move", agent.id, 2.into(), Some(before.into()))
                .await
                .unwrap_err();
            assert_matches!(error, StoreError::Conflict(_));
        }

        let events = store
            .events(agent.id, 0.into(), None)
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        assert_eq!(
            events[0].payload,
            EventPayload::Input(message.id, message.origin, message.content)
        );
        let inputs = consume_all(&store, agent.id).await;
        assert_eq!(message_ids(&inputs), [2]);
    });
}

#[test]
fn open_preserves_changed_messages() {
    let path =
        std::env::temp_dir().join(format!("fleet-store-changes-{}.redb", std::process::id()));
    let agent = agent();
    let edited = vec![ContentBlock::Text("Edited".into())];

    futures_executor::block_on(async {
        {
            let store = Store::open(&path).unwrap();
            store.create_agent("create", &agent, None).await.unwrap();
            for message in [
                message(1, MessageMode::Queue),
                message(2, MessageMode::Queue),
                from_call(3, "timer"),
            ] {
                let key = format!("send {}", message.id);
                store.send_message(&key, agent.id, &message).await.unwrap();
            }
            store
                .move_message("move", agent.id, 3.into(), Some(1.into()))
                .await
                .unwrap();
            store
                .edit_message("edit", agent.id, 2.into(), &edited)
                .await
                .unwrap();
        }

        let store = Store::open(&path).unwrap();
        store
            .withdraw_message("withdraw", agent.id, 1.into())
            .await
            .unwrap();
        store
            .send_message("send 4", agent.id, &message(4, MessageMode::Queue))
            .await
            .unwrap();
        store
            .edit_message("edit", agent.id, 2.into(), &edited)
            .await
            .unwrap();

        let inputs = consume_all(&store, agent.id).await;
        assert_eq!(message_ids(&inputs), [3, 2, 4]);
        assert_eq!(
            inputs[1],
            EventPayload::Input(2.into(), MessageOrigin::Client, edited)
        );
    });

    std::fs::remove_file(path).unwrap();
}

#[test]
fn managed_children_pending_messages_cannot_be_changed() {
    let store = Store::memory().unwrap();
    let mut child = agent();
    child.extensions.insert(
        "fleet.parent".into(),
        json!({
            "agent": "2",
            "call": "call",
        }),
    );

    futures_executor::block_on(async {
        store
            .create_agent("create", &child, Some(&message(1, MessageMode::Queue)))
            .await
            .unwrap();

        let error = store
            .edit_message("edit", child.id, 1.into(), &[])
            .await
            .unwrap_err();
        assert_matches!(error, StoreError::AgentDenied);
        let error = store
            .withdraw_message("withdraw", child.id, 1.into())
            .await
            .unwrap_err();
        assert_matches!(error, StoreError::AgentDenied);
        let error = store
            .move_message("move", child.id, 1.into(), None)
            .await
            .unwrap_err();
        assert_matches!(error, StoreError::AgentDenied);
        let inputs = consume_all(&store, child.id).await;
        assert_eq!(message_ids(&inputs), [1]);
    });
}

#[test]
fn changing_pending_messages_does_not_clear_stalls() {
    let store = Store::memory().unwrap();
    let agent = agent();
    let reason = StallReason::RoleNotFound {
        role: "assistant".into(),
    };

    futures_executor::block_on(async {
        store
            .create_agent("create", &agent, Some(&message(1, MessageMode::Queue)))
            .await
            .unwrap();
        store
            .send_message("send", agent.id, &message(2, MessageMode::Queue))
            .await
            .unwrap();
        let state = store.agent_state(agent.id).await.unwrap().unwrap();
        store
            .stall(agent.id, None, state.stall_token, &reason, None)
            .await
            .unwrap();

        store
            .edit_message("edit", agent.id, 1.into(), &[])
            .await
            .unwrap();
        store
            .move_message("move", agent.id, 1.into(), None)
            .await
            .unwrap();
        store
            .withdraw_message("withdraw", agent.id, 2.into())
            .await
            .unwrap();
        let changed = store.agent_state(agent.id).await.unwrap().unwrap();
        assert!(changed.is_stalled);
        assert_eq!(changed.stall_token, state.stall_token);
    });
}
