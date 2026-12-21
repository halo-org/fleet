use super::{agent, bind, declared, respond, result, statuses};
use core::assert_matches;
use fleet_core::{
    AgentId, Configured, ContentBlock, JsonObject, MessageId, RoleName, RuntimeStore as _,
};
use fleet_kit::{Agents as _, MessageRecord, Queries as _, TaskStatus};
use fleet_store::{AgentAccess, Store, StoreError};
use std::time::Instant;

fn access(store: &Store, call: &str) -> AgentAccess {
    store.agent_access(1.into()).for_call(call.into())
}

fn role() -> Configured<RoleName> {
    Configured {
        name: "helper".into(),
        config: JsonObject::new(),
    }
}

async fn spawn(owner: &AgentAccess) -> Result<AgentId, StoreError> {
    owner
        .spawn_task(
            "worker",
            &role(),
            &JsonObject::new(),
            &[ContentBlock::Text("initial".into())],
        )
        .await
}

async fn pending(store: &Store, child: AgentId) -> Vec<MessageId> {
    store
        .messages(child, None)
        .await
        .unwrap()
        .value
        .into_iter()
        .map(|record| {
            let MessageRecord::Pending { message, .. } = record else {
                panic!("expected pending")
            };
            message.id
        })
        .collect()
}

#[test]
fn publication_wakes_a_declared_wait_with_the_prompt_already_queued() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        agent(&store, &["spawn", "foreground"]).await;
        let calls = store.tool_call_access(1.into(), "foreground".into());
        let declarations = declared(&[("spawn", "worker")]);
        let handles = ["worker".into()];
        let before = calls.state(None, &handles, &declarations).await.unwrap();
        assert!(before.task_handles.is_empty());
        let owner = access(&store, "spawn");
        let (after, child) = super::woken(
            &store,
            calls.state(Some(before.revision), &handles, &declarations),
            spawn(&owner),
        )
        .await;
        let child = child.unwrap();
        let after = after.unwrap();
        let status = after.task_handles.get("worker");
        assert_eq!(status, Some(&TaskStatus::Pending("spawn".into())));
        let initial = pending(&store, child).await;
        assert_eq!(initial.len(), 1);
        let sender = access(&store, "foreground");
        let error = sender.send("ordinary", child, &[]).await.unwrap_err();
        assert_matches!(error, StoreError::AgentDenied);
        let next = sender
            .send_task("send", "worker", status, &[])
            .await
            .unwrap();
        assert_eq!(pending(&store, child).await, [initial[0], next]);
        let error = spawn(&access(&store, "drive")).await.unwrap_err();
        assert_matches!(error, StoreError::TaskHandleInUse);
        let error = spawn(&sender).await.unwrap_err();
        assert_matches!(error, StoreError::AgentDenied);
    });
}

#[test]
fn a_bound_one_shot_is_not_addressable() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        agent(&store, &["oneshot"]).await;
        bind(&store, "oneshot", "worker").await.unwrap();
        let statuses = statuses(&store, "drive", &["worker"]).await;
        let status = statuses.get("worker");
        assert_eq!(status, Some(&TaskStatus::Pending("oneshot".into())));
        let owner = access(&store, "oneshot");
        let child = owner
            .create("agent", &role(), &JsonObject::new())
            .await
            .unwrap();
        let sender = access(&store, "drive");
        let error = sender
            .send_task("send", "worker", status, &[])
            .await
            .unwrap_err();
        assert_matches!(error, StoreError::AgentDenied);
        assert!(pending(&store, child).await.is_empty());
        let nested = sender.nested(vec![(0, "spawn".into())]);
        let error = spawn(&nested).await.unwrap_err();
        assert_matches!(error, StoreError::AgentDenied);
    });
}

