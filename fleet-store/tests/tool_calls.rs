//! Tests for access to an agent's own tool calls.

#![cfg(test)]
#![cfg(feature = "tool-calls")]

use core::{assert_matches, pin::pin};
use fleet_core::{
    Agent, ClientStore as _, Compaction, Configured, ContentBlock, JsonObject, Message,
    MessageMode, MessageOrigin, ModelOutput, ModelProvenance, ModelResponse, ModelUsage,
    RuntimeStore as _, ToolCall, ToolCallId, ToolKey, ToolOutput, ToolResult,
};
use fleet_kit::{MessageCounts, PendingToolCall, TaskStatus};
use fleet_store::{Store, StoreError, ToolCallAccess};
use futures_util::future::{self, Either};
use std::collections::{BTreeMap, BTreeSet};

fn message(id: u128, mode: MessageMode) -> Message {
    Message {
        id: id.into(),
        origin: MessageOrigin::Client,
        mode,
        content: vec![ContentBlock::Text("Hello".into())],
    }
}

fn call(id: &str) -> ToolCall {
    ToolCall {
        id: id.into(),
        tool: ToolKey::Tool("task".into()),
        is_async: id != "foreground",
        input: JsonObject::new(),
    }
}

const fn usage() -> ModelUsage {
    ModelUsage {
        input: 1,
        output: 1,
        cache_read: 0,
        cache_write: 0,
        context: 2,
    }
}

fn response(calls: &[&str]) -> ModelResponse {
    ModelResponse {
        output: calls
            .iter()
            .map(|id| ModelOutput::ToolCall(call(id)))
            .collect(),
        usage: usage(),
        provenance: ModelProvenance {
            provider_id: "provider".into(),
            model_id: "model".into(),
        },
        continuation_token: None,
    }
}

