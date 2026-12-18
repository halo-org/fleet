//! Scratch protocols, one agent per host. No runtime or WIT changes.
use super::*;
use core::cell::RefCell;
use fleet_core::MessageId;
use fleet_kit::{Agents as _, MessageRecord, Queries as _, QueryUpdate, TurnStatus};
use futures_channel::oneshot;
use futures_util::FutureExt as _;
use std::rc::{Rc, Weak};

#[derive(Default)]
struct Host {
    requests: RefCell<Vec<Weak<(ToolCallId, MessageId)>>>,
    watchers: RefCell<Vec<oneshot::Sender<()>>>,
}

#[derive(Clone, Copy)]
enum Rule {
    Sent,
    Requested,
}
#[derive(Clone, Copy)]
enum Until {
    All,
    Any,
}
#[derive(Debug, PartialEq, Eq)]
enum Stop {
    Finished,
    Steering,
    Input(ToolCallId),
}

#[expect(clippy::future_not_send, reason = "single-thread protocol probe")]
impl Host {
    // One token per outstanding operation, not one flag per call.
    async fn consumed(&self, store: &Store, task: &str, id: MessageId) -> Result<bool, StoreError> {
        let request = Rc::new((task.into(), id));
        {
            let mut requests = self.requests.borrow_mut();
            requests.retain(|r| r.strong_count() != 0);
            requests.push(Rc::downgrade(&request));
        }
        for watcher in self.watchers.take() {
            let _sent = watcher.send(());
        }
        store
            .agent_access(1.into())
            .for_call(task.into())
            .consumed(id)
            .await
    }

    async fn join(
        &self,
        store: &Store,
        rule: Rule,
        until: Until,
        asleep: Option<oneshot::Sender<()>>,
    ) -> Stop {
        self.join_as(store, rule, until, asleep, "join").await
    }
    async fn join_as(
        &self,
        store: &Store,
        rule: Rule,
        until: Until,
        mut asleep: Option<oneshot::Sender<()>>,
        driver: &str,
    ) -> Stop {
        let access = store.tool_call_access(1.into(), driver.into());
        let names = ["m".into(), "b".into()];
        let declared = BTreeMap::new();
        loop {
            let (wake, changed) = oneshot::channel();
            self.watchers.borrow_mut().retain(|w| !w.is_canceled());
            self.watchers.borrow_mut().push(wake);
            let state = access.state(None, &names, &declared).await.unwrap();
            let messages = store.messages(1.into(), None).await.unwrap();
            if messages.revision != state.revision {
                continue;
            }
            if state.messages.steering > 0 {
                return Stop::Steering;
            }
            let mut finished = state
                .task_handles
                .values()
                .filter(|s| matches!(s, TaskStatus::Completed(_)));
            if match until {
                Until::All => finished.count() == names.len(),
                Until::Any => finished.next().is_some(),
            } {
                return Stop::Finished;
            }
            for record in messages.value {
                let MessageRecord::Pending { message, .. } = record else {
                    continue;
                };
                let MessageOrigin::ToolCall(call) = message.origin else {
                    continue;
                };
                if !state
                    .task_handles
                    .values()
                    .any(|s| matches!(s, TaskStatus::Pending(id) if *id == call))
                {
                    continue;
                }
                if matches!(rule, Rule::Sent)
                    || self
                        .requests
                        .borrow()
                        .iter()
                        .filter_map(Weak::upgrade)
                        .any(|r| r.0 == call && r.1 == message.id)
                {
                    return Stop::Input(call);
                }
            }
            if let Some(sender) = asleep.take() {
                sender.send(()).unwrap();
            }
            let revision = pin!(access.state(Some(state.revision), &[], &declared));
            if let Either::Left((result, _)) = future::select(revision, changed).await {
                result.unwrap();
            }
        }
    }
}

async fn start(store: &Store) -> MessageId {
    setup(store, true).await
}

