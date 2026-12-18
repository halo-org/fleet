//! Scratch scheduler. Real storage and listeners, native stand-ins for guest streams.
//! Direct waits only. Nested waits, stale declarations and withdrawal races need separate handling.
//! Run `cargo test -p fleet-store --features subagents,tool-calls --test tool_calls yield_waits`.

use super::{call, message, response, result};
use core::task::Poll;
use fleet_core::{
    Agent, ClientStore as _, Configured, EventPayload, JsonObject, MessageId, MessageMode,
    ModelOutput, RuntimeStore as _, ToolCallId, ToolOutput, TurnEnd,
};
use fleet_kit::{Agents as _, EventQuery, EventRecord, MessageRecord, Queries, TaskStatus};
use fleet_store::Store;
use futures_channel::oneshot;
use futures_util::{
    StreamExt as _, future,
    stream::{self, BoxStream, FuturesOrdered},
};
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Until {
    All,
    Any,
}

#[derive(Debug, PartialEq, Eq)]
enum Phase {
    Working,
    Consumption(MessageId),
    Tasks {
        until: Until,
        pending: Vec<ToolCallId>,
        unbound: usize,
    },
}

enum Frame {
    Yield(Phase),
    Detach,
    Output(&'static str),
}

type Events = BoxStream<'static, Frame>;

struct Attempt {
    background: bool,
    phase: Phase,
    events: Events,
}

#[derive(Default)]
struct Scheduler(BTreeMap<ToolCallId, Attempt>);

impl Scheduler {
    fn start(&mut self, id: &str, background: bool, events: Events) {
        self.0.insert(
            id.into(),
            Attempt {
                background,
                phase: Phase::Working,
                events,
            },
        );
    }

    fn blocked(&self) -> Option<ToolCallId> {
        self.0.iter().find_map(|(id, attempt)| {
            let Phase::Tasks {
                until,
                pending,
                unbound,
            } = &attempt.phase
            else {
                return None;
            };
            let needs_turn = |target: &ToolCallId| {
                self.0.get(target).is_some_and(|task| {
                    task.background && matches!(task.phase, Phase::Consumption(_))
                })
            };
            let blocked = match until {
                Until::All => pending.iter().any(needs_turn),
                Until::Any => {
                    *unbound == 0 && !pending.is_empty() && pending.iter().all(needs_turn)
                }
            };
            (!attempt.background && blocked).then(|| id.clone())
        })
    }

    // Prefer ready progress (including steering and withdrawal) to cutting a dependency.
    async fn step(&mut self, store: &Store) -> Option<String> {
        let (id, frame) = future::poll_fn(|cx| {
            for (id, attempt) in &mut self.0 {
                if let Poll::Ready(frame) = attempt.events.poll_next_unpin(cx) {
                    return Poll::Ready((id.clone(), frame.expect("missing output")));
                }
            }
            self.blocked().map_or(Poll::Pending, |id| {
                Poll::Ready((id, Frame::Output("needs next turn; task still running")))
            })
        })
        .await;
        let attempt = self.0.get_mut(&id).unwrap();
        match frame {
            Frame::Yield(phase) => attempt.phase = phase,
            Frame::Detach => {
                store
                    .detach_tool_call(1.into(), &id, &output("detached"))
                    .await
                    .unwrap();
                attempt.background = true;
            }
            Frame::Output(reason) => {
                self.0.remove(&id);
                let mut done = result(id.as_ref());
                done.output = output(reason);
                store.append_tool_result(1.into(), &done).await.unwrap();
                return Some(format!("{id}: {reason}"));
            }
        }
        None
    }