fn pending(id: &str) -> PendingToolCall {
    PendingToolCall {
        id: id.into(),
        tool: ToolKey::Tool("task".into()),
        is_async: true,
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

/// Creates an agent whose first response calls `drive` and the given calls.
async fn agent(store: &Store, calls: &[&str]) {
    let agent = Agent {
        id: 1.into(),
        role: Configured {
            name: "assistant".into(),
            config: JsonObject::new(),
        },
        extensions: JsonObject::new(),
    };
    store
        .create_agent("create", &agent, Some(&message(1, MessageMode::Queue)))
        .await
        .unwrap();
    store.consume_messages(agent.id, None, true).await.unwrap();
    let calls = [&["drive"], calls].concat();
    store
        .append_model_response(agent.id, 0.into(), false, &response(&calls))
        .await
        .unwrap();
}

/// Binds a handle to a call of the agent.
async fn bind(store: &Store, call: &str, task_handle: &str) -> Result<(), StoreError> {
    store
        .tool_call_access(1.into(), call.into())
        .bind(task_handle)
        .await
}

/// Appends a response with the given calls.
async fn respond(store: &Store, calls: &[&str]) {
    let latest = store
        .agent_state(1.into())
        .await
        .unwrap()
        .unwrap()
        .latest_event;
    store
        .append_model_response(1.into(), latest.unwrap(), false, &response(calls))
        .await
        .unwrap();
}

/// Returns the statuses that the state seen from a call of the agent reports for handles, where
/// no call declares a handle.
async fn statuses(
    store: &Store,
    call: &str,
    task_handles: &[&str],
) -> BTreeMap<String, TaskStatus> {
    let task_handles = task_handles.iter().map(|handle| (*handle).into());
    store
        .tool_call_access(1.into(), call.into())
        .state(None, &task_handles.collect::<Vec<_>>(), &BTreeMap::new())
        .await
        .unwrap()
        .task_handles
}

fn declared(calls: &[(&str, &str)]) -> BTreeMap<ToolCallId, String> {
    calls
        .iter()
        .map(|(call, handle)| ((*call).into(), (*handle).into()))
        .collect()
}

fn handles(statuses: &[(&str, TaskStatus)]) -> BTreeMap<String, TaskStatus> {
    statuses
        .iter()
        .map(|(handle, status)| ((*handle).into(), status.clone()))
        .collect()
}

/// Returns the output of `future` if it is ready once the store has answered a few more requests.
///
/// The store answers requests in order, so a read that does not wait is ready by then.
async fn ready<F: Future + Unpin>(store: &Store, future: F) -> Option<F::Output> {
    let requests = async {
        for _ in 0..8 {
            store.agent_state(1.into()).await.unwrap();
        }
    };
    match future::select(future, pin!(requests)).await {
        Either::Left((output, _)) => Some(output),
        Either::Right(((), _)) => None,
    }
}

/// Returns the outputs of `future` and of `event`, which `future` waits for.
async fn woken<T, U>(
    store: &Store,
    future: impl Future<Output = T>,
    event: impl Future<Output = U>,
) -> (T, U) {
    let mut future = pin!(future);
    assert!(ready(store, &mut future).await.is_none());
    let event = event.await;
    (ready(store, future).await.unwrap(), event)
}

async fn revision(access: &ToolCallAccess) -> fleet_kit::Revision {
    access
        .state(None, &[], &BTreeMap::new())
        .await
        .unwrap()
        .revision
}

#[cfg(feature = "subagents")]
#[test]
fn acceptance_commits_one_input_in_queue_order_and_survives_replay() {
    use fleet_core::{EventPayload, StallReason};
    use fleet_kit::Agents as _;
    use futures_util::TryStreamExt as _;

    futures_executor::block_on(async {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("store");
        let (first, second) = {
            let store = Store::open(&path).unwrap();
            agent(&store, &["foreground"]).await;
            let access = store.tool_call_access(1.into(), "foreground".into());
            let producer = store.agent_access(1.into()).for_call("drive".into());
            store
                .send_message("client", 1.into(), &message(2, MessageMode::Queue))
                .await
                .unwrap();
            let before = revision(&access).await;
            assert!(!access.accept_message(before).await.unwrap());
            assert_eq!(revision(&access).await, before);

            let first = producer.send("first", 1.into(), &[]).await.unwrap();
            let second = producer.send("second", 1.into(), &[]).await.unwrap();
            store
                .move_message("move", 1.into(), second, Some(first))
                .await
                .unwrap();
            producer
                .edit("edit", second, &[ContentBlock::Text("updated".into())])
                .await
                .unwrap();
            let state = store.agent_state(1.into()).await.unwrap().unwrap();
            let reason = StallReason::RoleNotFound {
                role: "assistant".into(),
            };
            store
                .stall(
                    1.into(),
                    state.latest_event,
                    state.stall_token,
                    &reason,
                    None,
                )
                .await
                .unwrap();

            let at = revision(&access).await;
            let (consumed, accepted) =
                woken(&store, producer.consumed(second), access.accept_message(at)).await;
            assert!(accepted.unwrap());
            assert!(consumed.unwrap());
            let state = store.agent_state(1.into()).await.unwrap().unwrap();
            assert!(state.is_stalled);
            (first, second)
        };

        let store = Store::open(&path).unwrap();
        let retry = store.tool_call_access(1.into(), "foreground".into());
        let at = revision(&retry).await;
        assert!(retry.accept_message(at).await.unwrap());
        assert_eq!(revision(&retry).await, at);
        store
            .append_tool_result(1.into(), &result("drive"))
            .await
            .unwrap();
        let events = store
            .events(1.into(), 4.into(), Some(1.into()))
            .map_ok(|event| event.payload)
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        let origin = MessageOrigin::ToolCall("drive".into());
        assert_eq!(
            events,
            [
                EventPayload::ToolResult(result("drive")),
                EventPayload::Input(first, origin.clone(), vec![]),
                EventPayload::Input(second, origin, vec![ContentBlock::Text("updated".into())]),
            ]
        );
        store
            .withdraw_message("client remains", 1.into(), 2.into())
            .await
            .unwrap();
    });
}

#[test]
fn a_withdrawal_or_producer_flush_wins_over_stale_acceptance() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        agent(&store, &["foreground", "other"]).await;
        let access = store.tool_call_access(1.into(), "foreground".into());
        let send = async |id, call: &str| {
            let mut input = message(id, MessageMode::Queue);
            input.origin = MessageOrigin::ToolCall(call.into());
            store
                .send_message(&id.to_string(), 1.into(), &input)
                .await
                .unwrap();
        };
        send(2, "drive").await;
        send(3, "other").await;
        let before = revision(&access).await;
        store
            .withdraw_message("withdraw", 1.into(), 2.into())
            .await
            .unwrap();
        assert!(!access.accept_message(before).await.unwrap());
        store
            .withdraw_message("still pending", 1.into(), 3.into())
            .await
            .unwrap();
        let before = revision(&access).await;
        assert!(!access.accept_message(before).await.unwrap());

        let (changed, ()) = woken(
            &store,
            access.state(Some(before), &[], &BTreeMap::new()),
            async {
                send(4, "drive").await;
                store
                    .append_tool_result(1.into(), &result("drive"))
                    .await
                    .unwrap();
                send(5, "other").await;
            },
        )
        .await;
        let current = changed.unwrap();
        assert!(access.accept_message(current.revision).await.unwrap());
        store
            .withdraw_message("not taken", 1.into(), 5.into())
            .await
            .unwrap();
    });
}

