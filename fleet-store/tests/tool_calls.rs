//! Tests for access to an agent's own tool calls.

#![cfg(test)]
#![cfg(feature = "tool-calls")]

use core::{assert_matches, pin::pin};
use fleet_core::{
    Agent, ClientStore as _, Compaction, Configured, ContentBlock, JsonObject, Message,
    MessageMode, ModelOutput, ModelProvenance, ModelResponse, ModelUsage, RuntimeStore as _,
    ToolCall, ToolCallId, ToolDetach, ToolKey, ToolOutput, ToolResult,
};
use fleet_kit::{MessageCounts, PendingToolCall, TaskStatus, ToolCalls as _};
use fleet_store::{Store, StoreError};
use futures_util::future::{self, Either};
use std::collections::BTreeMap;

fn message(id: u128, mode: MessageMode) -> Message {
    Message {
        id: id.into(),
        mode,
        content: vec![ContentBlock::Text("Hello".into())],
    }
}

fn call(id: &str) -> ToolCall {
    ToolCall {
        id: id.into(),
        tool: ToolKey::Tool("task".into()),
        is_async: true,
        input: JsonObject::new(),
    }
}

const fn usage() -> ModelUsage {
    ModelUsage {
        input: 1,
        output: 1,
        cache_read: 0,
        cache_write: 0,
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

/// Returns the statuses that the state seen from a call of the agent reports for handles.
async fn statuses(
    store: &Store,
    call: &str,
    task_handles: &[&str],
) -> BTreeMap<String, TaskStatus> {
    let task_handles = task_handles.iter().map(|handle| (*handle).into());
    store
        .tool_call_access(1.into(), call.into())
        .state(None, &task_handles.collect::<Vec<_>>())
        .await
        .unwrap()
        .task_handles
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
            .state(None, &[])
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
fn unknown_handles_are_left_out_until_calls_in_context_settle() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        agent(&store, &[]).await;
        let sync = ToolCall {
            is_async: false,
            ..call("detached")
        };
        let calls = ModelResponse {
            output: vec![
                ModelOutput::ToolCall(sync),
                ModelOutput::ToolCall(call("spawn")),
                ModelOutput::ToolCall(call("wait")),
            ],
            ..response(&[])
        };
        store
            .append_tool_result(1.into(), &result("drive"))
            .await
            .unwrap();
        store
            .append_model_response(1.into(), 2.into(), false, &calls)
            .await
            .unwrap();
        let access = store.tool_call_access(1.into(), "wait".into());
        let task_handles = ["x".into(), "missing".into()];
        let detach = ToolDetach {
            output: result("detached").output,
            resume: None,
        };

        let unsettled = access.state(None, &task_handles).await.unwrap();
        let (detached, detach) = woken(
            &store,
            access.state(Some(unsettled.revision), &task_handles),
            store.detach_tool_call(1.into(), &"detached".into(), &detach),
        )
        .await;
        detach.unwrap();
        let detached = detached.unwrap();
        let (bound, binding) = woken(
            &store,
            access.state(Some(detached.revision), &task_handles),
            bind(&store, "spawn", "x"),
        )
        .await;
        binding.unwrap();
        let bound = bound.unwrap();

        assert_eq!(unsettled.task_handles, handles(&[]));
        assert_eq!(detached.task_handles, handles(&[]));
        assert_eq!(
            bound.task_handles,
            handles(&[
                ("x", TaskStatus::Pending("spawn".into())),
                ("missing", TaskStatus::Unknown),
            ])
        );
    });
}

#[test]
fn completed_handles_are_left_out_until_calls_in_the_response_settle() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        agent(&store, &["x", "y"]).await;
        bind(&store, "x", "x").await.unwrap();
        bind(&store, "y", "y").await.unwrap();
        store
            .append_tool_result(1.into(), &result("x"))
            .await
            .unwrap();
        store
            .append_tool_result(1.into(), &result("y"))
            .await
            .unwrap();
        store
            .append_model_response(
                1.into(),
                3.into(),
                false,
                &response(&["spawn", "other", "wait"]),
            )
            .await
            .unwrap();
        let access = store.tool_call_access(1.into(), "wait".into());
        let task_handles = ["x".into(), "y".into()];

        let unsettled = access.state(None, &task_handles).await.unwrap();
        let (bound, binding) = woken(
            &store,
            access.state(Some(unsettled.revision), &task_handles),
            bind(&store, "spawn", "x"),
        )
        .await;
        binding.unwrap();
        let bound = bound.unwrap();
        store
            .append_tool_result(1.into(), &result("spawn"))
            .await
            .unwrap();
        let finished = access
            .state(Some(bound.revision), &task_handles)
            .await
            .unwrap();
        let (settled, _) = woken(
            &store,
            access.state(Some(finished.revision), &task_handles),
            statuses(&store, "other", &[]),
        )
        .await;
        let settled = settled.unwrap();

        assert_eq!(unsettled.task_handles, handles(&[]));
        assert_eq!(
            bound.task_handles,
            handles(&[("x", TaskStatus::Pending("spawn".into()))])
        );
        assert_eq!(finished.task_handles, handles(&[]));
        assert_eq!(
            settled.task_handles,
            handles(&[
                ("x", TaskStatus::Completed("spawn".into())),
                ("y", TaskStatus::Completed("y".into())),
            ])
        );
    });
}

