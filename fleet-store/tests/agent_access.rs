//! Tests for execution owned by driving tool calls.

#![cfg(test)]
#![cfg(feature = "subagents")]

use core::{
    assert_matches,
    num::NonZeroUsize,
    pin::{Pin, pin},
    time::Duration,
};
use fleet_core::{
    Agent, AgentId, ClientStore as _, Configured, ContentBlock, JsonObject, Message, MessageId,
    MessageMode, MessageOrigin, ModelOutput, ModelProvenance, ModelResponse, ModelUsage,
    RuntimeStore as _, ToolCall, ToolKey, ToolOutput, ToolResult, TurnEnd, Wake,
};
use fleet_kit::{
    AgentActivity, AgentCollection as _, AgentKind, AgentSummary, AgentUpdates, Agents as _,
    AgentsFilter, AgentsQuery, AgentsScope, ChildFilter, ChildState, EventDirection, EventQuery,
    MessageRecord, Queries as _, QueryUpdate, ToolCallRecord, TurnStatus,
};
use fleet_store::{Store, StoreError, WorkspaceRelease};
use futures_util::{FutureExt as _, StreamExt as _};
use std::collections::BTreeMap;

fn role() -> Configured<fleet_core::RoleName> {
    Configured {
        name: "assistant".into(),
        config: JsonObject::new(),
    }
}

fn call(id: &str) -> ModelOutput {
    ModelOutput::ToolCall(ToolCall {
        id: id.into(),
        tool: ToolKey::Tool("drive".into()),
        is_async: true,
        input: JsonObject::new(),
    })
}

fn response(output: Vec<ModelOutput>) -> ModelResponse {
    ModelResponse {
        output,
        usage: ModelUsage {
            input: 1,
            output: 1,
            cache_read: 0,
            cache_write: 0,
            context: 2,
        },
        provenance: ModelProvenance {
            provider_id: "test".into(),
            model_id: "test".into(),
        },
        continuation_token: None,
    }
}

fn result(id: &str) -> ToolResult {
    ToolResult {
        call_id: id.into(),
        output: ToolOutput {
            content: vec![],
            structured_content: None,
            is_error: false,
        },
    }
}

async fn root(store: &Store) {
    let agent = Agent {
        id: 1.into(),
        role: role(),
        extensions: JsonObject::new(),
    };
    let message = Message {
        id: 1.into(),
        origin: MessageOrigin::Client,
        mode: MessageMode::Queue,
        content: vec![],
    };
    store
        .create_agent("root", &agent, Some(&message))
        .await
        .unwrap();
    store.consume_messages(agent.id, None, true).await.unwrap();
    store
        .append_model_response(
            agent.id,
            0.into(),
            true,
            &response(vec![call("drive"), call("other")]),
        )
        .await
        .unwrap();
}

fn person(id: u128) -> Message {
    Message {
        id: id.into(),
        origin: MessageOrigin::Client,
        mode: MessageMode::Queue,
        content: vec![],
    }
}

/// Returns the IDs and origins of an agent's pending messages in queue order.
async fn pending(store: &Store, id: AgentId) -> Vec<(MessageId, MessageOrigin)> {
    let messages = store.messages(id, None).await.unwrap().value;
    messages
        .into_iter()
        .map(|record| match record {
            MessageRecord::Pending { message, .. } => (message.id, message.origin),
            _ => panic!("message is not pending"),
        })
        .collect()
}

/// Consumes the agent's next messages and returns the input event.
async fn consume(store: &Store, id: AgentId) -> fleet_core::EventPayload {
    let state = store.agent_state(id).await.unwrap().unwrap();
    store
        .consume_messages(id, state.latest_event, true)
        .await
        .unwrap();
    let events = fleet_kit::Queries::events(store, id, EventQuery::default())
        .await
        .unwrap();
    match events.value.events.last().unwrap() {
        fleet_kit::EventRecord::Settled(event) => event.payload.clone(),
        fleet_kit::EventRecord::Deleted(_) => panic!("event is deleted"),
    }
}

async fn released(store: &Store) -> Vec<AgentId> {
    let (due, _) = store.workspace_releases(0, None).await.unwrap();
    due.iter().map(WorkspaceRelease::agent).collect()
}

/// Scans children one summary per page.
async fn scan(store: &Store, mut query: AgentsQuery) -> Vec<AgentSummary> {
    query.limit = NonZeroUsize::MIN;
    let mut agents = Vec::new();
    loop {
        let page = store.agents(query.clone()).await.unwrap();
        agents.extend(page.agents);
        let Some(next) = page.next else {
            return agents;
        };
        query.from = Some(next);
    }
}

async fn summary(store: &Store, parent: AgentId, child: AgentId) -> AgentSummary {
    let query = AgentsQuery {
        filter: AgentsFilter::Children(parent, None, ChildFilter::All),
        ..AgentsQuery::default()
    };
    scan(store, query)
        .await
        .into_iter()
        .find(|agent| agent.id == child)
        .unwrap()
}

fn state(summary: &AgentSummary) -> ChildState {
    let AgentKind::Child { state, .. } = summary.kind else {
        panic!("agent is a root");
    };
    state
}

fn ids(summaries: &[AgentSummary]) -> Vec<AgentId> {
    summaries.iter().map(|summary| summary.id).collect()
}