#[test]
fn pending_steering_takes_priority_even_behind_a_tool_message() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        agent(&store, &["foreground"]).await;
        let access = store.tool_call_access(1.into(), "foreground".into());
        let mut input = message(2, MessageMode::Queue);
        input.origin = MessageOrigin::ToolCall("drive".into());
        store.send_message("send", 1.into(), &input).await.unwrap();
        store
            .send_message("steer", 1.into(), &message(3, MessageMode::Steer))
            .await
            .unwrap();

        let at = revision(&access).await;
        assert!(!access.accept_message(at).await.unwrap());
        assert_eq!(revision(&access).await, at);
        store
            .withdraw_message("not accepted", 1.into(), input.id)
            .await
            .unwrap();
    });
}

#[cfg(feature = "subagents")]
#[test]
fn closing_the_parent_fences_acceptance_before_reconciliation() {
    use fleet_kit::Agents as _;

    futures_executor::block_on(async {
        for interrupt in [false, true] {
            let store = Store::memory().unwrap();
            agent(&store, &[]).await;
            let parent = store.agent_access(1.into()).for_call("drive".into());
            let role = Configured {
                name: "assistant".into(),
                config: JsonObject::new(),
            };
            let child = parent
                .create("child", &role, &JsonObject::new())
                .await
                .unwrap();
            parent.send("start", child, &[]).await.unwrap();
            store.consume_messages(child, None, true).await.unwrap();
            let calls = response(&["foreground", "producer"]);
            store
                .append_model_response(child, 0.into(), false, &calls)
                .await
                .unwrap();
            let access = store.tool_call_access(child, "foreground".into());
            let producer = store.agent_access(child).for_call("producer".into());
            producer.send("tick", child, &[]).await.unwrap();
            let at = revision(&access).await;

            if interrupt {
                store
                    .interrupt_tool_calls("stop", 1.into(), &["drive".into()])
                    .await
                    .unwrap();
            } else {
                store
                    .append_tool_result(1.into(), &result("drive"))
                    .await
                    .unwrap();
            }

            let error = access.accept_message(at).await.unwrap_err();
            assert_matches!(error, StoreError::ScopeClosed);
            let state = store.agent_state(child).await.unwrap().unwrap();
            assert_eq!(state.latest_event, Some(1.into()));
            assert!(state.has_pending_messages);
        }
    });
}