#[test]
fn a_grandchild_obeys_its_own_parent_even_with_identical_task_and_call_ids() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        agent(&store, &["owner"]).await;
        let child = spawn(&access(&store, "owner")).await.unwrap();
        store.consume_messages(child, None, true).await.unwrap();
        store
            .append_model_response(child, 0.into(), true, &super::response(&["drive", "owner"]))
            .await
            .unwrap();
        let sender = store.agent_access(child).for_call("drive".into());
        let status = Some(&TaskStatus::Pending("owner".into()));
        let error = sender
            .send_task("send", "worker", status, &[])
            .await
            .unwrap_err();
        assert_matches!(error, StoreError::AgentDenied);
        let owner = store.agent_access(child).for_call("owner".into());
        let grandchild = spawn(&owner).await.unwrap();
        let next = sender
            .send_task("send", "worker", status, &[])
            .await
            .unwrap();
        assert_eq!(pending(&store, grandchild).await[1], next);
        store
            .tool_call_access(1.into(), "drive".into())
            .interrupt("stop", &["owner".into()])
            .await
            .unwrap();
        let error = sender
            .send_task("late", "worker", status, &[])
            .await
            .unwrap_err();
        assert_matches!(error, StoreError::ScopeClosed);
    });
}

async fn finish_turn(store: &Store, child: AgentId) {
    let latest = store
        .agent_state(child)
        .await
        .unwrap()
        .unwrap()
        .latest_event;
    assert!(store.consume_messages(child, latest, true).await.unwrap());
    let input = store
        .agent_state(child)
        .await
        .unwrap()
        .unwrap()
        .latest_event
        .unwrap();
    store
        .append_model_response(child, input, true, &super::response(&[]))
        .await
        .unwrap();
    let latest = store
        .agent_state(child)
        .await
        .unwrap()
        .unwrap()
        .latest_event;
    store.park(child, latest).await.unwrap();
}

#[test]
fn restart_replays_delivery_and_reuse_cannot_redirect_an_old_sender() {
    let path = std::env::temp_dir().join(format!("fleet-tasks-{}.redb", std::process::id()));
    futures_executor::block_on(async {
        let status = TaskStatus::Pending("owner".into());
        let nested = |store: &Store| access(store, "drive").nested(vec![(0, "send".into())]);
        let (first, sent) = {
            let store = Store::open(&path).unwrap();
            agent(&store, &["owner"]).await;
            let child = spawn(&access(&store, "owner")).await.unwrap();
            let sent = nested(&store)
                .send_task("key", "worker", Some(&status), &[])
                .await
                .unwrap();
            (child, sent)
        };
        {
            let store = Store::open(&path).unwrap();
            assert_eq!(spawn(&access(&store, "owner")).await.unwrap(), first);
            store
                .suspend_tool_call(1.into(), &"owner".into(), u64::MAX.into())
                .await
                .unwrap();
        }
        let store = Store::open(&path).unwrap();
        assert_eq!(store.next_tool_call_wake().await.unwrap(), Some(u64::MAX));
        assert_eq!(store.reconcile_agent_scopes().await.unwrap(), 1);
        let sender = nested(&store);
        let repeated = sender
            .send_task("key", "worker", Some(&status), &[])
            .await
            .unwrap();
        assert_eq!(sent, repeated);
        assert_eq!(pending(&store, first).await.len(), 2);
        finish_turn(&store, first).await;
        finish_turn(&store, first).await;
        assert_eq!(store.reconcile_agent_scopes().await.unwrap(), 1);
        let next = sender
            .send_task("next", "worker", Some(&status), &[])
            .await
            .unwrap();
        assert_ne!(next, sent);
        let error = sender
            .send_task(
                "key",
                "worker",
                Some(&status),
                &[ContentBlock::Text("changed".into())],
            )
            .await
            .unwrap_err();
        assert_matches!(error, StoreError::IdempotencyConflict);
        store
            .tool_call_access(1.into(), "drive".into())
            .interrupt("cancel", &["owner".into()])
            .await
            .unwrap();
        let error = sender
            .send_task("late", "worker", Some(&status), &[])
            .await
            .unwrap_err();
        assert_matches!(error, StoreError::AgentDenied);
        assert_eq!(store.reconcile_agent_scopes().await.unwrap(), 0);
        store
            .append_tool_result(1.into(), &result("owner"))
            .await
            .unwrap();
        assert_eq!(store.next_tool_call_wake().await.unwrap(), None);
        respond(&store, &["replacement", "new"]).await;
        let second = spawn(&access(&store, "replacement")).await.unwrap();
        assert_ne!(first, second);
        let old = statuses(&store, "drive", &["worker"]).await;
        let new = statuses(&store, "new", &["worker"]).await;
        assert_eq!(old["worker"], TaskStatus::Completed("owner".into()));
        let late = store
            .tool_call_access(1.into(), "drive".into())
            .pending_task("worker")
            .await
            .unwrap();
        assert_eq!(late, None);
        assert_eq!(new["worker"], TaskStatus::Pending("replacement".into()));
        let error = sender
            .send_task("forged", "worker", new.get("worker"), &[])
            .await
            .unwrap_err();
        assert_matches!(error, StoreError::AgentDenied);
        let repeated = sender
            .send_task("key", "worker", old.get("worker"), &[])
            .await
            .unwrap();
        assert_eq!(sent, repeated);
        assert_eq!(pending(&store, second).await.len(), 1);
        access(&store, "new")
            .send_task("key", "worker", new.get("worker"), &[])
            .await
            .unwrap();
        assert_eq!(pending(&store, second).await.len(), 2);
    });
    std::fs::remove_file(path).unwrap();
}

