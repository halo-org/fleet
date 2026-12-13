//! Tests for stalled agents and their ancestors' counts.

#![cfg(test)]
#![cfg(feature = "subagents")]

use core::{assert_matches, num::NonZeroUsize, pin::Pin, pin::pin, time::Duration};
use fleet_core::{
    Agent, AgentId, AgentState, ClientStore as _, Configured, Event, EventPayload, JsonObject,
    Message, MessageMode, MessageOrigin, ModelOutput, ModelProvenance, ModelResponse, ModelUsage,
    RuntimeStore as _, StallReason, Timestamp, ToolCall, ToolKey, ToolOutput, ToolResult, Wake,
};
use fleet_kit::{
    AgentCollection as _, AgentKind, AgentSummary, Agents as _, AgentsFilter, AgentsQuery,
    AgentsScope, ChildFilter, ChildState, EventDirection, EventQuery, EventRecord, InboxFilter,
    Queries as _, QueryUpdate,
};
use fleet_store::{Store, StoreError};
use futures_util::{FutureExt as _, StreamExt as _};
use serde_json::json;

fn role() -> Configured<fleet_core::RoleName> {
    Configured {
        name: "assistant".into(),
        config: JsonObject::new(),
    }
}

fn reason() -> StallReason {
    StallReason::RoleNotFound {
        role: "assistant".into(),
    }
}

fn message(id: u128) -> Message {
    Message {
        id: id.into(),
        origin: MessageOrigin::Client,
        mode: MessageMode::Queue,
        content: vec![],
    }
}

fn response(output: Vec<ModelOutput>) -> ModelResponse {
    ModelResponse {
        output,
        usage: ModelUsage {
            input: 1,
            output: 1,
            cache_read: 0,
            cache_write: 0,
            context: 2,
        },
        provenance: ModelProvenance {
            provider_id: "test".into(),
            model_id: "test".into(),
        },
        continuation_token: None,
    }
}

/// Consumes the agent's messages and answers with an async `drive` call.
async fn drive(store: &Store, id: AgentId) {
    let call = ModelOutput::ToolCall(ToolCall {
        id: "drive".into(),
        tool: ToolKey::Tool("drive".into()),
        is_async: true,
        input: JsonObject::new(),
    });
    let state = store.agent_state(id).await.unwrap().unwrap();
    store
        .consume_messages(id, state.latest_event, true)
        .await
        .unwrap();
    let state = store.agent_state(id).await.unwrap().unwrap();
    store
        .append_model_response(id, state.latest_event.unwrap(), true, &response(vec![call]))
        .await
        .unwrap();
}

/// Creates a root agent, a child driven by its `drive` call, and a grandchild driven by the
/// child's, and stalls the grandchild mid-turn.
async fn chain(store: &Store) -> [AgentId; 3] {
    let root = AgentId::from(1);
    let agent = Agent {
        id: root,
        role: role(),
        extensions: JsonObject::new(),
    };
    store
        .create_agent("root", &agent, Some(&message(1)))
        .await
        .unwrap();
    drive(store, root).await;

    let child = create(store, root).await;
    drive(store, child).await;
    let grandchild = create(store, child).await;
    store
        .consume_messages(grandchild, None, true)
        .await
        .unwrap();
    stall(store, grandchild, &reason()).await.unwrap();
    [root, child, grandchild]
}

/// Stalls an agent at its current state.
async fn stall(store: &Store, id: AgentId, reason: &StallReason) -> Result<(), StoreError> {
    stall_until(store, id, reason, None).await
}

/// Stalls an agent at its current state until an optional deadline.
async fn stall_until(
    store: &Store,
    id: AgentId,
    reason: &StallReason,
    until: Option<Timestamp>,
) -> Result<(), StoreError> {
    let state = store.agent_state(id).await.unwrap().unwrap();
    store
        .stall(id, state.latest_event, state.stall_token, reason, until)
        .await
}

/// Creates an agent driven by the parent's `drive` call and sends it a message.
async fn create(store: &Store, parent: AgentId) -> AgentId {
    let access = store.agent_access(parent).for_call("drive".into());
    let id = access
        .create("agent", &role(), &JsonObject::new())
        .await
        .unwrap();
    access.send("message", id, &[]).await.unwrap();
    id
}