/// Waits a bounded time for a subscription that is already registered.
fn ready<T, E: core::fmt::Debug>(mut future: Pin<&mut impl Future<Output = Result<T, E>>>) -> T {
    for _ in 0..500 {
        if let Some(result) = future.as_mut().now_or_never() {
            return result.unwrap();
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("subscription was not notified");
}

async fn answer(store: &Store, id: AgentId, output: Vec<ModelOutput>) {
    let state = store.agent_state(id).await.unwrap().unwrap();
    store
        .consume_messages(id, state.latest_event, true)
        .await
        .unwrap();
    let state = store.agent_state(id).await.unwrap().unwrap();
    store
        .append_model_response(id, state.latest_event.unwrap(), true, &response(output))
        .await
        .unwrap();
    let state = store.agent_state(id).await.unwrap().unwrap();
    store.park(id, state.latest_event).await.unwrap();
}

#[test]
fn responses_keep_background_work_until_the_driving_call_ends() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        root(&store).await;
        let access = store.agent_access(1.into()).for_call("drive".into());
        let child = access
            .create("child", &role(), &JsonObject::new())
            .await
            .unwrap();
        let first = access.send("first", child, &[]).await.unwrap();
        answer(
            &store,
            child,
            vec![call("server"), ModelOutput::Text("Ready".into())],
        )
        .await;

        let end = access.wait_for_turn_end(child, first).await.unwrap();
        assert_eq!(end.payload, TurnEnd::Completed);
        let remaining = store.reconcile_agent_scopes().await.unwrap();
        let state = store.agent_state(child).await.unwrap().unwrap();
        assert_eq!(remaining, 1);
        assert!(!state.interrupt_intent);

        let second = access
            .send("second", child, &[ContentBlock::Text("Next".into())])
            .await
            .unwrap();
        answer(&store, child, vec![ModelOutput::Text("Done".into())]).await;
        let end = access.wait_for_turn_end(child, second).await.unwrap();
        assert_eq!(end.payload, TurnEnd::Completed);
        store
            .append_tool_result(1.into(), &result("drive"))
            .await
            .unwrap();
        store.reconcile_agent_scopes().await.unwrap();

        let state = store.agent_state(child).await.unwrap().unwrap();
        assert!(state.interrupt_intent);
        assert_eq!(released(&store).await, []);
        store
            .settle_interrupt(child, state.latest_event, &[result("server")])
            .await
            .unwrap();
        let remaining = store.reconcile_agent_scopes().await.unwrap();
        assert_eq!(remaining, 0);
        assert_eq!(released(&store).await, [child]);
        let repeated = access
            .send("second", child, &[ContentBlock::Text("Next".into())])
            .await
            .unwrap();
        assert_eq!(repeated, second);
    });
}

#[test]
fn children_work_until_their_scope_ends() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        root(&store).await;
        let access = store.agent_access(1.into()).for_call("drive".into());
        let child = access
            .create("child", &role(), &JsonObject::new())
            .await
            .unwrap();
        let mut states = vec![state(&summary(&store, 1.into(), child).await)];
        for key in ["first", "second"] {
            access.send(key, child, &[]).await.unwrap();
            states.push(state(&summary(&store, 1.into(), child).await));
            answer(&store, child, vec![ModelOutput::Text("Done".into())]).await;
            states.push(state(&summary(&store, 1.into(), child).await));
        }

        access.send("queued", child, &[]).await.unwrap();
        store
            .append_tool_result(1.into(), &result("drive"))
            .await
            .unwrap();
        let before = store.collection_revision().await.unwrap();
        store.reconcile_agent_scopes().await.unwrap();
        let scope = AgentsScope::Children(1.into(), None);
        let update = store.agents_updates(scope, before).await.unwrap();
        store
            .interrupt_agent("interrupt", child, true, None)
            .await
            .unwrap();
        let interrupted = summary(&store, 1.into(), child).await;

        assert_eq!(
            states,
            [
                ChildState::Idle,
                ChildState::Working,
                ChildState::Idle,
                ChildState::Working,
                ChildState::Idle,
            ]
        );
        assert_eq!(update.revision.0, before.0 + 1);
        assert_eq!(ids(&update.agents), [child]);
        assert_eq!(state(&update.agents[0]), ChildState::Ended);
        assert!(interrupted.interrupt_pending);
        assert_eq!(state(&interrupted), ChildState::Ended);
        assert_eq!(interrupted.since, update.agents[0].since);
    });
}

#[test]
fn nested_children_end_with_their_ancestors_scope() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        root(&store).await;
        let access = store.agent_access(1.into()).for_call("drive".into());
        let child = access
            .create("child", &role(), &JsonObject::new())
            .await
            .unwrap();
        access.send("start", child, &[]).await.unwrap();
        answer(&store, child, vec![call("nested")]).await;
        let grandchild = store
            .agent_access(child)
            .for_call("nested".into())
            .create("grandchild", &role(), &JsonObject::new())
            .await
            .unwrap();

        store
            .append_tool_result(1.into(), &result("drive"))
            .await
            .unwrap();
        store.reconcile_agent_scopes().await.unwrap();
        let closing = summary(&store, 1.into(), child).await;
        let nested = summary(&store, child, grandchild).await;
        let latest = store
            .agent_state(child)
            .await
            .unwrap()
            .unwrap()
            .latest_event;
        store
            .settle_interrupt(child, latest, &[result("nested")])
            .await
            .unwrap();
        store.reconcile_agent_scopes().await.unwrap();
        let ended = summary(&store, 1.into(), child).await;

        assert!(closing.interrupt_pending);
        assert_eq!(state(&closing), ChildState::Idle);
        assert_eq!(state(&nested), ChildState::Ended);
        assert_eq!(state(&ended), ChildState::Ended);
    });
}