#[test]
#[ignore = "local timing probe"]
fn suspended_scope_cost() {
    futures_executor::block_on(async {
        for suspend in [false, true] {
            let store = Store::memory().unwrap();
            agent(&store, &[]).await;
            let mut created = 0;
            for n in [1, 32, 128, 512] {
                for i in created..n {
                    let id = format!("owner-{i}");
                    respond(&store, &[&id]).await;
                    let child = access(&store, &id)
                        .spawn_task(&id, &role(), &JsonObject::new(), &[])
                        .await
                        .unwrap();
                    finish_turn(&store, child).await;
                    if suspend {
                        store
                            .suspend_tool_call(1.into(), &id.as_str().into(), u64::MAX.into())
                            .await
                            .unwrap();
                    }
                }
                created = n;
                let start = Instant::now();
                for _ in 0..50 {
                    assert_eq!(store.reconcile_agent_scopes().await.unwrap(), n);
                }
                eprintln!(
                    "{n} owners under one parent (suspended={suspend}): scope sweep {} ns",
                    (start.elapsed() / 50).as_nanos()
                );
            }
        }
    });
}

#[test]
#[ignore = "local timing probe"]
fn targeting_cost() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        agent(&store, &["spawn"]).await;
        spawn(&access(&store, "spawn")).await.unwrap();
        let mut history = 0;
        for n in [0, 100, 1000] {
            for i in history..n {
                let id = format!("past-{i}");
                respond(&store, &[&id]).await;
                store
                    .append_tool_result(1.into(), &result(&id))
                    .await
                    .unwrap();
            }
            history = n;
            let id = format!("send-{n}");
            respond(&store, &[&id]).await;
            let sender = access(&store, &id);
            let start = Instant::now();
            for _ in 0..100 {
                let state = statuses(&store, &id, &["worker"]).await;
                assert_eq!(state["worker"], TaskStatus::Pending("spawn".into()));
            }
            let resolve = start.elapsed() / 100;
            let hint = TaskStatus::Pending("spawn".into());
            let calls = store.tool_call_access(1.into(), id.as_str().into());
            let start = Instant::now();
            for _ in 0..100 {
                let found = calls.pending_task("worker").await.unwrap().unwrap();
                assert_eq!(found, hint);
            }
            let fast = start.elapsed() / 100;
            let start = Instant::now();
            for i in 0..100 {
                sender
                    .send_task(&i.to_string(), "worker", Some(&hint), &[])
                    .await
                    .unwrap();
            }
            eprintln!(
                "{n} completed: state {} ns, pending {} ns, pinned enqueue {} ns",
                resolve.as_nanos(),
                fast.as_nanos(),
                (start.elapsed() / 100).as_nanos()
            );
            store
                .append_tool_result(1.into(), &result(&id))
                .await
                .unwrap();
        }
    });
}
