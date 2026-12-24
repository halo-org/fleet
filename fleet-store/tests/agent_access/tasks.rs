use super::*;
use fleet_core::{Compaction, EventPayload};
use fleet_kit::AgentScope;
use fleet_store::{AgentDelivery, AgentTaskAccess};

fn access(store: &Store, call: &str) -> AgentTaskAccess {
    store.agent_task_access(1.into(), call.into())
}

async fn spawn(owner: &AgentTaskAccess) {
    let scope = owner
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
        let scope = nested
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