/// Creates two ended children of the call `drive`, then a working and two idle children of
/// `other`, and scans them forward.
async fn children_in_each_state(store: &Store) -> Vec<AgentSummary> {
    root(store).await;
    let drive = store.agent_access(1.into()).for_call("drive".into());
    let other = store.agent_access(1.into()).for_call("other".into());
    for key in ["first", "second"] {
        drive
            .create(key, &role(), &JsonObject::new())
            .await
            .unwrap();
    }
    store
        .append_tool_result(1.into(), &result("drive"))
        .await
        .unwrap();
    store.reconcile_agent_scopes().await.unwrap();
    let working = other
        .create("working", &role(), &JsonObject::new())
        .await
        .unwrap();
    other.send("start", working, &[]).await.unwrap();
    for key in ["first", "second"] {
        other
            .create(key, &role(), &JsonObject::new())
            .await
            .unwrap();
    }
    scan(store, children(ChildFilter::All, EventDirection::Forward)).await
}

fn children(filter: ChildFilter, direction: EventDirection) -> AgentsQuery {
    AgentsQuery {
        filter: AgentsFilter::Children(1.into(), None, filter),
        direction,
        ..AgentsQuery::default()
    }
}

#[test]
fn child_scans_page_through_each_state_in_both_directions() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        let all = children_in_each_state(&store).await;
        let filters = [
            (ChildFilter::All, &*all),
            (ChildFilter::Live, &all[..3]),
            (ChildFilter::State(ChildState::Idle), &all[..2]),
            (ChildFilter::State(ChildState::Working), &all[2..3]),
            (ChildFilter::State(ChildState::Ended), &all[3..]),
        ];
        let mut scans = Vec::new();
        for (filter, expected) in filters {
            let forward = scan(&store, children(filter, EventDirection::Forward)).await;
            let backward = scan(&store, children(filter, EventDirection::Backward)).await;
            scans.push((expected, forward, backward));
        }

        assert_eq!(
            all.iter().map(state).collect::<Vec<_>>(),
            [
                ChildState::Idle,
                ChildState::Idle,
                ChildState::Working,
                ChildState::Ended,
                ChildState::Ended,
            ]
        );
        assert!(all.is_sorted_by_key(|summary| summary.position));
        for (expected, forward, backward) in scans {
            assert_eq!(forward, expected);
            assert!(backward.iter().rev().eq(expected));
        }
    });
}

#[test]
fn child_positions_are_exclusive_bounds_after_children_move() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        let all = children_in_each_state(&store).await;
        let bounded = scan(
            &store,
            AgentsQuery {
                from: Some(all[1].position),
                until: Some(all[4].position),
                ..children(ChildFilter::All, EventDirection::Forward)
            },
        )
        .await;
        let bounded_backward = scan(
            &store,
            AgentsQuery {
                from: Some(all[3].position),
                until: Some(all[0].position),
                ..children(ChildFilter::All, EventDirection::Backward)
            },
        )
        .await;
        store
            .agent_access(1.into())
            .for_call("other".into())
            .send("resume", all[1].id, &[])
            .await
            .unwrap();
        let after_move = scan(
            &store,
            AgentsQuery {
                from: Some(all[1].position),
                ..children(ChildFilter::Live, EventDirection::Forward)
            },
        )
        .await;
        let moved = scan(&store, children(ChildFilter::Live, EventDirection::Forward)).await;

        assert_eq!(ids(&bounded), ids(&all[2..4]));
        assert_eq!(ids(&bounded_backward), [all[2].id, all[1].id]);
        assert_eq!(ids(&moved[..1]), [all[0].id]);
        assert_eq!(after_move, moved[1..]);
        assert!(ids(&after_move).contains(&all[1].id));
        assert!(
            after_move
                .iter()
                .all(|summary| state(summary) == ChildState::Working)
        );
    });
}

fn call_children(call: &str, filter: ChildFilter, direction: EventDirection) -> AgentsQuery {
    AgentsQuery {
        filter: AgentsFilter::Children(1.into(), Some(call.into()), filter),
        direction,
        ..AgentsQuery::default()
    }
}

#[test]
fn call_scans_page_through_only_that_calls_children() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        let all = children_in_each_state(&store).await;
        let (other, drive) = all.split_at(3);
        let filters = [
            ("other", ChildFilter::All, other),
            ("other", ChildFilter::Live, other),
            ("other", ChildFilter::State(ChildState::Idle), &other[..2]),
            (
                "other",
                ChildFilter::State(ChildState::Working),
                &other[2..],
            ),
            ("other", ChildFilter::State(ChildState::Ended), &[]),
            ("drive", ChildFilter::All, drive),
            ("drive", ChildFilter::Live, &[]),
            ("drive", ChildFilter::State(ChildState::Ended), drive),
            ("unknown", ChildFilter::All, &[]),
        ];
        let mut scans = Vec::new();
        for (call, filter, expected) in filters {
            let forward = scan(&store, call_children(call, filter, EventDirection::Forward)).await;
            let backward = scan(
                &store,
                call_children(call, filter, EventDirection::Backward),
            )
            .await;
            scans.push((expected, forward, backward));
        }
        let bounded = scan(
            &store,
            AgentsQuery {
                from: Some(all[0].position),
                until: Some(all[4].position),
                ..call_children("other", ChildFilter::All, EventDirection::Forward)
            },
        )
        .await;
        let bounded_backward = scan(
            &store,
            AgentsQuery {
                from: Some(all[3].position),
                until: Some(all[0].position),
                ..call_children("other", ChildFilter::All, EventDirection::Backward)
            },
        )
        .await;
        let revision = store.collection_revision().await.unwrap();
        let version = all[3].metadata_version;
        store
            .set_title("title", all[3].id, version, Some("Done"))
            .await
            .unwrap();
        store
            .agent_access(1.into())
            .for_call("other".into())
            .send("resume", all[1].id, &[])
            .await
            .unwrap();
        let mut changed = Vec::new();
        for call in ["other", "drive"] {
            let query = AgentsQuery {
                since: Some(revision),
                ..call_children(call, ChildFilter::All, EventDirection::Forward)
            };
            changed.push(ids(&scan(&store, query).await));
        }

        for (expected, forward, backward) in scans {
            assert_eq!(forward, expected);
            assert!(backward.iter().rev().eq(expected));
        }
        assert_eq!(ids(&bounded), ids(&all[1..3]));
        assert_eq!(ids(&bounded_backward), [all[2].id, all[1].id]);
        assert_eq!(changed, [[all[1].id], [all[3].id]]);
    });
}