#[test]
fn only_open_foreground_calls_can_accept_input() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        agent(&store, &["foreground"]).await;
        let background = store.tool_call_access(1.into(), "drive".into());
        let access = store.tool_call_access(1.into(), "foreground".into());
        let mut input = message(2, MessageMode::Queue);
        input.origin = MessageOrigin::ToolCall("drive".into());
        store.send_message("send", 1.into(), &input).await.unwrap();
        let at = revision(&access).await;
        let error = background.accept_message(at).await.unwrap_err();
        assert_matches!(error, StoreError::Conflict(_));
        store
            .detach_tool_call(1.into(), &"foreground".into(), &result("foreground").output)
            .await
            .unwrap();
        let at = revision(&access).await;
        let error = access.accept_message(at).await.unwrap_err();
        assert_matches!(error, StoreError::Conflict(_));
        store
            .interrupt_tool_calls("stop", 1.into(), &["foreground".into()])
            .await
            .unwrap();
        let error = access.accept_message(at).await.unwrap_err();
        assert_matches!(error, StoreError::ScopeClosed);
        store
            .withdraw_message("not accepted", 1.into(), 2.into())
            .await
            .unwrap();
    });
}

#[cfg(feature = "subagents")]
#[test]
fn either_order_releases_the_foreground_wait_without_a_revision_change() {
    use fleet_kit::{Agents as _, TaskWait};
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        agent(&store, &["foreground"]).await;
        let foreground = store.tool_call_access(1.into(), "foreground".into());
        let producer = store.agent_access(1.into()).for_call("drive".into());
        let id = producer.send("tick", 1.into(), &[]).await.unwrap();
        let revision = foreground
            .state(None, &[], &BTreeMap::new())
            .await
            .unwrap()
            .revision;
        let wait = || foreground.wait(revision, TaskWait::All(vec!["drive".into()]));
        let mut first = pin!(wait());
        assert!(ready(&store, &mut first).await.is_none());

        let mut consumed = Box::pin(producer.consumed(id));
        assert!(ready(&store, &mut consumed).await.is_none());
        let error = ready(&store, first).await.unwrap().unwrap_err();
        assert_matches!(error, StoreError::Conflict(_));
        let error = ready(&store, pin!(wait())).await.unwrap().unwrap_err();
        assert_matches!(error, StoreError::Conflict(_));
        assert!(ready(&store, &mut consumed).await.is_none());

        drop(consumed);
        let steer = message(2, MessageMode::Steer);
        let (woke, sent) = woken(
            &store,
            wait(),
            store.send_message("steer", 1.into(), &steer),
        )
        .await;
        sent.unwrap();
        woke.unwrap();
        foreground
            .wait(revision, TaskWait::All(vec!["foreground".into()]))
            .await
            .unwrap();
    });
}

#[cfg(feature = "subagents")]
#[test]
fn only_the_current_driving_attempts_timer_allows_pending_consumption() {
    use fleet_kit::Agents as _;
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        agent(&store, &["foreground"]).await;
        let access = || store.tool_call_access(1.into(), "foreground".into());
        let messages = store.agent_access(1.into()).for_call("foreground".into());
        let id = messages.send("tick", 1.into(), &[]).await.unwrap();
        let nested = access().nested(vec![(0, "inner".into())]);
        nested.detaching();
        let error = messages.consumed(id).await.unwrap_err();
        assert_matches!(error, StoreError::Conflict(_));

        let attempt = access();
        attempt.detaching();
        assert!(ready(&store, pin!(messages.consumed(id))).await.is_none());
        drop(attempt);
        let error = messages.consumed(id).await.unwrap_err();
        assert_matches!(error, StoreError::Conflict(_));
        messages.withdraw("remove", id).await.unwrap();
        assert!(!messages.consumed(id).await.unwrap());
    });
}