/// Returns each agent's stall reason and stalled descendant count from its activity and summary.
///
/// Children are scanned among their parent's stalled children exactly when either is set.
async fn stalls(store: &Store, ids: [AgentId; 3]) -> Vec<(Option<StallReason>, u64)> {
    let mut stalls = Vec::new();
    for (index, id) in ids.into_iter().enumerate() {
        let QueryUpdate::Changed(activity) = store.activity(id, None).await.unwrap().value else {
            panic!("activity is returned without a revision");
        };
        let filter = index
            .checked_sub(1)
            .map_or(AgentsFilter::Roots(InboxFilter::All), |parent| {
                AgentsFilter::Children(ids[parent], None, ChildFilter::All)
            });
        let query = AgentsQuery {
            filter,
            ..AgentsQuery::default()
        };
        let page = store.agents(query).await.unwrap();
        let summary = page
            .agents
            .into_iter()
            .find(|agent| agent.id == id)
            .unwrap();
        assert_eq!(
            (&summary.stalled, summary.stalled_descendants),
            (&activity.stalled, activity.stalled_descendants)
        );
        if let Some(parent) = index.checked_sub(1) {
            let stalled = store.agents(stalled_children(ids[parent])).await.unwrap();
            assert_eq!(
                stalled.agents.contains(&summary),
                summary.stalled.is_some() || summary.stalled_descendants != 0
            );
        }
        stalls.push((activity.stalled, activity.stalled_descendants));
    }
    stalls
}

fn stalled_children(parent: AgentId) -> AgentsQuery {
    AgentsQuery {
        filter: AgentsFilter::StalledChildren(parent, ChildFilter::All),
        ..AgentsQuery::default()
    }
}

fn no_stalls() -> Vec<(Option<StallReason>, u64)> {
    vec![(None, 0), (None, 0), (None, 0)]
}

/// Returns the grandchild's stall deadline from its activity and summary.
async fn deadline(store: &Store, [_, child, grandchild]: [AgentId; 3]) -> Option<Timestamp> {
    let QueryUpdate::Changed(activity) = store.activity(grandchild, None).await.unwrap().value
    else {
        panic!("activity is returned without a revision");
    };
    let query = AgentsQuery {
        filter: AgentsFilter::Children(child, None, ChildFilter::All),
        ..AgentsQuery::default()
    };
    let summary = store.agents(query).await.unwrap().agents.remove(0);
    assert_eq!(summary.stalled_until, activity.stalled_until);
    activity.stalled_until
}

#[test]
fn stalling_conflicts_with_newer_state() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        let [root, child, grandchild] = chain(&store).await;
        let access = store.agent_access(root).for_call("drive".into());
        let state = async |id| store.agent_state(id).await.unwrap().unwrap();
        let conflicts = async |id, before: AgentState| {
            let error = store
                .stall(id, before.latest_event, before.stall_token, &reason(), None)
                .await
                .unwrap_err();
            assert_matches!(error, StoreError::Conflict(_));
        };

        let before = state(grandchild).await;
        store.resume_agent("resume", grandchild).await.unwrap();
        conflicts(grandchild, before).await;

        let before = state(grandchild).await;
        store
            .resume_agent("resume-again", grandchild)
            .await
            .unwrap();
        store
            .stall(
                grandchild,
                before.latest_event,
                before.stall_token,
                &reason(),
                None,
            )
            .await
            .unwrap();

        let before = state(child).await;
        access.send("send", child, &[]).await.unwrap();
        conflicts(child, before).await;

        let before = state(child).await;
        store
            .interrupt_tool_calls("interrupt", child, &["drive".into()])
            .await
            .unwrap();
        conflicts(child, before).await;

        let before = state(root).await;
        store
            .interrupt_agent("interrupt-root", root, false, None)
            .await
            .unwrap();
        conflicts(root, before).await;

        let before = state(grandchild).await;
        store
            .append_model_response(grandchild, 0.into(), true, &response(vec![]))
            .await
            .unwrap();
        conflicts(grandchild, before).await;
    });
}

#[test]
fn ending_a_scope_conflicts_with_stalling_its_agent() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        let [root, child, _] = chain(&store).await;
        let access = store.agent_access(root).for_call("drive".into());
        let state = store.agent_state(child).await.unwrap().unwrap();
        store.park(child, state.latest_event).await.unwrap();
        access.send("queue", child, &[]).await.unwrap();

        let before = store.agent_state(child).await.unwrap().unwrap();
        store
            .interrupt_tool_calls("interrupt", root, &["drive".into()])
            .await
            .unwrap();
        store.reconcile_agent_scopes().await.unwrap();

        let error = store
            .stall(
                child,
                before.latest_event,
                before.stall_token,
                &reason(),
                None,
            )
            .await
            .unwrap_err();
        assert_matches!(error, StoreError::Conflict(_));
    });
}

