use super::*;
use fleet_core::EventPayload;
use fleet_store::AgentDelivery;

#[test]
fn a_child_correlates_direct_and_nested_requests_but_queues_progress_to_itself() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        root(&store).await;
        let owner = store.agent_task_access(1.into(), "drive".into());
        let (_, child) = owner
            .spawn_task("start", "web", &role(), &JsonObject::new(), None)
            .await
            .unwrap();
        let send = async |driver: &str, path: Vec<(u64, String)>, prompt: &str| {
            let delivery = store
                .agent_task_access(1.into(), driver.into())
                .nested(path)
                .send_task("message", "web", None, &[ContentBlock::Text(prompt.into())])
                .await
                .unwrap();
            let AgentDelivery::Queued(id, message) = delivery else {
                panic!("{delivery:?}")
            };
            assert_eq!(id, child);
            message
        };
        let direct = send("other", vec![], "open docs").await;
        store
            .append_model_response(1.into(), 2.into(), false, &response(vec![call("script")]))
            .await
            .unwrap();
        let nested = send("script", vec![(0, "one".into())], "read").await;
        answer(
            &store,
            child,
            vec![call("monitor"), ModelOutput::Text("ok".into())],
        )
        .await;
        let monitor = store.agent_access(child).for_call("monitor".into());
        let progress = monitor
            .send("tick", child, &[ContentBlock::Text("loaded".into())])
            .await
            .unwrap();
        assert!(pending(&store, 1.into()).await.is_empty());
        let denied = monitor.send("parent", 1.into(), &[]).await.unwrap_err();
        assert_matches!(denied, StoreError::AgentDenied);
        answer(&store, child, vec![ModelOutput::Text("docs".into())]).await;
        assert_eq!(
            pending(&store, child).await,
            [(progress, MessageOrigin::ToolCall("monitor".into()))]
        );

        for (message, text) in [(nested, "docs"), (direct, "ok")] {
            let end = store.wait_for_turn_end(child, message).await.unwrap();
            let page = fleet_kit::Queries::events(
                &store,
                child,
                EventQuery {
                    from: Some(end.cursor),
                    direction: EventDirection::Backward,
                    limit: NonZeroUsize::MIN,
                    ..EventQuery::default()
                },
            )
            .await
            .unwrap();
            let fleet_kit::EventRecord::Settled(event) = page.value.events.last().unwrap() else {
                panic!("no response")
            };
            assert_matches!(&event.payload, EventPayload::ModelResponse(response)
                if response.output.last() == Some(&ModelOutput::Text(text.into())));
        }
    });
}