    async fn next_result(&mut self, store: &Store) -> String {
        loop {
            if let Some(reason) = self.step(store).await {
                return reason;
            }
        }
    }
}

fn output(reason: &str) -> ToolOutput {
    ToolOutput {
        content: vec![fleet_core::ContentBlock::Text(reason.into())],
        structured_content: None,
        is_error: false,
    }
}

fn tasks(store: &Store, until: Until, names: &[&str]) -> Events {
    let access = store.tool_call_access(1.into(), "wait".into());
    let names: Vec<String> = names.iter().map(|s| (*s).into()).collect();
    stream::unfold(None, move |after| {
        let names = names.clone();
        let access = access.clone();
        async move {
            let declared = BTreeMap::from([("other".into(), "other".into())]);
            let state = access.state(after, &names, &declared).await.unwrap();
            let unbound = names.len().checked_sub(state.task_handles.len()).unwrap();
            let mut pending = Vec::new();
            let mut completed = false;
            for status in state.task_handles.into_values() {
                match status {
                    TaskStatus::Pending(id) => pending.push(id),
                    TaskStatus::Completed(_) => completed = true,
                    TaskStatus::Unknown => panic!("unknown task"),
                }
            }
            let frame = if state.messages.steering > 0 {
                Frame::Output("steered")
            } else if (until == Until::Any && completed) || (pending.is_empty() && unbound == 0) {
                Frame::Output("finished")
            } else {
                Frame::Yield(Phase::Tasks {
                    until,
                    pending,
                    unbound,
                })
            };
            Some((frame, Some(state.revision)))
        }
    })
    .boxed()
}

// The named timer stands in for CodeMode's replayable detach deadline. Keep polling
// the very same ordered operation across both yield and detach.
fn monitor(store: &Store, id: MessageId, timer: Option<oneshot::Receiver<()>>) -> Events {
    let access = store.agent_access(1.into()).for_call("monitor".into());
    let finished = stream::once(async move {
        if access.consumed(id).await.unwrap() {
            Frame::Output("consumed")
        } else {
            Frame::Output("withdrawn")
        }
    });
    let detach = stream::iter(timer).then(|timer| async move {
        timer.await.unwrap();
        Frame::Detach
    });
    let store = store.clone();
    let declaration = stream::once(async move {
        if pending(&store, id).await {
            Frame::Yield(Phase::Consumption(id))
        } else {
            Frame::Yield(Phase::Working)
        }
    });
    stream::select(declaration.chain(finished), detach).boxed()
}

async fn setup(store: &Store, background: bool) -> MessageId {
    let agent = Agent {
        id: 1.into(),
        role: Configured {
            name: "test".into(),
            config: JsonObject::new(),
        },
        extensions: JsonObject::new(),
    };
    store
        .create_agent("start", &agent, Some(&message(1, MessageMode::Queue)))
        .await
        .unwrap();
    store.consume_messages(agent.id, None, true).await.unwrap();
    let mut first = response(&[]);
    for (id, is_async) in [("monitor", background), ("wait", false), ("other", true)] {
        let mut task = call(id);
        task.is_async = is_async;
        first.output.push(ModelOutput::ToolCall(task));
    }
    store
        .append_model_response(agent.id, 0.into(), false, &first)
        .await
        .unwrap();
    store
        .tool_call_access(agent.id, "monitor".into())
        .bind("watch")
        .await
        .unwrap();
    send(store).await
}

async fn send(store: &Store) -> MessageId {
    store
        .agent_access(1.into())
        .for_call("monitor".into())
        .send("tick", 1.into(), &[])
        .await
        .unwrap()
}

async fn pending(store: &Store, id: MessageId) -> bool {
    store
        .messages(1.into(), None)
        .await
        .unwrap()
        .value
        .iter()
        .any(|record| matches!(record, MessageRecord::Pending { message, .. } if message.id == id))
}

async fn cursor(store: &Store) -> fleet_core::EventCursor {
    store
        .agent_state(1.into())
        .await
        .unwrap()
        .unwrap()
        .latest_event
        .unwrap()
}

#[test]
fn any_preserves_an_unbound_then_running_escape_and_steering_interrupts() {
    futures_executor::block_on(async {
        for steer in [true, false] {
            let store = Store::memory().unwrap();
            let id = setup(&store, true).await;
            let mut run = Scheduler::default();
            run.start("monitor", true, monitor(&store, id, None));
            assert_eq!(run.step(&store).await, None);
            run.start(
                "wait",
                false,
                tasks(&store, Until::Any, &["watch", "other"]),
            );
            assert_eq!(run.step(&store).await, None);
            assert_eq!(run.blocked(), None);
            super::bind(&store, "other", "other").await.unwrap();
            assert_eq!(run.step(&store).await, None);
            assert_eq!(run.blocked(), None);
            if steer {
                store
                    .send_message("steer", 1.into(), &message(2, MessageMode::Steer))
                    .await
                    .unwrap();
                assert_eq!(run.next_result(&store).await, "wait: steered");
            } else {
                store
                    .append_tool_result(1.into(), &result("other"))
                    .await
                    .unwrap();
                assert_eq!(run.next_result(&store).await, "wait: finished");
            }
            assert!(pending(&store, id).await);
        }
    });
}

#[test]
fn timed_detach_rechecks_any_and_keeps_the_same_stream() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        let id = setup(&store, false).await;
        let (fire, deadline) = oneshot::channel();
        let mut run = Scheduler::default();
        run.start("monitor", false, monitor(&store, id, Some(deadline)));
        assert_eq!(run.step(&store).await, None);
        run.start("wait", false, tasks(&store, Until::Any, &["watch"]));
        assert_eq!(run.step(&store).await, None);
        assert_eq!(run.blocked(), None);
        fire.send(()).unwrap();
        assert_eq!(
            run.next_result(&store).await,
            "wait: needs next turn; task still running"
        );
        store
            .withdraw_message("remove", 1.into(), id)
            .await
            .unwrap();
        assert_eq!(run.next_result(&store).await, "monitor: withdrawn");
    });
}