#[test]
fn calls_count_the_agents_they_create_without_waking_the_caller() {
    let pending = |id: &str, subagents| ToolCallRecord::Pending {
        id: id.into(),
        tool: ToolKey::Tool("drive".into()),
        is_async: true,
        interrupt_pending: false,
        subagents,
    };

    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        root(&store).await;
        let drive = store.agent_access(1.into()).for_call("drive".into());
        let other = store.agent_access(1.into()).for_call("other".into());
        let mut wakes = pin!(store.wakes());
        while wakes.next().await.unwrap().unwrap() != Wake::Idle {}
        let before = store.tool_calls(1.into(), None).await.unwrap().revision;
        let mut updated = pin!(store.updates(1.into(), before));
        assert!(updated.as_mut().now_or_never().is_none());

        let child = drive
            .create("first", &role(), &JsonObject::new())
            .await
            .unwrap();
        let created = ready(updated);
        drive.send("start", child, &[]).await.unwrap();
        let wake = wakes.next().await.unwrap().unwrap();
        drive
            .create("first", &role(), &JsonObject::new())
            .await
            .unwrap();
        other
            .create("first", &role(), &JsonObject::new())
            .await
            .unwrap();
        answer(&store, child, vec![call("nested")]).await;
        store
            .agent_access(child)
            .for_call("nested".into())
            .create("grandchild", &role(), &JsonObject::new())
            .await
            .unwrap();
        let calls = store.tool_calls(1.into(), None).await.unwrap();
        let nested = store.tool_calls(child, None).await.unwrap();
        drive
            .create("second", &role(), &JsonObject::new())
            .await
            .unwrap();
        store
            .append_tool_result(1.into(), &result("drive"))
            .await
            .unwrap();
        store.reconcile_agent_scopes().await.unwrap();
        let resolved = store
            .tool_calls(1.into(), Some(calls.revision))
            .await
            .unwrap();
        let events = fleet_kit::Queries::events(&store, 1.into(), EventQuery::default())
            .await
            .unwrap();

        assert_eq!(
            created,
            AgentUpdates {
                revision: (u128::from(before) + 1).into(),
                tool_calls: vec![pending("drive", 1)],
                ..AgentUpdates::default()
            }
        );
        assert_eq!(wake, Wake::Reconcile(child));
        assert_eq!(calls.value, [pending("drive", 1), pending("other", 1)]);
        assert_eq!(nested.value, [pending("nested", 1)]);
        assert_eq!(
            resolved.value,
            [ToolCallRecord::Resolved {
                id: "drive".into(),
                subagents: 2,
            }]
        );
        assert_eq!(
            events.value.subagents,
            BTreeMap::from([("drive".into(), 2), ("other".into(), 1)])
        );
    });
}

#[test]
fn closure_after_a_completed_turn_does_not_interrupt() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        root(&store).await;
        let access = store.agent_access(1.into()).for_call("drive".into());
        let child = access
            .create("child", &role(), &JsonObject::new())
            .await
            .unwrap();
        access.send("start", child, &[]).await.unwrap();
        store.consume_messages(child, None, true).await.unwrap();
        store
            .append_model_response(
                child,
                0.into(),
                true,
                &response(vec![ModelOutput::Text("Done".into())]),
            )
            .await
            .unwrap();

        store
            .append_tool_result(1.into(), &result("drive"))
            .await
            .unwrap();
        let remaining = store.reconcile_agent_scopes().await.unwrap();
        let state = store.agent_state(child).await.unwrap().unwrap();
        assert_eq!(remaining, 0);
        assert!(!state.interrupt_intent);
        assert_eq!(released(&store).await, [child]);
    });
}

#[test]
fn closure_withdraws_input_and_fences_late_nested_work() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        root(&store).await;
        let access = store.agent_access(1.into()).for_call("drive".into());
        let child = access
            .create("child", &role(), &JsonObject::new())
            .await
            .unwrap();
        access.send("start", child, &[]).await.unwrap();
        answer(&store, child, vec![call("nested")]).await;
        let nested = store.agent_access(child).for_call("nested".into());
        let grandchild = nested
            .create("child", &role(), &JsonObject::new())
            .await
            .unwrap();
        let pending = nested.send("queued", grandchild, &[]).await.unwrap();
        let own = nested.send("own", child, &[]).await.unwrap();
        let mut wait = pin!(nested.consumed(own));
        assert!(wait.as_mut().now_or_never().is_none());

        let revision = store.messages(grandchild, None).await.unwrap().revision;
        store
            .interrupt_agent("stop", 1.into(), true, None)
            .await
            .unwrap();
        let error = wait.await.unwrap_err();
        assert_matches!(error, StoreError::ScopeClosed);
        let error = nested
            .create("late", &role(), &JsonObject::new())
            .await
            .unwrap_err();
        assert_matches!(error, StoreError::ScopeClosed);
        store.reconcile_agent_scopes().await.unwrap();
        store.reconcile_agent_scopes().await.unwrap();
        let messages = store.messages(grandchild, Some(revision)).await.unwrap();
        let error = nested
            .wait_for_turn_end(grandchild, pending)
            .await
            .unwrap_err();
        let state = store.agent_state(grandchild).await.unwrap().unwrap();
        assert_eq!(messages.value, [MessageRecord::Deleted(pending)]);
        assert_matches!(error, StoreError::MessageNotFound);
        assert_eq!(state.parked_at, state.latest_event);
    });
}