#[test]
fn parents_created_after_their_stalled_children_count_them() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        let agent = |id: u128, parent: Option<u128>| Agent {
            id: id.into(),
            role: role(),
            extensions: parent.map_or_else(JsonObject::new, |parent| {
                JsonObject::from_iter([(
                    "fleet.parent".into(),
                    json!({ "agent": parent.to_string(), "call": "drive" }),
                )])
            }),
        };
        store
            .create_agent("child", &agent(2, Some(1)), None)
            .await
            .unwrap();
        stall(&store, 2.into(), &reason()).await.unwrap();
        store
            .create_agent("root", &agent(1, Some(0)), None)
            .await
            .unwrap();
        store
            .create_agent("ancestor", &agent(0, None), None)
            .await
            .unwrap();

        let counts = async || {
            let mut counts = Vec::new();
            for id in [0, 1] {
                let QueryUpdate::Changed(activity) =
                    store.activity(id.into(), None).await.unwrap().value
                else {
                    panic!("activity is returned without a revision");
                };
                counts.push(activity.stalled_descendants);
            }
            counts
        };
        assert_eq!(counts().await, [1, 1]);

        store.resume_subtree("resume", 0.into()).await.unwrap();
        assert_eq!(counts().await, [0, 0]);
        assert!(
            !store
                .agent_state(2.into())
                .await
                .unwrap()
                .unwrap()
                .is_stalled
        );
    });
}

#[test]
fn stalled_agents_are_counted_by_their_ancestors() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        let ids = chain(&store).await;
        let state = store.agent_state(ids[1]).await.unwrap().unwrap();

        assert!(store.agent_state(ids[2]).await.unwrap().unwrap().is_stalled);
        assert_eq!(
            stalls(&store, ids).await,
            [(None, 1), (None, 1), (Some(reason()), 0)]
        );

        let reason = StallReason::ModelError {
            model: "model".into(),
        };
        store
            .stall(ids[1], state.latest_event, state.stall_token, &reason, None)
            .await
            .unwrap();
        assert_eq!(
            stalls(&store, ids).await,
            [(None, 2), (Some(reason), 1), (Some(self::reason()), 0)]
        );

        store.resume_subtree("resume", ids[0]).await.unwrap();
        assert_eq!(stalls(&store, ids).await, no_stalls());
    });
}

#[test]
fn clearing_stalls_and_ending_scopes_uncount_stalled_agents() {
    #[derive(Clone, Copy)]
    enum Path {
        Message,
        Interrupt,
        InterruptToolCalls,
        Resume,
        ResumeSubtree,
        CompleteDrivingCall,
        InterruptDrivingCall,
    }

    let paths = [
        Path::Message,
        Path::Interrupt,
        Path::InterruptToolCalls,
        Path::Resume,
        Path::ResumeSubtree,
        Path::CompleteDrivingCall,
        Path::InterruptDrivingCall,
    ];

    for (index, path) in paths.into_iter().enumerate() {
        println!("path: {index}");

        futures_executor::block_on(async {
            let store = Store::memory().unwrap();
            let [root, child, grandchild] = chain(&store).await;

            match path {
                Path::Message => {
                    let access = store.agent_access(child).for_call("drive".into());
                    access.send("send", grandchild, &[]).await.unwrap();
                }
                Path::Interrupt => store
                    .interrupt_agent("interrupt", grandchild, false, None)
                    .await
                    .unwrap(),
                Path::InterruptToolCalls => store
                    .interrupt_tool_calls("interrupt", grandchild, &[])
                    .await
                    .unwrap(),
                Path::Resume => store.resume_agent("resume", grandchild).await.unwrap(),
                Path::ResumeSubtree => store.resume_subtree("resume", root).await.unwrap(),
                Path::CompleteDrivingCall => {
                    let result = ToolResult {
                        call_id: "drive".into(),
                        output: ToolOutput {
                            content: vec![],
                            structured_content: None,
                            is_error: false,
                        },
                    };
                    store.append_tool_result(child, &result).await.unwrap();
                    store.reconcile_agent_scopes().await.unwrap();
                }
                Path::InterruptDrivingCall => {
                    store
                        .interrupt_tool_calls("interrupt", child, &["drive".into()])
                        .await
                        .unwrap();
                    store.reconcile_agent_scopes().await.unwrap();
                }
            }

            let ids = [root, child, grandchild];
            assert_eq!(stalls(&store, ids).await, no_stalls());
            assert!(
                !store
                    .agent_state(grandchild)
                    .await
                    .unwrap()
                    .unwrap()
                    .is_stalled
            );
        });
    }
}