#[test]
fn handles_resolve_among_calls_in_context_since_the_latest_compaction() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        let respond = async |latest: u128, calls: &[&str]| {
            store
                .append_model_response(1.into(), latest.into(), false, &response(calls))
                .await
                .unwrap();
            for id in calls {
                bind(&store, id, id).await.unwrap();
            }
        };
        agent(&store, &["a", "b"]).await;
        bind(&store, "a", "a").await.unwrap();
        bind(&store, "b", "b").await.unwrap();
        store
            .append_tool_result(1.into(), &result("a"))
            .await
            .unwrap();
        store
            .append_tool_result(1.into(), &result("drive"))
            .await
            .unwrap();
        respond(3, &["c"]).await;
        respond(4, &["d"]).await;
        store
            .append_compaction(
                1.into(),
                5.into(),
                &Compaction {
                    last_event: 4.into(),
                    input: vec![],
                    pending_tool_calls: vec![call("b"), call("c")],
                    usage: usage(),
                },
            )
            .await
            .unwrap();
        respond(6, &["e", "f"]).await;
        respond(7, &["g"]).await;
        store
            .append_tool_result(1.into(), &result("d"))
            .await
            .unwrap();

        let statuses = statuses(&store, "e", &["a", "b", "c", "d", "e", "f", "g"]).await;
        let state = store
            .tool_call_access(1.into(), "e".into())
            .state(None, &[], &BTreeMap::new())
            .await
            .unwrap();

        assert_eq!(
            statuses,
            handles(&[
                ("a", TaskStatus::Unknown),
                ("b", TaskStatus::Pending("b".into())),
                ("c", TaskStatus::Pending("c".into())),
                ("d", TaskStatus::Completed("d".into())),
                ("e", TaskStatus::Pending("e".into())),
                ("f", TaskStatus::Pending("f".into())),
                ("g", TaskStatus::Unknown),
            ])
        );
        assert_eq!(
            state.pending_tool_calls,
            [pending("b"), pending("c"), pending("f"), pending("g")]
        );
    });
}

#[test]
fn handles_are_bound_to_one_unresolved_call() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        agent(&store, &["a", "b"]).await;

        bind(&store, "a", "x").await.unwrap();
        bind(&store, "a", "x").await.unwrap();
        bind(&store, "a", "y").await.unwrap();
        let taken = bind(&store, "b", "x").await.unwrap_err();
        let running = statuses(&store, "drive", &["x", "y"]).await;
        store
            .append_tool_result(1.into(), &result("a"))
            .await
            .unwrap();
        bind(&store, "b", "x").await.unwrap();
        let closed = bind(&store, "a", "z").await.unwrap_err();
        store
            .append_model_response(1.into(), 2.into(), false, &response(&["c"]))
            .await
            .unwrap();
        bind(&store, "c", "y").await.unwrap();
        let reused = statuses(&store, "drive", &["x", "y"]).await;

        assert_matches!(taken, StoreError::TaskHandleInUse);
        assert_matches!(closed, StoreError::ScopeClosed);
        assert_eq!(
            running,
            handles(&[
                ("x", TaskStatus::Pending("a".into())),
                ("y", TaskStatus::Pending("a".into())),
            ])
        );
        assert_eq!(
            reused,
            handles(&[
                ("x", TaskStatus::Pending("b".into())),
                ("y", TaskStatus::Completed("a".into())),
            ])
        );
    });
}

#[test]
fn handles_are_left_out_only_while_an_unbound_call_declares_them() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        agent(&store, &["long", "spawn", "task"]).await;
        bind(&store, "task", "786f").await.unwrap();
        let access = store.tool_call_access(1.into(), "drive".into());
        let task_handles = ["786f".into(), "mistyped".into(), "tests".into()];

        let state = access
            .state(None, &task_handles, &declared(&[("spawn", "tests")]))
            .await
            .unwrap();

        assert_eq!(
            state.task_handles,
            handles(&[
                ("786f", TaskStatus::Pending("task".into())),
                ("mistyped", TaskStatus::Unknown),
            ])
        );
    });
}