#[test]
fn interrupts_close_scopes_of_interrupted_calls() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        root(&store).await;
        let access = store.agent_access(1.into()).for_call("drive".into());

        store
            .interrupt_agent("stop turn", 1.into(), false, None)
            .await
            .unwrap();
        let child = access
            .create("child", &role(), &JsonObject::new())
            .await
            .unwrap();
        access.send("start", child, &[]).await.unwrap();
        answer(&store, child, vec![call("server")]).await;
        store
            .interrupt_agent("stop child turn", child, false, None)
            .await
            .unwrap();
        let revision = store.activity(child, None).await.unwrap().revision;

        store
            .interrupt_tool_calls("stop call", 1.into(), &["drive".into()])
            .await
            .unwrap();
        store.reconcile_agent_scopes().await.unwrap();
        let error = access
            .create("late", &role(), &JsonObject::new())
            .await
            .unwrap_err();
        let activity = store.activity(child, Some(revision)).await.unwrap().value;
        assert_matches!(error, StoreError::ScopeClosed);
        assert_eq!(
            activity,
            QueryUpdate::Changed(AgentActivity {
                turn: TurnStatus::Idle,
                interrupt_pending: true,
                interrupt_includes_async_tool_calls: true,
                ..AgentActivity::default()
            })
        );
    });
}

#[test]
fn only_the_creating_call_can_send() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        root(&store).await;
        let first = store.agent_access(1.into()).for_call("drive".into());
        let second = store.agent_access(1.into()).for_call("other".into());
        let child = first
            .create("child", &role(), &JsonObject::new())
            .await
            .unwrap();
        let message = first.send("start", child, &[]).await.unwrap();
        let error = second
            .send("start", child, &[ContentBlock::Text("Private".into())])
            .await
            .unwrap_err();
        assert_matches!(error, StoreError::AgentDenied);

        answer(&store, child, vec![ModelOutput::Text("Done".into())]).await;
        store
            .append_tool_result(1.into(), &result("drive"))
            .await
            .unwrap();
        assert_eq!(store.reconcile_agent_scopes().await.unwrap(), 0);
        let repeated = first.send("start", child, &[]).await.unwrap();
        assert_eq!(repeated, message);
        let error = first.send("late", child, &[]).await.unwrap_err();
        assert_matches!(error, StoreError::ScopeClosed);
        let error = second.send("late", child, &[]).await.unwrap_err();
        assert_matches!(error, StoreError::AgentDenied);
    });
}

#[test]
fn publication_does_not_reach_a_grandparent() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        root(&store).await;
        let access = store.agent_access(1.into()).for_call("drive".into());
        let child = access
            .create("child", &role(), &JsonObject::new())
            .await
            .unwrap();
        access.send("start", child, &[]).await.unwrap();
        answer(&store, child, vec![call("nested")]).await;
        let mut extensions = JsonObject::new();
        extensions.insert("scratch.parent_text".into(), true.into());
        let grandchild = store
            .agent_access(child)
            .for_call("nested".into())
            .create("grandchild", &role(), &extensions)
            .await
            .unwrap();

        let error = access
            .send("cross", grandchild, &[ContentBlock::Text("Hello".into())])
            .await
            .unwrap_err();
        assert_matches!(error, StoreError::AgentDenied);
    });
}

#[test]
fn published_child_does_not_change_owners_on_send() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        root(&store).await;
        let spawn = store.agent_access(1.into()).for_call("drive".into());
        let message = store.agent_access(1.into()).for_call("other".into());
        let mut extensions = JsonObject::new();
        extensions.insert("scratch.parent_text".into(), true.into());
        let child = spawn.create("child", &role(), &extensions).await.unwrap();
        let text = [ContentBlock::Text("Hello".into())];
        let first = message.send("a", child, &text).await.unwrap();
        let second = message.send("b", child, &text).await.unwrap();
        let error = message.send("a", child, &[]).await.unwrap_err();
        assert_matches!(error, StoreError::IdempotencyConflict);
        let error = message.send("c", child, &[]).await.unwrap_err();
        assert_matches!(error, StoreError::AgentDenied);

        store
            .append_tool_result(1.into(), &result("other"))
            .await
            .unwrap();
        assert_eq!(store.reconcile_agent_scopes().await.unwrap(), 1);
        assert_eq!(
            pending(&store, child).await,
            [
                (first, MessageOrigin::Client),
                (second, MessageOrigin::Client)
            ]
        );
        answer(&store, child, vec![ModelOutput::Text("First".into())]).await;
        let end = message.wait_for_turn_end(child, first).await.unwrap();
        assert_eq!(end.payload, TurnEnd::Completed);
        assert_eq!(
            pending(&store, child).await,
            [(second, MessageOrigin::Client)]
        );
        store
            .append_tool_result(1.into(), &result("drive"))
            .await
            .unwrap();
        assert_eq!(store.reconcile_agent_scopes().await.unwrap(), 0);
        let error = message.wait_for_turn_end(child, second).await.unwrap_err();
        assert_matches!(error, StoreError::MessageNotFound);
    });
}