async fn setup(store: &Store, detached: bool) -> MessageId {
    agent(store, &["build"]).await;
    let monitor = ToolCall {
        is_async: detached,
        ..call("monitor")
    };
    let join = ToolCall {
        is_async: false,
        ..call("join")
    };
    let response = ModelResponse {
        output: vec![ModelOutput::ToolCall(join), ModelOutput::ToolCall(monitor)],
        ..response(&[])
    };
    store
        .append_model_response(1.into(), 1.into(), false, &response)
        .await
        .unwrap();
    for (task, name) in [("monitor", "m"), ("build", "b")] {
        bind(store, task, name).await.unwrap();
    }
    store
        .agent_access(1.into())
        .for_call("monitor".into())
        .send("progress", 1.into(), &[])
        .await
        .unwrap()
}

// Probe the outer call, not the nested tool's timer. A real implementation should
// check authorization and final receipts before rejecting a pending wait.
async fn can_wait(store: &Store) -> bool {
    let access = store.tool_call_access(1.into(), "join".into());
    access
        .state(None, &[], &BTreeMap::new())
        .await
        .unwrap()
        .pending_tool_calls
        .iter()
        .find(|c| c.id == "monitor".into())
        .unwrap()
        .is_async
}

#[test]
fn detach_and_concurrent_operations() {
    use futures_util::{StreamExt as _, future::LocalBoxFuture, stream::FuturesOrdered};
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        let id = setup(&store, false).await;
        let host = Host::default();
        assert!(!can_wait(&store).await);
        let mut deferred = Box::pin(async {
            let access = store.tool_call_access(1.into(), "join".into());
            let mut state = access.state(None, &[], &BTreeMap::new()).await.unwrap();
            while !can_wait(&store).await {
                state = access
                    .state(Some(state.revision), &[], &BTreeMap::new())
                    .await
                    .unwrap();
            }
            host.consumed(&store, "monitor", id).await.unwrap()
        });
        assert!(deferred.as_mut().now_or_never().is_none());
        store
            .detach_tool_call(1.into(), &"monitor".into(), &result("monitor").output)
            .await
            .unwrap();
        let Either::Left((stop, _)) = future::select(
            pin!(host.join(&store, Rule::Requested, Until::All, None)),
            deferred.as_mut(),
        )
        .await
        else {
            panic!()
        };
        assert_eq!(stop, Stop::Input("monitor".into()));
        let (finish, work) = oneshot::channel();
        let mut calls: FuturesOrdered<LocalBoxFuture<'_, bool>> = FuturesOrdered::new();
        calls.push_back(async { work.await.unwrap() }.boxed_local());
        for _ in 0..2 {
            calls.push_back(
                async { host.consumed(&store, "monitor", id).await.unwrap() }.boxed_local(),
            );
        }
        assert!(calls.next().now_or_never().is_none());
        drop(deferred);
        assert_eq!(
            host.join(&store, Rule::Requested, Until::Any, None).await,
            Stop::Input("monitor".into())
        );
        finish.send(true).unwrap();
        assert_eq!(calls.next().await, Some(true));
        store
            .withdraw_message("withdraw", 1.into(), id)
            .await
            .unwrap();
        assert_eq!(calls.collect::<Vec<_>>().await, [false, false]);
    });
}

#[test]
fn reopen_requires_replaying_the_request() {
    let path = std::env::temp_dir().join(format!("fleet-join-{}.redb", std::process::id()));
    futures_executor::block_on(async {
        let id = {
            let store = Store::open(&path).unwrap();
            let id = start(&store).await;
            let host = Host::default();
            assert!(
                host.consumed(&store, "monitor", id)
                    .now_or_never()
                    .is_none()
            );
            id
        };
        let store = Store::open(&path).unwrap();
        let host = Host::default();
        let (tx, rx) = oneshot::channel();
        assert_eq!(
            host.join(&store, Rule::Sent, Until::All, None).await,
            Stop::Input("monitor".into())
        );
        let replay = async {
            rx.await.unwrap();
            let mut consume = pin!(host.consumed(&store, "monitor", id));
            assert!(consume.as_mut().now_or_never().is_none());
            consume.await.unwrap()
        };
        let join = host.join(&store, Rule::Requested, Until::All, Some(tx));
        let Either::Left((stop, _)) = future::select(pin!(join), pin!(replay)).await else {
            panic!()
        };
        assert_eq!(stop, Stop::Input("monitor".into()));
    });
    std::fs::remove_file(path).unwrap();
}