#[test]
fn declared_handles_are_reported_once_bound_whichever_call_runs_first() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        agent(&store, &["build", "tests", "wait"]).await;
        let access = store.tool_call_access(1.into(), "wait".into());
        let task_handles = ["build".into(), "tests".into()];
        let declared = declared(&[("build", "build"), ("tests", "tests")]);

        bind(&store, "build", "build").await.unwrap();
        let held = access.state(None, &task_handles, &declared).await.unwrap();
        let (bound, binding) = woken(
            &store,
            access.state(Some(held.revision), &task_handles, &declared),
            bind(&store, "tests", "tests"),
        )
        .await;
        binding.unwrap();
        let bound = bound.unwrap();

        assert_eq!(
            held.task_handles,
            handles(&[("build", TaskStatus::Pending("build".into()))])
        );
        assert_eq!(
            bound.task_handles,
            handles(&[
                ("build", TaskStatus::Pending("build".into())),
                ("tests", TaskStatus::Pending("tests".into())),
            ])
        );
    });
}

#[test]
fn reused_handles_are_left_out_until_bound_again() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        agent(&store, &["x"]).await;
        bind(&store, "x", "tests").await.unwrap();
        store
            .append_tool_result(1.into(), &result("x"))
            .await
            .unwrap();
        respond(&store, &["spawn", "wait"]).await;
        let access = store.tool_call_access(1.into(), "wait".into());
        let task_handles = ["tests".into()];
        let declared = declared(&[("spawn", "tests")]);

        let held = access.state(None, &task_handles, &declared).await.unwrap();
        let (bound, binding) = woken(
            &store,
            access.state(Some(held.revision), &task_handles, &declared),
            bind(&store, "spawn", "tests"),
        )
        .await;
        binding.unwrap();
        let bound = bound.unwrap();

        assert_eq!(held.task_handles, handles(&[]));
        assert_eq!(
            bound.task_handles,
            handles(&[("tests", TaskStatus::Pending("spawn".into()))])
        );
    });
}

#[test]
fn declared_handles_are_reported_once_their_unbound_calls_resolve() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        agent(&store, &["x", "holder"]).await;
        bind(&store, "x", "build").await.unwrap();
        bind(&store, "holder", "tests").await.unwrap();
        store
            .append_tool_result(1.into(), &result("x"))
            .await
            .unwrap();
        respond(&store, &["late", "refused", "wait"]).await;
        let access = store.tool_call_access(1.into(), "wait".into());
        let task_handles = ["build".into(), "tests".into()];
        let declared = declared(&[("late", "build"), ("refused", "tests")]);

        let refused = bind(&store, "refused", "tests").await.unwrap_err();
        let held = access.state(None, &task_handles, &declared).await.unwrap();
        let (holder, _) = woken(
            &store,
            access.state(Some(held.revision), &task_handles, &declared),
            store.append_tool_result(1.into(), &result("holder")),
        )
        .await;
        let holder = holder.unwrap();
        let (late, _) = woken(
            &store,
            access.state(Some(holder.revision), &task_handles, &declared),
            store.append_tool_result(1.into(), &result("late")),
        )
        .await;
        let late = late.unwrap();
        let (resolved, _) = woken(
            &store,
            access.state(Some(late.revision), &task_handles, &declared),
            store.append_tool_result(1.into(), &result("refused")),
        )
        .await;
        let resolved = resolved.unwrap();

        assert_matches!(refused, StoreError::TaskHandleInUse);
        assert_eq!(
            held.task_handles,
            handles(&[("tests", TaskStatus::Pending("holder".into()))])
        );
        assert_eq!(holder.task_handles, handles(&[]));
        assert_eq!(
            late.task_handles,
            handles(&[("build", TaskStatus::Completed("x".into()))])
        );
        assert_eq!(
            resolved.task_handles,
            handles(&[
                ("build", TaskStatus::Completed("x".into())),
                ("tests", TaskStatus::Completed("holder".into())),
            ])
        );
    });
}

