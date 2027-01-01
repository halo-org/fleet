use super::*;
use fleet_core::{Compaction, EventPayload};
use fleet_kit::AgentScope;
use fleet_store::{AgentDelivery, AgentTaskAccess};

fn access(store: &Store, call: &str) -> AgentTaskAccess {
    store.agent_task_access(1.into(), call.into())
}

async fn spawn(owner: &AgentTaskAccess) {
    let (scope, _) = owner
        .spawn_task("spawn", "editor", &role(), &JsonObject::new(), None)
        .await
        .unwrap();
    assert_eq!(scope, AgentScope::Task);
}

async fn send(sender: &AgentTaskAccess, key: &str) -> (AgentId, MessageId) {
    let content = [ContentBlock::Text(key.into())];
    let delivery = sender
        .send_task(key, "editor", Some(&["assist*".into()]), &content)
        .await
        .unwrap();
    let AgentDelivery::Queued(agent, message) = delivery else {
        panic!("expected a published child")
    };
    (agent, message)
}

#[test]
fn spawn_queues_the_prompt_once_before_later_sends() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        root(&store).await;
        let owner = access(&store, "drive");
        let start = async |text| {
            owner
                .spawn_task("spawn", "editor", &role(), &JsonObject::new(), Some(text))
                .await
        };
        start("start").await.unwrap();
        let (child, second) = send(&access(&store, "other"), "second").await;
        let input = consume(&store, child).await;
        assert_matches!(input, EventPayload::Input(_, MessageOrigin::Client, content)
            if content == [ContentBlock::Text("start".into())]);

        start("start").await.unwrap();
        let error = start("different").await.unwrap_err();
        assert_matches!(error, StoreError::IdempotencyConflict);
        assert_eq!(
            pending(&store, child).await,
            [(second, MessageOrigin::Client)]
        );
    });
}

#[test]
fn restart_recovers_two_deliveries_and_their_turns_not_unsolicited_output() {
    let path = std::env::temp_dir().join(format!("fleet-agent-tasks-{}.redb", std::process::id()));
    futures_executor::block_on(async {
        let (child, first, second) = {
            let store = Store::open(&path).unwrap();
            root(&store).await;
            let owner = access(&store, "drive");
            spawn(&owner).await;
            store
                .suspend_tool_call(1.into(), &"drive".into(), None)
                .await
                .unwrap();
            let sender = access(&store, "other");
            let (child, first) = send(&sender, "first").await;
            let (_, second) = send(&sender, "second").await;
            let input = consume(&store, child).await;
            assert_matches!(input, EventPayload::Input(id, MessageOrigin::Client, _) if id == first);
            (child, first, second)
        };
        {
            let store = Store::open(&path).unwrap();
            assert_eq!(store.next_tool_call_wake().await.unwrap(), None);
            let parent = store.agent_state(1.into()).await.unwrap().unwrap();
            assert!(parent.suspended_tool_calls.contains(&"drive".into()));
            spawn(&access(&store, "drive")).await;
            let sender = access(&store, "other");
            assert_eq!(send(&sender, "first").await, (child, first));
            assert_eq!(send(&sender, "second").await, (child, second));
            assert_eq!(
                pending(&store, child).await,
                [(second, MessageOrigin::Client)]
            );
            store
                .append_model_response(child, 0.into(), true, &response(vec![call("background")]))
                .await
                .unwrap();
            store
                .append_tool_result(child, &result("background"))
                .await
                .unwrap();
            store
                .append_model_response(
                    child,
                    3.into(),
                    true,
                    &response(vec![ModelOutput::Text("news".into())]),
                )
                .await
                .unwrap();
            answer(&store, child, vec![ModelOutput::Text("second".into())]).await;
        }
        let store = Store::open(&path).unwrap();
        let sender = access(&store, "other");
        for (key, message, cursor) in [("second", second, 8_u128), ("first", first, 2)] {
            assert_eq!(send(&sender, key).await, (child, message));
            let end = store.wait_for_turn_end(child, message).await.unwrap();
            assert_eq!(end.cursor, cursor.into());
        }
    });
    std::fs::remove_file(path).unwrap();
}