#[test]
fn join_first_or_consumption_first() {
    futures_executor::block_on(async {
        for until in [Until::All, Until::Any] {
            for join_first in [true, false] {
                let store = Store::memory().unwrap();
                let host = Host::default();
                let id = start(&store).await;
                let mut consume = pin!(host.consumed(&store, "monitor", id));
                let (tx, rx) = oneshot::channel();
                let issue = async {
                    if join_first {
                        rx.await.unwrap();
                    }
                    assert!(consume.as_mut().now_or_never().is_none());
                };
                let join = host.join(&store, Rule::Requested, until, Some(tx));
                let ((), stop) = future::join(issue, join).await;
                assert_eq!(stop, Stop::Input("monitor".into()));
                store
                    .append_tool_result(1.into(), &result("join"))
                    .await
                    .unwrap();
                let again = ToolCall {
                    is_async: false,
                    ..call("again")
                };
                let next = ModelResponse {
                    output: vec![ModelOutput::ToolCall(again)],
                    ..response(&[])
                };
                store
                    .append_model_response(1.into(), 3.into(), false, &next)
                    .await
                    .unwrap();
                assert_eq!(
                    host.join_as(&store, Rule::Requested, until, None, "again")
                        .await,
                    Stop::Input("monitor".into())
                );
                store
                    .append_tool_result(1.into(), &result("again"))
                    .await
                    .unwrap();
                let QueryUpdate::Changed(activity) =
                    store.activity(1.into(), None).await.unwrap().value
                else {
                    panic!()
                };
                assert_eq!(activity.turn, TurnStatus::Active);
                assert_eq!(store.messages(1.into(), None).await.unwrap().value.len(), 1);
                assert!(consume.as_mut().now_or_never().is_none());
                let latest = store
                    .agent_state(1.into())
                    .await
                    .unwrap()
                    .unwrap()
                    .latest_event
                    .unwrap();
                store
                    .append_model_response(1.into(), latest, true, &response(&[]))
                    .await
                    .unwrap();
                let latest = store
                    .agent_state(1.into())
                    .await
                    .unwrap()
                    .unwrap()
                    .latest_event;
                store
                    .consume_messages(1.into(), latest, true)
                    .await
                    .unwrap();
                assert!(consume.await.unwrap());
            }
        }
    });
}

#[test]
fn progress_is_not_a_request_and_dropped_wait_does_not_count() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        let id = start(&store).await;
        let host = Host::default();
        assert_eq!(
            host.join(&store, Rule::Sent, Until::All, None).await,
            Stop::Input("monitor".into())
        );
        assert!(
            host.consumed(&store, "monitor", id)
                .now_or_never()
                .is_none()
        );
        store
            .append_tool_result(1.into(), &result("build"))
            .await
            .unwrap();
        assert_eq!(
            host.join(&store, Rule::Requested, Until::Any, None).await,
            Stop::Finished
        );
        let (tx, rx) = oneshot::channel();
        let steer = async {
            rx.await.unwrap();
            store
                .send_message("steer", 1.into(), &message(3, MessageMode::Steer))
                .await
                .unwrap();
        };
        let join = host.join(&store, Rule::Requested, Until::All, Some(tx));
        let (stop, ()) = future::join(join, steer).await;
        assert_eq!(stop, Stop::Steering);
    });
}