#[test]
fn owner_cancellation_fences_new_sends_but_not_replay() {
    let path = std::env::temp_dir().join(format!("fleet-child-probe-{}.redb", std::process::id()));
    futures_executor::block_on(async {
        let text = [ContentBlock::Text("Hello".into())];
        let child = {
            let store = Store::open(&path).unwrap();
            root(&store).await;
            let spawn = store.agent_access(1.into()).for_call("drive".into());
            let mut extensions = JsonObject::new();
            extensions.insert("scratch.parent_text".into(), true.into());
            let child = spawn.create("child", &role(), &extensions).await.unwrap();
            store
                .suspend_tool_call(1.into(), &"drive".into(), u64::MAX.into())
                .await
                .unwrap();
            child
        };
        let queued = {
            let store = Store::open(&path).unwrap();
            let state = store.agent_state(1.into()).await.unwrap().unwrap();
            assert!(state.suspended_tool_calls.contains(&"drive".into()));
            assert_eq!(store.reconcile_agent_scopes().await.unwrap(), 1);
            let message = store.agent_access(1.into()).for_call("other".into());
            let queued = message.send("a", child, &text).await.unwrap();
            store
                .interrupt_tool_calls("stop", 1.into(), &["drive".into()])
                .await
                .unwrap();
            queued
        };
        let store = Store::open(&path).unwrap();
        let message = store.agent_access(1.into()).for_call("other".into());
        let error = message.send("b", child, &text).await.unwrap_err();
        assert_matches!(error, StoreError::ScopeClosed);
        let repeated = message.send("a", child, &text).await.unwrap();
        assert_eq!(repeated, queued);
        assert_eq!(store.reconcile_agent_scopes().await.unwrap(), 0);
        let error = message.wait_for_turn_end(child, queued).await.unwrap_err();
        assert_matches!(error, StoreError::MessageNotFound);
        let error = message.send("b", child, &text).await.unwrap_err();
        assert_matches!(error, StoreError::ScopeClosed);
    });
    std::fs::remove_file(path).unwrap();
}

#[test]
fn metadata_and_history_have_separate_authority() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        root(&store).await;
        let access = store.agent_access(1.into()).for_call("drive".into());
        let child = access
            .create("child", &role(), &JsonObject::new())
            .await
            .unwrap();
        let other = Agent {
            id: 2.into(),
            role: role(),
            extensions: JsonObject::new(),
        };
        store.create_agent("unrelated", &other, None).await.unwrap();
        let metadata = store.agent_access(child);
        let parent = metadata.get(1.into()).await.unwrap();
        assert_eq!(parent.id, 1.into());
        let error = metadata.get(other.id).await.unwrap_err();
        assert_matches!(error, StoreError::AgentDenied);
        let error = metadata
            .events(1.into(), EventQuery::default())
            .await
            .unwrap_err();
        assert_matches!(error, StoreError::ScopeClosed);
        let error = metadata
            .for_call("fake".into())
            .events(1.into(), EventQuery::default())
            .await
            .unwrap_err();
        assert_matches!(error, StoreError::AgentDenied);
        let message = Message {
            id: 2.into(),
            origin: MessageOrigin::Client,
            mode: MessageMode::Queue,
            content: vec![],
        };
        let error = store
            .send_message("unscoped", child, &message)
            .await
            .unwrap_err();
        assert_matches!(error, StoreError::AgentDenied);
    });
}

#[test]
fn waiting_skips_unsolicited_turns_and_preserves_interruptions() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        root(&store).await;
        let access = store.agent_access(1.into()).for_call("drive".into());
        let child = access
            .create("child", &role(), &JsonObject::new())
            .await
            .unwrap();
        access.send("start", child, &[]).await.unwrap();
        answer(&store, child, vec![call("background")]).await;
        store
            .append_tool_result(child, &result("background"))
            .await
            .unwrap();
        let queued = access.send("queued", child, &[]).await.unwrap();
        let state = store.agent_state(child).await.unwrap().unwrap();
        store
            .append_model_response(
                child,
                state.latest_event.unwrap(),
                true,
                &response(vec![ModelOutput::Text("Unsolicited".into())]),
            )
            .await
            .unwrap();
        let unsolicited = store
            .agent_state(child)
            .await
            .unwrap()
            .unwrap()
            .latest_event
            .unwrap();

        store
            .consume_messages(child, Some(unsolicited), true)
            .await
            .unwrap();
        store
            .interrupt_agent("interrupt", child, true, None)
            .await
            .unwrap();
        let state = store.agent_state(child).await.unwrap().unwrap();
        store
            .settle_interrupt(child, state.latest_event, &[])
            .await
            .unwrap();
        let interrupted = access.wait_for_turn_end(child, queued).await.unwrap();
        assert!(interrupted.cursor > unsolicited);
        assert_eq!(interrupted.payload, TurnEnd::Interrupted);
        access.send("later", child, &[]).await.unwrap();
        answer(&store, child, vec![ModelOutput::Text("Later".into())]).await;
        let repeated = access.wait_for_turn_end(child, queued).await.unwrap();
        assert_eq!(repeated, interrupted);
    });
}

#[test]
fn restart_recovers_closed_scopes_and_operation_receipts() {
    let path = std::env::temp_dir().join(format!("fleet-scopes-{}.redb", std::process::id()));
    futures_executor::block_on(async {
        let (child, message, kept) = {
            let store = Store::open(&path).unwrap();
            root(&store).await;
            let access = store.agent_access(1.into()).for_call("drive".into());
            let child = access
                .create("child", &role(), &JsonObject::new())
                .await
                .unwrap();
            let other = access
                .create("other", &role(), &JsonObject::new())
                .await
                .unwrap();
            assert_ne!(child, other);
            let message = access.send("queued", child, &[]).await.unwrap();
            let kept = access.send("kept", 1.into(), &[]).await.unwrap();
            let dropped = access.send("dropped", 1.into(), &[]).await.unwrap();
            access.withdraw("withdraw", dropped).await.unwrap();
            store
                .append_tool_result(1.into(), &result("drive"))
                .await
                .unwrap();
            (child, message, kept)
        };
        let store = Store::open(&path).unwrap();
        let remaining = store.reconcile_agent_scopes().await.unwrap();
        assert_eq!(remaining, 0);
        drop(store);
        let store = Store::open(&path).unwrap();
        let ended = summary(&store, 1.into(), child).await;
        assert_eq!(state(&ended), ChildState::Ended);
        let access = store.agent_access(1.into()).for_call("drive".into());
        let repeated = access
            .create("child", &role(), &JsonObject::new())
            .await
            .unwrap();
        assert_eq!(repeated, child);
        let error = access.wait_for_turn_end(child, message).await.unwrap_err();
        assert_matches!(error, StoreError::MessageNotFound);
        let error = access
            .send("queued", child, &[ContentBlock::Text("Different".into())])
            .await
            .unwrap_err();
        assert_matches!(error, StoreError::IdempotencyConflict);
        let repeated = access.send("kept", 1.into(), &[]).await.unwrap();
        let dropped = access.send("dropped", 1.into(), &[]).await.unwrap();
        access.withdraw("withdraw", dropped).await.unwrap();
        assert_eq!(repeated, kept);
        assert_eq!(pending(&store, 1.into()).await, []);
    });
    std::fs::remove_file(path).unwrap();
}