#[test]
fn unbound_calls_of_earlier_responses_hold_their_declared_handles() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        agent(&store, &["spawn"]).await;
        respond(&store, &["wait"]).await;
        let access = store.tool_call_access(1.into(), "wait".into());
        let task_handles = ["tests".into()];
        let declared = declared(&[("spawn", "tests")]);

        let unbound = access.unbound_calls().await.unwrap();
        let held = access.state(None, &task_handles, &declared).await.unwrap();
        let (resolved, _) = woken(
            &store,
            access.state(Some(held.revision), &task_handles, &declared),
            store.append_tool_result(1.into(), &result("spawn")),
        )
        .await;
        let resolved = resolved.unwrap();

        assert_eq!(unbound, [call("drive"), call("spawn")]);
        assert_eq!(held.task_handles, handles(&[]));
        assert_eq!(
            resolved.task_handles,
            handles(&[("tests", TaskStatus::Unknown)])
        );
    });
}

#[test]
fn bindings_survive_a_restart() {
    let path = std::env::temp_dir().join(format!("fleet-handles-{}.redb", std::process::id()));
    futures_executor::block_on(async {
        {
            let store = Store::open(&path).unwrap();
            agent(&store, &["spawn"]).await;
            bind(&store, "spawn", "x").await.unwrap();
        }
        let store = Store::open(&path).unwrap();

        let statuses = statuses(&store, "drive", &["x"]).await;

        assert_eq!(
            statuses,
            handles(&[("x", TaskStatus::Pending("spawn".into()))])
        );
    });
    std::fs::remove_file(&path).unwrap();
}

#[test]
fn calls_keep_their_handles_once_resolved() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        agent(&store, &["a", "b"]).await;
        bind(&store, "a", "x").await.unwrap();
        bind(&store, "a", "y").await.unwrap();
        store
            .append_tool_result(1.into(), &result("a"))
            .await
            .unwrap();

        let calls = BTreeSet::from(["a".into(), "b".into(), "unknown".into()]);
        let handles = store.task_handles(1.into(), calls).await.unwrap();
        let unknown_agent = store
            .task_handles(2.into(), BTreeSet::new())
            .await
            .unwrap_err();

        assert_eq!(
            handles,
            BTreeMap::from([
                ("a".into(), BTreeSet::from(["x".into(), "y".into()])),
                ("b".into(), BTreeSet::new()),
            ])
        );
        assert_matches!(unknown_agent, StoreError::AgentNotFound);
    });
}

#[test]
fn state_reports_detached_calls_as_async() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        agent(&store, &[]).await;
        let sync = ToolCall {
            is_async: false,
            ..call("sync")
        };
        let response = ModelResponse {
            output: vec![ModelOutput::ToolCall(sync.clone())],
            ..response(&[])
        };
        let detach = result("sync").output;
        let access = store.tool_call_access(1.into(), "drive".into());

        store
            .append_model_response(1.into(), 1.into(), false, &response)
            .await
            .unwrap();
        let before = access.state(None, &[], &BTreeMap::new()).await.unwrap();
        store
            .detach_tool_call(1.into(), &"sync".into(), &detach)
            .await
            .unwrap();
        let after = access.state(None, &[], &BTreeMap::new()).await.unwrap();

        let detached = PendingToolCall {
            id: "sync".into(),
            ..pending("sync")
        };
        assert_eq!(
            before.pending_tool_calls,
            [PendingToolCall {
                is_async: false,
                ..detached.clone()
            }]
        );
        assert_eq!(after.pending_tool_calls, [detached]);
    });
}

#[test]
fn state_counts_messages_since_the_driving_call() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        agent(&store, &["task"]).await;
        let access = store.tool_call_access(1.into(), "drive".into());

        let state = access.state(None, &[], &BTreeMap::new()).await.unwrap();
        assert_eq!(state.messages, MessageCounts::default());

        store
            .send_message("steer", 1.into(), &message(2, MessageMode::Steer))
            .await
            .unwrap();
        let queued = Message {
            origin: MessageOrigin::ToolCall("task".into()),
            ..message(3, MessageMode::Queue)
        };
        store
            .send_message("queue", 1.into(), &queued)
            .await
            .unwrap();
        let latest = store
            .agent_state(1.into())
            .await
            .unwrap()
            .unwrap()
            .latest_event;
        store
            .consume_messages(1.into(), latest, false)
            .await
            .unwrap();

        let state = access.state(None, &[], &BTreeMap::new()).await.unwrap();
        assert_eq!(
            state.messages,
            MessageCounts {
                steering: 1,
                queued: 1,
            }
        );
        store
            .append_tool_result(1.into(), &result("task"))
            .await
            .unwrap();
        let after = access.state(None, &[], &BTreeMap::new()).await.unwrap();
        assert_eq!(after.messages, state.messages);
    });
}

