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