#[test]
fn calls_queue_messages_to_their_own_agent_after_a_persons() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        root(&store).await;
        let state = store.agent_state(1.into()).await.unwrap().unwrap();
        store.park(1.into(), state.latest_event).await.unwrap();
        let access = store.agent_access(1.into()).for_call("drive".into());
        let mut wakes = pin!(store.wakes());
        while wakes.next().await.unwrap().unwrap() != Wake::Idle {}

        let tick = access.send("tick", 1.into(), &[]).await.unwrap();
        let wake = ready(pin!(wakes.next().map(Option::unwrap)));
        let repeated = access.send("tick", 1.into(), &[]).await.unwrap();
        store
            .send_message("person", 1.into(), &person(2))
            .await
            .unwrap();
        assert_eq!(
            pending(&store, 1.into()).await,
            [
                (2.into(), MessageOrigin::Client),
                (tick, MessageOrigin::ToolCall("drive".into())),
            ]
        );
        let revision = store.messages(1.into(), None).await.unwrap().revision;
        let mut changes = pin!(store.updates(1.into(), revision));
        assert!(changes.as_mut().now_or_never().is_none());

        store
            .append_tool_result(1.into(), &result("drive"))
            .await
            .unwrap();
        let remaining = store.reconcile_agent_scopes().await.unwrap();
        let late = access.send("late", 1.into(), &[]).await.unwrap_err();

        assert_eq!(wake, Wake::Reconcile(1.into()));
        assert_eq!(repeated, tick);
        assert_eq!(remaining, 0);
        assert_matches!(late, StoreError::ScopeClosed);
        let changes = ready(changes.as_mut());
        assert_eq!(changes.messages, [MessageRecord::Consumed(tick)]);
        assert_eq!(changes.events.len(), 2);
        assert_eq!(
            changes.tool_calls,
            [ToolCallRecord::Resolved {
                id: "drive".into(),
                subagents: 0,
            }]
        );
        assert_eq!(
            pending(&store, 1.into()).await,
            [(2.into(), MessageOrigin::Client)]
        );
    });
}

#[test]
fn calls_edit_and_withdraw_their_pending_messages() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        root(&store).await;
        let access = store.agent_access(1.into()).for_call("drive".into());
        let text = |text: &str| vec![ContentBlock::Text(text.into())];
        let first = access.send("first", 1.into(), &text("1")).await.unwrap();
        let second = access.send("second", 1.into(), &[]).await.unwrap();

        access.edit("edit", first, &text("2")).await.unwrap();
        access.edit("edit", first, &text("2")).await.unwrap();
        let conflict = access.edit("edit", first, &text("3")).await.unwrap_err();
        access.withdraw("withdraw", second).await.unwrap();
        access.withdraw("withdraw", second).await.unwrap();
        let withdrawn = access.withdraw("again", second).await.unwrap_err();
        let unknown = access.withdraw("unknown", 3.into()).await.unwrap_err();
        let input = consume(&store, 1.into()).await;
        let consumed = access.edit("late", first, &text("4")).await.unwrap_err();

        assert_matches!(conflict, StoreError::IdempotencyConflict);
        assert_matches!(withdrawn, StoreError::MessageNotPending);
        assert_matches!(unknown, StoreError::MessageNotPending);
        assert_matches!(consumed, StoreError::MessageNotPending);
        assert_eq!(
            input,
            fleet_core::EventPayload::Input(
                first,
                MessageOrigin::ToolCall("drive".into()),
                text("2")
            )
        );
        assert_eq!(pending(&store, 1.into()).await, []);
    });
}

#[test]
fn calls_change_only_their_own_messages_while_open() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        root(&store).await;
        let drive = store.agent_access(1.into()).for_call("drive".into());
        let other = store.agent_access(1.into()).for_call("other".into());
        let child = drive
            .create("child", &role(), &JsonObject::new())
            .await
            .unwrap();
        let queued = drive.send("start", child, &[]).await.unwrap();
        let theirs = other.send("kept", 1.into(), &[]).await.unwrap();
        let kept = drive.send("kept", 1.into(), &[]).await.unwrap();
        let dropped = drive.send("dropped", 1.into(), &[]).await.unwrap();
        store
            .send_message("person", 1.into(), &person(2))
            .await
            .unwrap();

        let denied = [
            drive.edit("theirs", theirs, &[]).await.unwrap_err(),
            drive.withdraw("person", 2.into()).await.unwrap_err(),
            drive.withdraw("queued", queued).await.unwrap_err(),
        ];
        drive.withdraw("withdraw", dropped).await.unwrap();
        store
            .append_tool_result(1.into(), &result("drive"))
            .await
            .unwrap();
        store.reconcile_agent_scopes().await.unwrap();
        let closed = drive.withdraw("closed", kept).await.unwrap_err();
        drive.withdraw("withdraw", dropped).await.unwrap();

        assert_matches!(
            denied,
            [
                StoreError::MessageDenied,
                StoreError::MessageDenied,
                StoreError::MessageNotPending
            ]
        );
        assert_matches!(closed, StoreError::ScopeClosed);
        assert_eq!(
            pending(&store, 1.into()).await,
            [
                (2.into(), MessageOrigin::Client),
                (theirs, MessageOrigin::ToolCall("other".into())),
            ]
        );
    });
}