#[test]
fn completed_handles_do_not_wait_for_calls_of_earlier_responses() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        agent(&store, &["x", "earlier"]).await;
        bind(&store, "x", "x").await.unwrap();
        store
            .append_tool_result(1.into(), &result("x"))
            .await
            .unwrap();
        store
            .append_model_response(1.into(), 2.into(), false, &response(&["wait"]))
            .await
            .unwrap();

        let statuses = statuses(&store, "wait", &["x", "missing"]).await;

        assert_eq!(
            statuses,
            handles(&[("x", TaskStatus::Completed("x".into()))])
        );
    });
}

#[test]
fn sibling_reads_of_unknown_handles_settle_each_other() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        agent(&store, &["bound", "resolved", "interrupted", "wait"]).await;
        bind(&store, "bound", "x").await.unwrap();
        store
            .append_tool_result(1.into(), &result("resolved"))
            .await
            .unwrap();
        store
            .tool_call_access(1.into(), "drive".into())
            .interrupt("stop", &["interrupted".into()])
            .await
            .unwrap();
        let access = store.tool_call_access(1.into(), "drive".into());
        let task_handles = ["missing".into()];

        let first = access.state(None, &task_handles).await.unwrap();
        let (drive, wait) = woken(
            &store,
            access.state(Some(first.revision), &task_handles),
            statuses(&store, "wait", &["other"]),
        )
        .await;
        let drive = drive.unwrap();

        assert_eq!(first.task_handles, handles(&[]));
        assert_eq!(
            drive.task_handles,
            handles(&[("missing", TaskStatus::Unknown)])
        );
        assert_eq!(wait, handles(&[("other", TaskStatus::Unknown)]));
    });
}

#[test]
fn bindings_and_reads_survive_a_restart() {
    let path = std::env::temp_dir().join(format!("fleet-handles-{}.redb", std::process::id()));
    futures_executor::block_on(async {
        let before = {
            let store = Store::open(&path).unwrap();
            agent(&store, &["spawn", "reader", "late"]).await;
            bind(&store, "spawn", "x").await.unwrap();
            statuses(&store, "reader", &[]).await;
            statuses(&store, "drive", &["x", "missing"]).await
        };
        let store = Store::open(&path).unwrap();

        statuses(&store, "late", &[]).await;
        let after = statuses(&store, "drive", &["x", "missing"]).await;

        assert_eq!(
            before,
            handles(&[("x", TaskStatus::Pending("spawn".into()))])
        );
        assert_eq!(
            after,
            handles(&[
                ("x", TaskStatus::Pending("spawn".into())),
                ("missing", TaskStatus::Unknown),
            ])
        );
    });
    std::fs::remove_file(&path).unwrap();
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
        let detach = ToolDetach {
            output: result("sync").output,
            resume: None,
        };
        let access = store.tool_call_access(1.into(), "drive".into());

        store
            .append_model_response(1.into(), 1.into(), false, &response)
            .await
            .unwrap();
        let before = access.state(None, &[]).await.unwrap();
        store
            .detach_tool_call(1.into(), &"sync".into(), &detach)
            .await
            .unwrap();
        let after = access.state(None, &[]).await.unwrap();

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
        agent(&store, &[]).await;
        let access = store.tool_call_access(1.into(), "drive".into());

        let state = access.state(None, &[]).await.unwrap();
        assert_eq!(state.messages, MessageCounts::default());

        store
            .send_message("steer", 1.into(), &message(2, MessageMode::Steer))
            .await
            .unwrap();
        store
            .send_message("queue", 1.into(), &message(3, MessageMode::Queue))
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

        let state = access.state(None, &[]).await.unwrap();
        assert_eq!(
            state.messages,
            MessageCounts {
                steering: 1,
                queued: 1,
            }
        );
    });
}

#[test]
fn state_waits_for_a_newer_revision() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        agent(&store, &[]).await;
        let access = store.tool_call_access(1.into(), "drive".into());
        let current = access.state(None, &[]).await.unwrap();

        let (state, ()) = future::join(access.state(Some(current.revision), &[]), async {
            store
                .send_message("steer", 1.into(), &message(2, MessageMode::Steer))
                .await
                .unwrap();
        })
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
        let before = access.state(None, &[]).await.unwrap().revision;

        store
            .interrupt_tool_calls("stop", 1.into(), &["drive".into()])
            .await
            .unwrap();
        let error = access.state(Some(before), &[]).await.unwrap_err();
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
        let error = access.state(Some(current), &[]).await.unwrap_err();
        assert_matches!(error, StoreError::ScopeClosed);
    });
}