#[test]
fn compaction_keeps_owners_but_later_reuse_cannot_redirect_an_old_sender() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        root(&store).await;
        let owner = access(&store, "drive");
        spawn(&owner).await;
        let pending_tool_calls = ["drive", "other"].map(|id| {
            let ModelOutput::ToolCall(call) = call(id) else {
                unreachable!()
            };
            call
        });
        store
            .append_compaction(
                1.into(),
                2.into(),
                &Compaction {
                    last_event: 2.into(),
                    input: vec![],
                    pending_tool_calls: pending_tool_calls.into(),
                    usage: response(vec![]).usage,
                },
            )
            .await
            .unwrap();
        store
            .append_model_response(1.into(), 3.into(), false, &response(vec![call("sender")]))
            .await
            .unwrap();
        let sender = access(&store, "sender").nested(vec![(1, "js".into())]);
        let (child, message) = send(&sender, "one").await;
        let duplicate = access(&store, "other")
            .spawn_task("spawn", "editor", &role(), &JsonObject::new(), None)
            .await
            .unwrap_err();
        assert_matches!(duplicate, StoreError::TaskHandleInUse);
        store
            .append_tool_result(1.into(), &result("drive"))
            .await
            .unwrap();
        store.reconcile_agent_scopes().await.unwrap();
        store
            .append_model_response(
                1.into(),
                5.into(),
                false,
                &response(vec![call("new"), call("later")]),
            )
            .await
            .unwrap();
        spawn(&access(&store, "new")).await;
        let (replacement, _) = send(&access(&store, "later"), "one").await;
        assert_ne!(child, replacement);
        assert_eq!(send(&sender, "one").await, (child, message));
        let late = sender.send_task("two", "editor", None, &[]).await.unwrap();
        assert_matches!(late, AgentDelivery::Unbound { .. });
        let changed = sender
            .send_task("one", "editor", None, &[])
            .await
            .unwrap_err();
        assert_matches!(changed, StoreError::IdempotencyConflict);
        let changed = sender
            .send_task("one", "other", None, &[ContentBlock::Text("one".into())])
            .await
            .unwrap_err();
        assert_matches!(changed, StoreError::IdempotencyConflict);
        assert_eq!(pending(&store, replacement).await.len(), 1);
    });
}

#[test]
fn cancelling_a_sender_leaves_accepted_work_and_cancelling_the_owner_fences_delivery() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        root(&store).await;
        spawn(&access(&store, "drive")).await;
        let sender = access(&store, "other");
        let (child, first) = send(&sender, "first").await;
        let denied = store
            .agent_access(1.into())
            .for_call("other".into())
            .send("id", child, &[])
            .await
            .unwrap_err();
        assert_matches!(denied, StoreError::AgentDenied);
        store
            .interrupt_tool_calls("stop sender", 1.into(), &["other".into()])
            .await
            .unwrap();
        store.reconcile_agent_scopes().await.unwrap();
        assert_eq!(
            pending(&store, child).await,
            [(first, MessageOrigin::Client)]
        );
        let error = sender
            .send_task("late", "editor", None, &[])
            .await
            .unwrap_err();
        assert_matches!(error, StoreError::ScopeClosed);
        consume(&store, child).await;
        store
            .append_tool_result(1.into(), &result("other"))
            .await
            .unwrap();
        store
            .append_model_response(1.into(), 3.into(), false, &response(vec![call("next")]))
            .await
            .unwrap();
        let next = access(&store, "next");
        let (_, second) = send(&next, "second").await;
        store
            .interrupt_tool_calls("stop owner", 1.into(), &["drive".into()])
            .await
            .unwrap();
        let error = next
            .send_task("late", "editor", None, &[])
            .await
            .unwrap_err();
        assert_matches!(error, StoreError::ScopeClosed);
        assert_eq!(store.reconcile_agent_scopes().await.unwrap(), 1);
        let withdrawn = store.wait_for_turn_end(child, second).await.unwrap_err();
        assert_matches!(withdrawn, StoreError::MessageNotFound);
        store
            .settle_interrupt(child, Some(0.into()), &[])
            .await
            .unwrap();
        let interrupted = store.wait_for_turn_end(child, first).await.unwrap();
        assert_eq!(interrupted.payload, TurnEnd::Interrupted);
        assert_eq!(store.reconcile_agent_scopes().await.unwrap(), 0);
        assert_eq!(send(&sender, "first").await, (child, first));
    });
}