#[test]
fn restart_rebuilds_edges_from_replayed_operations() {
    let path = std::env::temp_dir().join(format!("fleet-yield-{}.redb", std::process::id()));
    futures_executor::block_on(async {
        let id = {
            let store = Store::open(&path).unwrap();
            let id = setup(&store, true).await;
            let mut run = Scheduler::default();
            run.start("monitor", true, monitor(&store, id, None));
            assert_eq!(run.step(&store).await, None);
            run.start("wait", false, tasks(&store, Until::Any, &["watch"]));
            assert_eq!(run.step(&store).await, None);
            assert_eq!(run.blocked(), Some("wait".into()));
            id
        };
        let store = Store::open(&path).unwrap();
        let mut run = Scheduler::default();
        run.start("wait", false, tasks(&store, Until::Any, &["watch"]));
        assert_eq!(run.step(&store).await, None);
        assert_eq!(run.blocked(), None);
        assert_eq!(send(&store).await, id);
        run.start("monitor", true, monitor(&store, id, None));
        assert_eq!(
            run.next_result(&store).await,
            "wait: needs next turn; task still running"
        );
        assert!(pending(&store, id).await);
    });
    std::fs::remove_file(path).unwrap();
}

async fn foreground(store: &Store, id: MessageId) -> Result<bool, &'static str> {
    if pending(store, id).await {
        return Err("Cannot await queued input in the foreground");
    }
    Ok(store
        .agent_access(1.into())
        .for_call("monitor".into())
        .consumed(id)
        .await
        .unwrap())
}

#[test]
fn foreground_allows_withdrawn_messages_but_rejects_pending_ones() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        let id = setup(&store, false).await;
        let access = store.agent_access(1.into()).for_call("monitor".into());
        let mut ordered = FuturesOrdered::new();
        ordered.push_back(foreground(&store, id));
        access.withdraw("withdraw", id).await.unwrap();
        assert!(!ordered.next().await.unwrap().unwrap());
        let next = access.send("next", 1.into(), &[]).await.unwrap();
        ordered.push_back(foreground(&store, next));
        let error = ordered.next().await.unwrap().unwrap_err();
        assert_eq!(error, "Cannot await queued input in the foreground");
        assert!(pending(&store, next).await);
        access.withdraw("cleanup", next).await.unwrap();
    });
}

#[test]
fn either_order_breaks_only_wait_and_keeps_the_turn_open() {
    futures_executor::block_on(async {
        for watch_first in [true, false] {
            let store = Store::memory().unwrap();
            let id = setup(&store, true).await;
            let mut run = Scheduler::default();
            for watch in [watch_first, !watch_first] {
                if watch {
                    run.start("monitor", true, monitor(&store, id, None));
                } else {
                    run.start(
                        "wait",
                        false,
                        tasks(&store, Until::All, &["watch", "other"]),
                    );
                }
                assert_eq!(run.step(&store).await, None);
            }
            assert_eq!(
                run.next_result(&store).await,
                "wait: needs next turn; task still running"
            );
            assert!(
                !store
                    .consume_messages(1.into(), Some(cursor(&store).await), false)
                    .await
                    .unwrap()
            );
            assert!(pending(&store, id).await);
            store
                .append_model_response(1.into(), cursor(&store).await, true, &response(&[]))
                .await
                .unwrap();
            store
                .park(1.into(), Some(cursor(&store).await))
                .await
                .unwrap();
            assert!(
                store
                    .consume_messages(1.into(), Some(cursor(&store).await), true)
                    .await
                    .unwrap()
            );
            assert_eq!(run.next_result(&store).await, "monitor: consumed");
            let log = Queries::events(&store, 1.into(), EventQuery::default())
                .await
                .unwrap();
            let events: Vec<_> = log
                .value
                .events
                .into_iter()
                .map(|e| match e {
                    EventRecord::Settled(event) => event.payload,
                    EventRecord::Deleted(_) => unreachable!(),
                })
                .collect();
            assert!(
                matches!(events.as_slice(), [EventPayload::Input(..), EventPayload::ModelResponse(_),
                EventPayload::ToolResult(_), EventPayload::ModelResponse(_), EventPayload::TurnEnd(TurnEnd::Completed),
                EventPayload::Input(message, ..), EventPayload::ToolResult(_)] if *message == id),
                "{events:?}"
            );
        }
    });
}