#[test]
fn state_stops_counting_withdrawn_messages() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        agent(&store, &[]).await;
        let access = store.tool_call_access(1.into(), "drive".into());
        store
            .send_message("steer", 1.into(), &message(2, MessageMode::Steer))
            .await
            .unwrap();
        let sent = access.state(None, &[], &BTreeMap::new()).await.unwrap();
        assert_eq!(sent.messages.steering, 1);

        let (state, ()) = woken(
            &store,
            access.state(Some(sent.revision), &[], &BTreeMap::new()),
            async {
                store
                    .withdraw_message("withdraw", 1.into(), 2.into())
                    .await
                    .unwrap();
            },
        )
        .await;
        assert_eq!(state.unwrap().messages, MessageCounts::default());
    });
}

#[test]
fn state_waits_for_a_newer_revision() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        agent(&store, &[]).await;
        let access = store.tool_call_access(1.into(), "drive".into());
        let current = access.state(None, &[], &BTreeMap::new()).await.unwrap();

        let (state, ()) = future::join(
            access.state(Some(current.revision), &[], &BTreeMap::new()),
            async {
                store
                    .send_message("steer", 1.into(), &message(2, MessageMode::Steer))
                    .await
                    .unwrap();
            },
        )
        .await;
        let state = state.unwrap();
        assert!(state.revision > current.revision);
        assert_eq!(state.messages.steering, 1);
    });
}

#[test]
fn interrupt_targets_other_calls_of_the_agent() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        agent(&store, &["a"]).await;
        let access = store.tool_call_access(1.into(), "drive".into());

        let error = access
            .interrupt("self", &["drive".into()])
            .await
            .unwrap_err();
        assert_matches!(error, StoreError::Conflict(_));

        access.interrupt("stop", &["a".into()]).await.unwrap();
        access.interrupt("stop", &["a".into()]).await.unwrap();
        let error = access.interrupt("stop", &[]).await.unwrap_err();
        assert_matches!(error, StoreError::IdempotencyConflict);
        let state = store.agent_state(1.into()).await.unwrap().unwrap();
        assert_eq!(
            state
                .tool_call_interrupt_intents
                .into_iter()
                .collect::<Vec<_>>(),
            [ToolCallId::from("a")]
        );
    });
}

#[test]
fn access_closes_once_the_driving_call_is_interrupted() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        agent(&store, &["a"]).await;
        let access = store.tool_call_access(1.into(), "drive".into());
        access.interrupt("stop", &["a".into()]).await.unwrap();
        let before = access
            .state(None, &[], &BTreeMap::new())
            .await
            .unwrap()
            .revision;

        store
            .interrupt_tool_calls("stop", 1.into(), &["drive".into()])
            .await
            .unwrap();
        let error = access
            .state(Some(before), &[], &BTreeMap::new())
            .await
            .unwrap_err();
        assert_matches!(error, StoreError::ScopeClosed);
        access.interrupt("stop", &["a".into()]).await.unwrap();
        let error = access.interrupt("stop", &[]).await.unwrap_err();
        assert_matches!(error, StoreError::IdempotencyConflict);
        let error = access.interrupt("again", &["a".into()]).await.unwrap_err();
        assert_matches!(error, StoreError::ScopeClosed);

        store
            .append_tool_result(1.into(), &result("drive"))
            .await
            .unwrap();
        let current = fleet_kit::Queries::activity(&store, 1.into(), None)
            .await
            .unwrap()
            .revision;
        let error = access
            .state(Some(current), &[], &BTreeMap::new())
            .await
            .unwrap_err();
        assert_matches!(error, StoreError::ScopeClosed);
    });
}