#[cfg(feature = "tool-calls")]
#[test]
fn a_handle_does_not_publish_a_private_child_even_when_it_matches_a_local_name() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        root(&store).await;
        store
            .tool_call_access(1.into(), "drive".into())
            .bind("editor")
            .await
            .unwrap();
        let owner = access(&store, "drive");
        store
            .agent_access(1.into())
            .for_call("drive".into())
            .create("private", &role(), &JsonObject::new())
            .await
            .unwrap();
        let sender = access(&store, "other");
        let error = sender
            .send_task("try", "editor", None, &[])
            .await
            .unwrap_err();
        assert_matches!(error, StoreError::AgentDenied);
        let nested = owner.nested(vec![(0, "js".into())]);
        let (scope, _) = nested
            .spawn_task("local", "editor", &role(), &JsonObject::new(), None)
            .await
            .unwrap();
        assert_eq!(scope, AgentScope::Local);
        let error = sender
            .send_task("try", "editor", None, &[])
            .await
            .unwrap_err();
        assert_matches!(error, StoreError::AgentDenied);
    });
}

fn local(store: &Store, key: &str) -> AgentTaskAccess {
    access(store, "drive").nested(vec![(0, key.into())])
}

async fn editor(owner: &AgentTaskAccess, key: &str) -> AgentId {
    let (scope, id) = owner
        .spawn_task(key, "editor", &role(), &JsonObject::new(), None)
        .await
        .unwrap();
    assert_eq!(scope, AgentScope::Local);
    id
}

#[test]
fn only_the_driving_call_can_stop_its_local_publications() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        root(&store).await;
        let nested = local(&store, "first");
        let child = editor(&nested, "start").await;
        let private = store
            .agent_access(1.into())
            .for_call("drive".into())
            .create("private", &role(), &JsonObject::new())
            .await
            .unwrap();
        let (scope, task) = access(&store, "drive")
            .spawn_task("task", "editor", &role(), &JsonObject::new(), None)
            .await
            .unwrap();
        assert_eq!(scope, AgentScope::Task);
        for target in [1.into(), private, task] {
            let denied = nested.stop_task(target).await.unwrap_err();
            assert_matches!(denied, StoreError::AgentDenied);
        }
        let other = access(&store, "other").nested(vec![(0, "different".into())]);
        let denied = other.stop_task(child).await.unwrap_err();
        assert_matches!(denied, StoreError::AgentDenied);
        let stop = local(&store, "second");
        stop.stop_task(child).await.unwrap();
        assert_eq!(
            state(&summary(&store, 1.into(), child).await),
            ChildState::Ended
        );
        assert_eq!(
            state(&summary(&store, 1.into(), private).await),
            ChildState::Idle
        );
        assert_eq!(send(&other, "still open").await.0, task);
    });
}