#[test]
fn ancestors_receive_their_stalled_descendant_counts_live() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        let ids = chain(&store).await;
        store.resume_agent("resume", ids[2]).await.unwrap();
        let root = store.activity(ids[0], None).await.unwrap().revision;
        let collection = store.collection_revision().await.unwrap();
        let mut updates = pin!(store.updates(ids[0], root));
        let mut agents = pin!(store.agents_updates(AgentsScope::Roots, collection));
        assert!(updates.as_mut().now_or_never().is_none());
        assert!(agents.as_mut().now_or_never().is_none());

        stall(&store, ids[2], &reason()).await.unwrap();

        let updates = ready(updates);
        assert_matches!(
            updates.activity,
            QueryUpdate::Changed(activity) if activity.stalled_descendants == 1
        );
        let mut agents = ready(agents);
        let summary = loop {
            if let Some(summary) = agents.agents.iter().find(|agent| agent.id == ids[0]) {
                break summary.clone();
            }
            agents = store
                .agents_updates(AgentsScope::Roots, agents.revision)
                .await
                .unwrap();
        };
        assert_eq!(summary.stalled_descendants, 1);
    });
}

/// Waits a bounded time for a subscription that is already registered.
fn ready<T, E: core::fmt::Debug>(mut future: Pin<&mut impl Future<Output = Result<T, E>>>) -> T {
    for _ in 0..500 {
        if let Some(result) = future.as_mut().now_or_never() {
            return result.unwrap();
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("subscription was not notified");
}

#[test]
fn stalled_agents_stay_stalled_and_asleep_after_reopening() {
    let path = std::env::temp_dir().join(format!("fleet-stalls-{}.redb", std::process::id()));

    futures_executor::block_on(async {
        let ids = chain(&Store::open(&path).unwrap()).await;
        let store = Store::open(&path).unwrap();
        let wakes = store
            .wakes()
            .take_while(|wake| core::future::ready(!matches!(wake, Ok(Wake::Idle))))
            .map(Result::unwrap)
            .collect::<Vec<_>>()
            .await;

        assert!(!wakes.contains(&Wake::Reconcile(ids[2])));
        assert!(wakes.contains(&Wake::Reconcile(ids[1])));
        assert_eq!(
            stalls(&store, ids).await,
            [(None, 1), (None, 1), (Some(reason()), 0)]
        );
    });

    std::fs::remove_file(path).unwrap();
}

#[test]
fn tool_results_keep_stalls_and_wake_nothing() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        let id = AgentId::from(1);
        let agent = Agent {
            id,
            role: role(),
            extensions: JsonObject::new(),
        };
        let result = ToolResult {
            call_id: "drive".into(),
            output: ToolOutput {
                content: vec![],
                structured_content: None,
                is_error: false,
            },
        };
        store
            .create_agent("agent", &agent, Some(&message(1)))
            .await
            .unwrap();
        let mut wakes = pin!(store.wakes());
        assert_eq!(wakes.next().await.unwrap().unwrap(), Wake::Reconcile(id));

        drive(&store, id).await;
        stall_until(&store, id, &reason(), Some(Timestamp::from(1_000)))
            .await
            .unwrap();
        let access = store.agent_access(id).for_call("drive".into());
        access.send("tick", id, &[]).await.unwrap();
        store.append_tool_result(id, &result).await.unwrap();

        assert_eq!(wakes.next().await.unwrap().unwrap(), Wake::Idle);
        let state = store.agent_state(id).await.unwrap().unwrap();
        assert!(state.is_stalled && !state.has_pending_messages);
        assert_eq!(store.next_stall_deadline().await.unwrap(), Some(1_000));
    });
}

