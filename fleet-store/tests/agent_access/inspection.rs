use super::*;
use fleet_kit::{AgentInspection as _, InspectionScope};

#[test]
fn inspection_is_bound_to_the_caller_not_the_requested_parent() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        root(&store).await;
        let root = AgentId::from(1);
        let other = Agent {
            id: 2.into(),
            role: role(),
            extensions: JsonObject::new(),
        };
        store.create_agent("other", &other, None).await.unwrap();
        let owner = store.agent_access(root).for_call("drive".into());
        let child = owner
            .create("child", &role(), &JsonObject::new())
            .await
            .unwrap();
        let descendants = |parent| AgentsQuery {
            filter: AgentsFilter::Children(parent, None, ChildFilter::All),
            ..AgentsQuery::default()
        };

        let only = store.inspection(root, InspectionScope::Caller);
        let snapshot = only.inspect(root).await.unwrap();
        assert_eq!(snapshot.pending_calls, 2);
        assert_eq!(snapshot.latest, Some(2.into()));
        let denied = only.inspect(child).await.unwrap_err();
        assert_matches!(denied, StoreError::AgentDenied);
        let denied = only.agents(descendants(root)).await.unwrap_err();
        assert_matches!(denied, StoreError::AgentDenied);

        let tree = store.inspection(root, InspectionScope::Subtree);
        let page = tree.agents(AgentsQuery::default()).await.unwrap();
        assert_eq!(ids(&page.agents), [root]);
        let page = tree.agents(descendants(root)).await.unwrap();
        assert_eq!(ids(&page.agents), [child]);
        let denied = tree.agents(descendants(other.id)).await.unwrap_err();
        assert_matches!(denied, StoreError::AgentDenied);
        let denied = tree
            .event(other.id, None, EventDirection::Forward)
            .await
            .unwrap_err();
        assert_matches!(denied, StoreError::AgentDenied);
        let reader = store.inspection(child, InspectionScope::Subtree);
        let denied = reader.inspect(root).await.unwrap_err();
        assert_matches!(denied, StoreError::AgentDenied);
        let page = reader.agents(AgentsQuery::default()).await.unwrap();
        assert_eq!(page.agents, []);

        let all = store.inspection(other.id, InspectionScope::All);
        let page = all.agents(AgentsQuery::default()).await.unwrap();
        assert_eq!(page.agents.len(), 2);
        let event = all
            .event(root, Some(1.into()), EventDirection::Backward)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(event.cursor, 0.into());
        let denied = store.agent_access(other.id).get(root).await.unwrap_err();
        assert_matches!(denied, StoreError::AgentDenied);
    });
}

#[test]
fn event_waits_recheck_on_commit_deletion_and_final_scope_settlement() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        root(&store).await;
        let owner = store.agent_access(1.into()).for_call("drive".into());
        let child = owner
            .create("child", &role(), &JsonObject::new())
            .await
            .unwrap();
        let reader = store.inspection(1.into(), InspectionScope::Subtree);
        {
            let cancelled = pin!(reader.wait_event(child, None));
            assert!(cancelled.now_or_never().is_none());
        }
        let mut waiting = pin!(reader.wait_event(child, None));
        assert!(waiting.as_mut().now_or_never().is_none());
        owner.send("work", child, &[]).await.unwrap();
        consume(&store, child).await;
        let first = ready(waiting).unwrap();
        assert_eq!(first.cursor, 0.into());
        let replay = reader.wait_event(child, None).await.unwrap().unwrap();
        assert_eq!(first, replay);

        store
            .append_tool_result(1.into(), &result("drive"))
            .await
            .unwrap();
        assert_eq!(store.reconcile_agent_scopes().await.unwrap(), 1);
        store
            .settle_interrupt(child, Some(first.cursor), &[])
            .await
            .unwrap();
        let end = reader
            .wait_event(child, Some(first.cursor))
            .await
            .unwrap()
            .unwrap();
        assert_matches!(
            end.payload,
            fleet_core::EventPayload::TurnEnd(TurnEnd::Interrupted)
        );
        let mut done = pin!(reader.wait_event(child, Some(end.cursor)));
        assert!(done.as_mut().now_or_never().is_none());
        store.reconcile_agent_scopes().await.unwrap();
        assert_eq!(ready(done), None);
        let mut deleted = pin!(reader.wait_event(1.into(), Some(u128::MAX.into())));
        assert!(deleted.as_mut().now_or_never().is_none());
        store.delete_agent(1.into()).await.unwrap();
        let error = deleted.await.unwrap_err();
        assert_matches!(error, StoreError::AgentNotFound);
    });
}

#[test]
fn an_ended_child_can_still_have_a_pending_interrupt() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        root(&store).await;
        let owner = store.agent_access(1.into()).for_call("drive".into());
        let child = owner
            .create("child", &role(), &JsonObject::new())
            .await
            .unwrap();
        store
            .append_tool_result(1.into(), &result("drive"))
            .await
            .unwrap();
        store.reconcile_agent_scopes().await.unwrap();
        let reader = store.inspection(1.into(), InspectionScope::Subtree);
        assert_eq!(reader.wait_event(child, None).await.unwrap(), None);

        store
            .interrupt_agent("interrupt", child, true, None)
            .await
            .unwrap();
        let mut wait = pin!(reader.wait_event(child, None));
        assert!(wait.as_mut().now_or_never().is_none());
        store.settle_interrupt(child, None, &[]).await.unwrap();
        let event = ready(wait).unwrap();
        assert_matches!(
            event.payload,
            fleet_core::EventPayload::TurnEnd(TurnEnd::Interrupted)
        );
    });
}

#[test]
fn changes_skip_unrelated_agents_and_recheck_the_requested_scope() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        root(&store).await;
        let reader = store.inspection(1.into(), InspectionScope::Subtree);
        let start = store.collection_revision().await.unwrap();
        let mut roots = pin!(reader.changes(AgentsScope::Roots, start));
        assert!(roots.as_mut().now_or_never().is_none());
        let other = Agent {
            id: 2.into(),
            role: role(),
            extensions: JsonObject::new(),
        };
        store.create_agent("other", &other, None).await.unwrap();
        let error = reader
            .changes(AgentsScope::Children(other.id, None), start)
            .await
            .unwrap_err();
        assert_matches!(error, StoreError::AgentDenied);
        let owner = store.agent_access(1.into()).for_call("drive".into());
        let child = owner
            .create("child", &role(), &JsonObject::new())
            .await
            .unwrap();
        let changes = reader
            .changes(AgentsScope::Children(1.into(), None), start)
            .await
            .unwrap();
        assert_eq!(ids(&changes.agents), [child]);
        let all = store.inspection(1.into(), InspectionScope::All);
        let removed = pin!(all.changes(AgentsScope::Roots, changes.revision));
        store.delete_agent(other.id).await.unwrap();
        assert_eq!(removed.await.unwrap().removed, [other.id]);
        store
            .send_message("update", 1.into(), &person(2))
            .await
            .unwrap();
        assert_eq!(ids(&ready(roots).agents), [1.into()]);
    });
}