#[test]
fn consumption_waits_for_input_or_withdrawal_and_survives_restart() {
    let path = std::env::temp_dir().join(format!("fleet-consumed-{}.redb", std::process::id()));
    futures_executor::block_on(async {
        let (first, second) = {
            let store = Store::open(&path).unwrap();
            root(&store).await;
            let access = store.agent_access(1.into()).for_call("drive".into());
            let first = access.send("first", 1.into(), &[]).await.unwrap();
            let second = access.send("second", 1.into(), &[]).await.unwrap();
            let mut consumed = pin!(access.consumed(first));
            let mut withdrawn = pin!(access.consumed(second));
            assert!(consumed.as_mut().now_or_never().is_none());
            assert!(withdrawn.as_mut().now_or_never().is_none());

            access.edit("edit", first, &[]).await.unwrap();
            assert!(consumed.as_mut().now_or_never().is_none());
            consume(&store, 1.into()).await;
            assert!(consumed.await.unwrap());
            assert!(withdrawn.as_mut().now_or_never().is_none());
            store
                .withdraw_message("remove", 1.into(), second)
                .await
                .unwrap();
            assert!(!withdrawn.await.unwrap());
            (first, second)
        };
        let store = Store::open(&path).unwrap();
        let access = store.agent_access(1.into()).for_call("drive".into());
        assert!(access.consumed(first).await.unwrap());
        assert!(!access.consumed(second).await.unwrap());
    });
    std::fs::remove_file(path).unwrap();
}

#[test]
fn consumption_requires_the_sender_and_an_open_scope() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        root(&store).await;
        let drive = store.agent_access(1.into()).for_call("drive".into());
        let other = store.agent_access(1.into()).for_call("other".into());
        let child = drive
            .create("child", &role(), &JsonObject::new())
            .await
            .unwrap();
        let queued = drive.send("child message", child, &[]).await.unwrap();
        let first = other.send("first", 1.into(), &[]).await.unwrap();
        let second = other.send("second", 1.into(), &[]).await.unwrap();
        let own = drive.send("own", 1.into(), &[]).await.unwrap();

        for id in [1.into(), 99.into(), queued, first] {
            let error = drive.consumed(id).await.unwrap_err();
            assert_matches!(error, StoreError::MessageDenied);
        }
        consume(&store, 1.into()).await;
        other.withdraw("remove", second).await.unwrap();
        for id in [first, second] {
            let error = drive.consumed(id).await.unwrap_err();
            assert_matches!(error, StoreError::MessageDenied);
        }
        let error = store
            .agent_access(1.into())
            .consumed(own)
            .await
            .unwrap_err();
        assert_matches!(error, StoreError::ScopeClosed);

        let mut wait = pin!(drive.consumed(own));
        assert!(wait.as_mut().now_or_never().is_none());
        store
            .append_tool_result(1.into(), &result("drive"))
            .await
            .unwrap();
        let error = wait.await.unwrap_err();
        assert_matches!(error, StoreError::ScopeClosed);
        assert_eq!(pending(&store, 1.into()).await, []);
        let error = other.consumed(own).await.unwrap_err();
        assert_matches!(error, StoreError::MessageDenied);
    });
}

#[test]
fn nested_calls_send_as_the_driving_call() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        root(&store).await;
        let drive = store.agent_access(1.into()).for_call("drive".into());
        let nested = drive.clone().nested(vec![(0, "a".into())]);

        let outer = drive.send("tick", 1.into(), &[]).await.unwrap();
        let inner = nested.send("tick", 1.into(), &[]).await.unwrap();
        nested.withdraw("withdraw", outer).await.unwrap();

        assert_ne!(inner, outer);
        assert_eq!(
            pending(&store, 1.into()).await,
            [(inner, MessageOrigin::ToolCall("drive".into()))]
        );
        assert!(!nested.consumed(outer).await.unwrap());
        consume(&store, 1.into()).await;
        assert!(drive.consumed(inner).await.unwrap());
    });
}

#[cfg(feature = "blobs")]
#[test]
fn calls_can_attach_images_from_another_agent_by_id() {
    use fleet_kit::Blobs as _;
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        root(&store).await;
        let access = store.agent_access(1.into()).for_call("drive".into());
        let first = access
            .create("first", &role(), &JsonObject::new())
            .await
            .unwrap();
        let second = access
            .create("second", &role(), &JsonObject::new())
            .await
            .unwrap();
        let image = include_bytes!("fixtures/image.png");
        let (id, _) = store
            .agent_blobs(first)
            .put("image/png", image)
            .await
            .unwrap();
        let content = [ContentBlock::Attachment(fleet_core::Attachment {
            blob_id: id,
            media_type: "image/png".into(),
            name: None,
        })];
        access.send("image", second, &content).await.unwrap();
        let tick = access.send("tick", 1.into(), &[]).await.unwrap();
        access.edit("edit", tick, &content).await.unwrap();
        let messages = store.messages(1.into(), None).await.unwrap().value;
        assert_matches!(messages.last().unwrap(), MessageRecord::Pending { message, .. } if message.content == content);
        assert_eq!(
            store.agent_blobs(second).read(id, 1000).await.unwrap(),
            image
        );
    });
}