#[test]
fn messages_from_tool_calls_keep_stalls() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        let id = AgentId::from(1);
        let agent = Agent {
            id,
            role: role(),
            extensions: JsonObject::new(),
        };
        store
            .create_agent("agent", &agent, Some(&message(1)))
            .await
            .unwrap();
        let mut wakes = pin!(store.wakes());
        assert_eq!(wakes.next().await.unwrap().unwrap(), Wake::Reconcile(id));

        drive(&store, id).await;
        stall(&store, id, &reason()).await.unwrap();
        let access = store.agent_access(id).for_call("drive".into());
        let tick = access.send("tick", id, &[]).await.unwrap();

        assert_eq!(wakes.next().await.unwrap().unwrap(), Wake::Idle);
        let state = store.agent_state(id).await.unwrap().unwrap();
        assert!(state.is_stalled && state.has_pending_messages);
        store.resume_agent("resume", id).await.unwrap();
        assert_eq!(wakes.next().await.unwrap().unwrap(), Wake::Reconcile(id));
        store
            .consume_messages(id, state.latest_event, true)
            .await
            .unwrap();
        let mut events = fleet_kit::Queries::events(&store, id, EventQuery::default())
            .await
            .unwrap()
            .value
            .events;
        assert_matches!(
            events.pop().unwrap(),
            EventRecord::Settled(Event {
                payload: EventPayload::Input(message, MessageOrigin::ToolCall(call), _),
                ..
            }) if message == tick && call == "drive".into()
        );
    });
}

#[test]
fn passed_deadlines_resume_agents() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        let ids = chain(&store).await;
        let until = Timestamp::from(1_000);
        stall_until(&store, ids[2], &reason(), Some(until))
            .await
            .unwrap();
        let before = store.agent_state(ids[2]).await.unwrap().unwrap();
        let mut wakes = pin!(store.wakes());
        while wakes.next().await.unwrap().unwrap() != Wake::Idle {}

        assert_eq!(deadline(&store, ids).await, Some(until));
        assert_eq!(store.next_stall_deadline().await.unwrap(), Some(1_000));
        store.expire_stalls(999).await.unwrap();
        assert_eq!(deadline(&store, ids).await, Some(until));
        assert_eq!(
            stalls(&store, ids).await,
            [(None, 1), (None, 1), (Some(reason()), 0)]
        );

        store.expire_stalls(1_000).await.unwrap();

        assert_eq!(
            wakes.next().await.unwrap().unwrap(),
            Wake::Reconcile(ids[2])
        );
        assert_eq!(deadline(&store, ids).await, None);
        assert_eq!(stalls(&store, ids).await, no_stalls());
        assert_eq!(store.next_stall_deadline().await.unwrap(), None);
        let error = store
            .stall(
                ids[2],
                before.latest_event,
                before.stall_token,
                &reason(),
                None,
            )
            .await
            .unwrap_err();
        assert_matches!(error, StoreError::Conflict(_));
    });
}

#[test]
fn deadlines_are_replaced_and_cleared_with_their_stalls() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        let ids = chain(&store).await;
        let changed = store.stall_deadline_changed();

        stall_until(&store, ids[2], &reason(), Some(2_000.into()))
            .await
            .unwrap();
        assert_eq!(changed.now_or_never(), Some(()));
        stall_until(&store, ids[2], &reason(), Some(3_000.into()))
            .await
            .unwrap();
        assert_eq!(deadline(&store, ids).await, Some(3_000.into()));
        assert_eq!(store.next_stall_deadline().await.unwrap(), Some(3_000));
        store.expire_stalls(2_000).await.unwrap();
        assert_eq!(deadline(&store, ids).await, Some(3_000.into()));

        stall(&store, ids[2], &reason()).await.unwrap();
        assert_eq!(store.next_stall_deadline().await.unwrap(), None);
        store.expire_stalls(u64::MAX).await.unwrap();
        assert_eq!(deadline(&store, ids).await, None);
        assert_eq!(stalls(&store, ids).await[2], (Some(reason()), 0));

        stall_until(&store, ids[2], &reason(), Some(4_000.into()))
            .await
            .unwrap();
        store.resume_agent("resume", ids[2]).await.unwrap();
        assert_eq!(deadline(&store, ids).await, None);
        assert_eq!(stalls(&store, ids).await, no_stalls());
        assert_eq!(store.next_stall_deadline().await.unwrap(), None);
    });
}

#[test]
fn overdue_deadlines_resume_agents_after_reopening() {
    let path = std::env::temp_dir().join(format!("fleet-deadlines-{}.redb", std::process::id()));

    futures_executor::block_on(async {
        let ids = {
            let store = Store::open(&path).unwrap();
            let ids = chain(&store).await;
            stall_until(&store, ids[2], &reason(), Some(1.into()))
                .await
                .unwrap();
            ids
        };
        let store = Store::open(&path).unwrap();
        let wakes = store
            .wakes()
            .take_while(|wake| core::future::ready(!matches!(wake, Ok(Wake::Idle))))
            .map(Result::unwrap)
            .collect::<Vec<_>>()
            .await;

        assert!(wakes.contains(&Wake::Reconcile(ids[2])));
        assert_eq!(stalls(&store, ids).await, no_stalls());
        assert_eq!(store.next_stall_deadline().await.unwrap(), None);
    });

    std::fs::remove_file(path).unwrap();
}