#[test]
fn closing_survives_a_dropped_wait_and_restart_without_retargeting_sends() {
    futures_executor::block_on(async {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("store");
        let (child, first, queued) = {
            let store = Store::open(&path).unwrap();
            root(&store).await;
            let owner = local(&store, "js");
            let child = editor(&owner, "spawn").await;
            let (_, first) = send(&owner, "first").await;
            consume(&store, child).await;
            let mut queued = pin!(send(&owner, "queued"));
            assert!(queued.as_mut().now_or_never().is_none());
            let mut stop = pin!(owner.stop_task(child));
            assert!(stop.as_mut().now_or_never().is_none());
            let (_, queued) = queued.await;
            let error = owner
                .send_task("late", "editor", None, &[])
                .await
                .unwrap_err();
            assert_matches!(error, StoreError::ScopeClosed);
            let by_id = store.agent_access(1.into()).for_call("drive".into());
            let error = by_id.send("new", child, &[]).await.unwrap_err();
            assert_matches!(error, StoreError::ScopeClosed);
            let error = owner
                .spawn_task("next", "editor", &role(), &JsonObject::new(), None)
                .await
                .unwrap_err();
            assert_matches!(error, StoreError::TaskHandleInUse);
            let error = store.wait_for_turn_end(child, queued).await.unwrap_err();
            assert_matches!(error, StoreError::MessageNotFound);
            assert!(stop.as_mut().now_or_never().is_none());
            (child, first, queued)
        };
        let store = Store::open(&path).unwrap();
        let owner = local(&store, "js");
        assert_eq!(store.reconcile_agent_scopes().await.unwrap(), 1);
        store
            .settle_interrupt(child, Some(0.into()), &[])
            .await
            .unwrap();
        store.reconcile_agent_scopes().await.unwrap();
        owner.stop_task(child).await.unwrap();
        let end = store.wait_for_turn_end(child, first).await.unwrap();
        assert_eq!(end.payload, TurnEnd::Interrupted);
        let new = editor(&owner, "next").await;
        assert_ne!(new, child);
        owner.stop_task(child).await.unwrap();
        assert_eq!(editor(&owner, "spawn").await, child);
        assert_eq!(send(&owner, "queued").await, (child, queued));
        let error = owner
            .send_task("late", "editor", None, &[])
            .await
            .unwrap_err();
        assert_matches!(error, StoreError::ScopeClosed);
        assert_eq!(pending(&store, new).await, []);
        assert_eq!(send(&owner, "fresh").await.0, new);
    });
}

#[test]
fn stop_waits_even_when_the_child_settles_before_its_descendant() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        root(&store).await;
        let owner = local(&store, "js");
        let child = editor(&owner, "spawn").await;
        send(&owner, "first").await;
        answer(&store, child, vec![call("nested")]).await;
        let nested = store.agent_access(child).for_call("nested".into());
        let grandchild = nested
            .create("grandchild", &role(), &JsonObject::new())
            .await
            .unwrap();
        nested.send("work", grandchild, &[]).await.unwrap();
        consume(&store, grandchild).await;
        let queued = nested
            .create("queued", &role(), &JsonObject::new())
            .await
            .unwrap();
        let message = nested.send("waiting", queued, &[]).await.unwrap();
        let denied = owner.stop_task(grandchild).await.unwrap_err();
        assert_matches!(denied, StoreError::AgentDenied);
        let mut stop = pin!(owner.stop_task(child));
        assert!(stop.as_mut().now_or_never().is_none());
        let consumed = store.consume_messages(queued, None, true).await.unwrap();
        assert!(!consumed);
        let withdrawn = store.wait_for_turn_end(queued, message).await.unwrap_err();
        assert_matches!(withdrawn, StoreError::MessageNotFound);
        let active = store.agent_state(grandchild).await.unwrap().unwrap();
        assert!(active.interrupt_intent);
        let late = nested.send("late", grandchild, &[]).await.unwrap_err();
        assert_matches!(late, StoreError::ScopeClosed);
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
        assert_eq!(store.reconcile_agent_scopes().await.unwrap(), 1);
        assert_eq!(
            state(&summary(&store, 1.into(), child).await),
            ChildState::Ended
        );
        assert!(stop.as_mut().now_or_never().is_none());
        let error = owner
            .spawn_task("next", "editor", &role(), &JsonObject::new(), None)
            .await
            .unwrap_err();
        assert_matches!(error, StoreError::TaskHandleInUse);
        store
            .settle_interrupt(grandchild, Some(0.into()), &[])
            .await
            .unwrap();
        assert_eq!(store.reconcile_agent_scopes().await.unwrap(), 0);
        ready(stop);
        assert_eq!(
            state(&summary(&store, child, grandchild).await),
            ChildState::Ended
        );
        assert_ne!(editor(&owner, "next").await, child);
    });
}