#[test]
fn deleting_a_stalled_tree_interrupts_it_and_rejects_runtime_writes() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        let ids = chain(&store).await;
        stall_until(&store, ids[2], &reason(), Some(1_000.into()))
            .await
            .unwrap();
        let mut wakes = pin!(store.wakes());
        while wakes.next().await.unwrap().unwrap() != Wake::Idle {}

        let error = store.delete_agent(ids[1]).await.unwrap_err();
        assert_matches!(error, StoreError::AgentDenied);
        store.delete_agent(ids[0]).await.unwrap();

        let woken = wakes.take(3).map(Result::unwrap).collect::<Vec<_>>().await;
        let mut sorted = ids;
        sorted.sort();
        assert_eq!(woken, sorted.map(Wake::Interrupt));
        for id in ids {
            assert_eq!(store.agent_state(id).await.unwrap(), None);
        }
        assert_eq!(store.next_stall_deadline().await.unwrap(), None);
        let result = ToolResult {
            call_id: "drive".into(),
            output: ToolOutput {
                content: vec![],
                structured_content: None,
                is_error: false,
            },
        };
        let error = store.append_tool_result(ids[0], &result).await.unwrap_err();
        assert_matches!(error, StoreError::AgentNotFound);
    });
}

#[test]
fn stalled_children_are_scanned_alone_in_order_and_by_state() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        let [root, child, _] = chain(&store).await;
        let access = store.agent_access(root).for_call("drive".into());
        let mut others = Vec::new();
        for (create, send) in [("a", "send-a"), ("b", "send-b"), ("c", "send-c")] {
            let id = access
                .create(create, &role(), &JsonObject::new())
                .await
                .unwrap();
            access.send(send, id, &[]).await.unwrap();
            store.consume_messages(id, None, true).await.unwrap();
            others.push(id);
        }
        stall(&store, others[0], &reason()).await.unwrap();
        stall(&store, others[2], &reason()).await.unwrap();
        store.resume_agent("resume", others[2]).await.unwrap();
        let scan = async |filter: AgentsFilter, direction| {
            let mut agents = Vec::new();
            let mut from = None;
            loop {
                let query = AgentsQuery {
                    filter: filter.clone(),
                    from,
                    direction,
                    limit: NonZeroUsize::MIN,
                    ..AgentsQuery::default()
                };
                let page = store.agents(query).await.unwrap();
                agents.extend(page.agents);
                match page.next {
                    Some(next) => from = Some(next),
                    None => break agents,
                }
            }
        };
        let compare = async || {
            let mut matches = Vec::new();
            for filter in [
                ChildFilter::All,
                ChildFilter::Live,
                ChildFilter::State(ChildState::Idle),
                ChildFilter::State(ChildState::Working),
                ChildFilter::State(ChildState::Ended),
            ] {
                for direction in [EventDirection::Forward, EventDirection::Backward] {
                    let stalled = AgentsFilter::StalledChildren(root, filter);
                    let mut children =
                        scan(AgentsFilter::Children(root, None, filter), direction).await;
                    children
                        .retain(|agent| agent.stalled.is_some() || agent.stalled_descendants != 0);
                    matches.push(scan(stalled, direction).await == children);
                }
            }
            assert_eq!(matches, [true; 10]);
            let state = |summary: &AgentSummary| {
                let AgentKind::Child { state, .. } = summary.kind else {
                    panic!("agent is a root");
                };
                (summary.id, state)
            };
            let stalled = scan(
                AgentsFilter::StalledChildren(root, ChildFilter::All),
                EventDirection::Forward,
            )
            .await;
            let until = AgentsQuery {
                until: Some(stalled[1].position),
                ..stalled_children(root)
            };
            assert_eq!(store.agents(until).await.unwrap().agents, stalled[..1]);
            stalled.iter().map(state).collect::<Vec<_>>()
        };

        let before = compare().await;
        access.send("send", child, &[]).await.unwrap();
        let after = compare().await;

        assert_eq!(
            before,
            [(child, ChildState::Idle), (others[0], ChildState::Working)]
        );
        assert_eq!(
            after,
            [
                (others[0], ChildState::Working),
                (child, ChildState::Working)
            ]
        );
    });
}
