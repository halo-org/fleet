//! Collection scans, lifecycle transitions, and resumption across raced reads.

#![cfg(feature = "queries")]

use core::{assert_matches, num::NonZeroUsize, pin::Pin, pin::pin, time::Duration};
use fleet_core::{
    Agent, AgentId, ClientStore as _, Configured, ContentBlock, JsonObject, Message, MessageMode,
    MessageOrigin, ModelOutput, ModelProvenance, ModelResponse, ModelResponseChunk, ModelUsage,
    RuntimeStore as _, ToolCall, ToolKey, ToolOutput, ToolResult,
};
use fleet_kit::{
    AgentCollection as _, AgentKind, AgentParent, AgentSection, AgentSummary, AgentsFilter,
    AgentsQuery, AgentsScope, AgentsUpdates, ChildFilter, ChildState, CollectionRevision,
    EventDirection, Extension as _, InboxAction, InboxFilter, InboxState, Queries, QueryUpdate,
};
use fleet_store::{Store, StoreError, WorkspaceRelease, WorkspaceReleaseState};
use futures_util::{FutureExt as _, future};
use std::time::{SystemTime, UNIX_EPOCH};

fn agent(id: u128) -> Agent {
    Agent {
        id: id.into(),
        role: Configured {
            name: "assistant".into(),
            config: JsonObject::new(),
        },
        extensions: JsonObject::new(),
    }
}

fn message(id: u128) -> Message {
    Message {
        id: id.into(),
        origin: MessageOrigin::Client,
        mode: MessageMode::Steer,
        content: vec![ContentBlock::Text("hello".into())],
    }
}

fn response() -> ModelResponse {
    ModelResponse {
        output: vec![ModelOutput::Text("done".into())],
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

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock is after Unix epoch")
        .as_millis()
        .try_into()
        .expect("timestamp fits u64")
}

async fn settle(store: &Store, key: &str) -> AgentSummary {
    let version = summary(store, 1).await.version;
    store
        .set_inbox(key, 1.into(), version, InboxAction::Settle)
        .await
        .expect("agent can be settled");
    summary(store, 1).await
}

async fn releases(store: &Store, now: u64) -> (Vec<WorkspaceRelease>, Option<u64>) {
    store
        .workspace_releases(now, Some(60_000))
        .await
        .expect("releases can be read")
}

fn agents(releases: &[WorkspaceRelease]) -> Vec<AgentId> {
    releases.iter().map(WorkspaceRelease::agent).collect()
}

fn inbox(summary: &AgentSummary) -> InboxState {
    let AgentKind::Root { inbox, .. } = summary.kind else {
        panic!("agent is a child");
    };
    inbox
}

fn pinned_at(summary: &AgentSummary) -> Option<u64> {
    let AgentKind::Root { pinned, .. } = summary.kind else {
        panic!("agent is a child");
    };
    pinned
}

async fn root_updates(store: &Store, after: CollectionRevision) -> AgentsUpdates {
    store
        .agents_updates(AgentsScope::Roots, after)
        .await
        .expect("root updates can be read")
}

async fn summary(store: &Store, id: u128) -> AgentSummary {
    store
        .agents(AgentsQuery::default())
        .await
        .expect("collection can be read")
        .agents
        .into_iter()
        .find(|row| row.id == id.into())
        .expect("requested agent exists")
}

#[test]
fn raced_scans_resume_from_the_minimum_and_coalesce_superseded_versions() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        store.create_agent("create", &agent(1), None).await.unwrap();
        store
            .set_inbox(
                "settle",
                1.into(),
                summary(&store, 1).await.version,
                InboxAction::Settle,
            )
            .await
            .unwrap();
        let unsettled = store
            .agents(AgentsQuery {
                filter: AgentsFilter::Roots(InboxFilter::Unsettled),
                ..AgentsQuery::default()
            })
            .await
            .unwrap();
        assert_eq!(unsettled.agents, []);

        store
            .send_message("send", 1.into(), &message(1))
            .await
            .unwrap();
        let settled = store
            .agents(AgentsQuery {
                filter: AgentsFilter::Roots(InboxFilter::State(InboxState::Settled)),
                ..AgentsQuery::default()
            })
            .await
            .unwrap();
        assert_eq!(settled.agents, []);
        let update = root_updates(&store, unsettled.revision.min(settled.revision)).await;
        assert_eq!(inbox(&update.agents[0]), InboxState::Busy);

        store.consume_messages(1.into(), None, true).await.unwrap();
        store
            .append_model_response(1.into(), 0.into(), true, &response())
            .await
            .unwrap();
        store
            .set_inbox(
                "settle-again",
                1.into(),
                summary(&store, 1).await.version,
                InboxAction::Settle,
            )
            .await
            .unwrap();
        let later = store.agents(AgentsQuery::default()).await.unwrap();
        let catchup = root_updates(&store, update.revision).await;
        assert_eq!(catchup.agents, later.agents);
        assert_eq!(catchup.revision, later.revision);
        assert_eq!(inbox(&catchup.agents[0]), InboxState::Settled);
        assert_eq!(root_updates(&store, update.revision).await, catchup);
    });
}

#[test]
fn messages_reopen_settled_agents_before_consumption() {
    futures_executor::block_on(async {
        for mode in [MessageMode::Steer, MessageMode::Queue] {
            let store = Store::memory().unwrap();
            let message = Message { mode, ..message(1) };
            store.create_agent("create", &agent(1), None).await.unwrap();
            store
                .set_inbox(
                    "settle",
                    1.into(),
                    summary(&store, 1).await.version,
                    InboxAction::Settle,
                )
                .await
                .unwrap();
            let settled = summary(&store, 1).await;

            store
                .send_message("send", 1.into(), &message)
                .await
                .unwrap();
            let busy = summary(&store, 1).await;
            let state = store.agent_state(1.into()).await.unwrap().unwrap();

            assert_eq!(inbox(&busy), InboxState::Busy);
            assert!(busy.version > settled.version);
            assert_eq!(state.latest_event, None);

            let update = root_updates(&store, settled.version).await;
            assert_eq!(update.agents, vec![busy.clone()]);

            let error = store
                .set_inbox("stale", 1.into(), settled.version, InboxAction::Settle)
                .await
                .unwrap_err();
            assert_matches!(error, StoreError::PreconditionFailed);

            let error = store
                .set_inbox("busy", 1.into(), busy.version, InboxAction::Settle)
                .await
                .unwrap_err();
            assert_matches!(error, StoreError::Conflict(_));
        }
    });
}

#[test]
fn withdrawing_the_last_pending_message_republishes_the_summary() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        let queued = |id| Message {
            mode: MessageMode::Queue,
            ..message(id)
        };
        store.create_agent("create", &agent(1), None).await.unwrap();
        store
            .send_message("send 1", 1.into(), &queued(1))
            .await
            .unwrap();
        store
            .send_message("send 2", 1.into(), &queued(2))
            .await
            .unwrap();
        let busy = summary(&store, 1).await;
        assert_eq!(inbox(&busy), InboxState::Busy);

        store
            .withdraw_message("withdraw 1", 1.into(), 1.into())
            .await
            .unwrap();
        assert_eq!(store.collection_revision().await.unwrap(), busy.version);
        assert_eq!(summary(&store, 1).await, busy);

        let (update, ()) = future::join(root_updates(&store, busy.version), async {
            store
                .withdraw_message("withdraw 2", 1.into(), 2.into())
                .await
                .unwrap();
        })
        .await;
        let idle = summary(&store, 1).await;
        assert_eq!(inbox(&idle), InboxState::Pending);
        assert!(idle.version > busy.version);
        assert_eq!(update.agents, vec![idle]);
    });
}

#[test]
fn pages_are_scans_and_a_removed_boundary_still_works() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        for id in 1..=6 {
            store
                .create_agent(&format!("create-{id}"), &agent(id), None)
                .await
                .unwrap();
            store
                .set_inbox(
                    &format!("settle-{id}"),
                    id.into(),
                    summary(&store, id).await.version,
                    InboxAction::Settle,
                )
                .await
                .unwrap();
        }
        let query = AgentsQuery {
            filter: AgentsFilter::Roots(InboxFilter::State(InboxState::Settled)),
            direction: EventDirection::Backward,
            limit: NonZeroUsize::new(2).unwrap(),
            ..AgentsQuery::default()
        };
        let first = store.agents(query.clone()).await.unwrap();
        assert_eq!(
            first
                .agents
                .iter()
                .map(|row| u128::from(row.id))
                .collect::<Vec<_>>(),
            vec![6, 5]
        );
        let boundary = first.next.unwrap();
        store
            .set_inbox(
                "restore-boundary",
                5.into(),
                first.agents[1].version,
                InboxAction::Pending,
            )
            .await
            .unwrap();
        let second = store
            .agents(AgentsQuery {
                from: Some(boundary),
                ..query.clone()
            })
            .await
            .unwrap();
        assert_eq!(
            second
                .agents
                .iter()
                .map(|row| u128::from(row.id))
                .collect::<Vec<_>>(),
            vec![4, 3]
        );
        let last = store
            .agents(AgentsQuery {
                from: second.next,
                ..query.clone()
            })
            .await
            .unwrap();
        assert_eq!(
            last.agents
                .iter()
                .map(|row| u128::from(row.id))
                .collect::<Vec<_>>(),
            vec![2, 1]
        );
        assert_eq!(last.next, None);
        let bounded = store
            .agents(AgentsQuery {
                until: Some(boundary),
                ..query.clone()
            })
            .await
            .unwrap();
        assert_eq!(bounded.agents.len(), 1);
        assert_eq!(bounded.agents[0].id, 6.into());
        let empty = store
            .agents(AgentsQuery {
                since: Some(second.revision),
                ..query.clone()
            })
            .await
            .unwrap();
        assert_eq!(empty.agents, []);
        assert_eq!(empty.revision, second.revision);
        assert!(matches!(
            store
                .agents(AgentsQuery {
                    since: Some(CollectionRevision(u128::MAX)),
                    ..query
                })
                .await,
            Err(StoreError::InvalidRevision)
        ));
    });
}

#[test]
fn snoozes_are_idle_only_version_checked_and_cancelled_by_activity() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        store.create_agent("create", &agent(1), None).await.unwrap();
        let original = summary(&store, 1).await;
        let agent_revision = Queries::agent(&store, 1.into(), None)
            .await
            .unwrap()
            .revision;
        let deadline = now() + 60_000;
        store
            .set_inbox(
                "snooze",
                1.into(),
                original.version,
                InboxAction::Snooze(deadline),
            )
            .await
            .unwrap();
        assert_eq!(
            Queries::agent(&store, 1.into(), None)
                .await
                .unwrap()
                .revision,
            agent_revision
        );
        assert_eq!(store.next_snooze().await.unwrap(), Some(deadline));
        let snoozed = summary(&store, 1).await;
        assert_eq!(inbox(&snoozed), InboxState::Snoozed);
        // An acknowledged retry remains successful after the version changes.
        store
            .set_inbox(
                "snooze",
                1.into(),
                original.version,
                InboxAction::Snooze(deadline),
            )
            .await
            .unwrap();
        assert_eq!(summary(&store, 1).await, snoozed);
        assert!(matches!(
            store
                .set_inbox("stale", 1.into(), original.version, InboxAction::Settle)
                .await,
            Err(StoreError::PreconditionFailed)
        ));
        assert!(matches!(
            store
                .set_inbox("snooze", 1.into(), original.version, InboxAction::Settle)
                .await,
            Err(StoreError::IdempotencyConflict)
        ));

        store
            .send_message("send", 1.into(), &message(1))
            .await
            .unwrap();
        let busy = summary(&store, 1).await;
        assert_eq!(inbox(&busy), InboxState::Busy);
        assert!(busy.version > snoozed.version);
        assert_matches!(busy.kind, AgentKind::Root { until: None, .. });
        assert_eq!(store.next_snooze().await.unwrap(), None);
        assert!(matches!(
            store
                .set_inbox("busy", 1.into(), busy.version, InboxAction::Settle)
                .await,
            Err(StoreError::Conflict(_))
        ));
        store.expire_snoozes(deadline).await.unwrap();
        assert_eq!(summary(&store, 1).await, busy);
        store.consume_messages(1.into(), None, true).await.unwrap();
        store
            .append_model_response(1.into(), 0.into(), true, &response())
            .await
            .unwrap();
        let idle = summary(&store, 1).await;
        assert_eq!(inbox(&idle), InboxState::Pending);
        assert!(matches!(
            store
                .set_inbox("late-click", 1.into(), snoozed.version, InboxAction::Settle)
                .await,
            Err(StoreError::PreconditionFailed)
        ));

        store
            .set_inbox(
                "snooze-again",
                1.into(),
                idle.version,
                InboxAction::Snooze(deadline),
            )
            .await
            .unwrap();
        let before_expiry = store.collection_revision().await.unwrap();
        store.expire_snoozes(deadline - 1).await.unwrap();
        assert_eq!(store.collection_revision().await.unwrap(), before_expiry);
        store.expire_snoozes(deadline + 1000).await.unwrap();
        let expired = root_updates(&store, before_expiry).await;
        assert_eq!(inbox(&expired.agents[0]), InboxState::Pending);
        assert_eq!(expired.agents[0].since, deadline);
        assert_eq!(store.next_snooze().await.unwrap(), None);
    });
}

#[test]
fn settling_schedules_a_release_that_unsettling_cancels() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        store.create_agent("create", &agent(1), None).await.unwrap();
        let settled = settle(&store, "settle").await;
        let deadline = settled.since + 60_000;

        assert_eq!(
            releases(&store, deadline - 1).await,
            (vec![], Some(deadline))
        );
        assert_eq!(
            store.workspace_releases(u64::MAX, None).await.unwrap(),
            (vec![], None)
        );
        let (due, next) = releases(&store, deadline).await;
        assert_eq!(agents(&due), [AgentId::from(1)]);
        assert_eq!(next, None);

        let version = summary(&store, 1).await.version;
        store
            .set_inbox("restore", 1.into(), version, InboxAction::Pending)
            .await
            .unwrap();
        assert_eq!(releases(&store, u64::MAX).await, (vec![], None));
        assert_matches!(
            store.workspace_release_state(&due[0]).await,
            Ok(WorkspaceReleaseState::Cancelled)
        );
        let resettled = settle(&store, "settle-again").await;
        store.complete_workspace_release(&due[0]).await.unwrap();
        let (replaced, next) = releases(&store, resettled.since).await;
        assert_eq!(replaced, []);
        assert_eq!(next, Some(resettled.since + 60_000));

        store
            .set_inbox(
                "snooze",
                1.into(),
                resettled.version,
                InboxAction::Snooze(now() + 60_000),
            )
            .await
            .unwrap();
        assert_eq!(releases(&store, u64::MAX).await, (vec![], None));
        settle(&store, "settle-snoozed").await;
        store
            .send_message("send", 1.into(), &message(1))
            .await
            .unwrap();
        assert_eq!(releases(&store, u64::MAX).await, (vec![], None));
    });
}

#[test]
fn releases_wait_for_tool_calls_and_keep_agents_settled() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        store
            .create_agent("create", &agent(1), Some(&message(1)))
            .await
            .unwrap();
        store.consume_messages(1.into(), None, true).await.unwrap();
        let mut background = response();
        background.output.push(ModelOutput::ToolCall(ToolCall {
            id: "background".into(),
            tool: ToolKey::Tool("tool".into()),
            is_async: true,
            input: JsonObject::new(),
        }));
        store
            .append_model_response(1.into(), 0.into(), true, &background)
            .await
            .unwrap();
        settle(&store, "settle").await;
        let (due, _) = releases(&store, u64::MAX).await;
        assert_matches!(
            store.workspace_release_state(&due[0]).await,
            Ok(WorkspaceReleaseState::Busy)
        );

        store
            .append_tool_result(
                1.into(),
                &ToolResult {
                    call_id: "background".into(),
                    output: ToolOutput {
                        content: vec![],
                        structured_content: None,
                        is_error: false,
                    },
                },
            )
            .await
            .unwrap();
        assert_matches!(
            store.workspace_release_state(&due[0]).await,
            Ok(WorkspaceReleaseState::Cancelled)
        );
        let state = store.agent_state(1.into()).await.unwrap().unwrap();
        store
            .consume_messages(1.into(), state.latest_event, true)
            .await
            .unwrap();
        let state = store.agent_state(1.into()).await.unwrap().unwrap();
        store
            .append_model_response(1.into(), state.latest_event.unwrap(), true, &response())
            .await
            .unwrap();
        settle(&store, "settle-idle").await;
        let (due, _) = releases(&store, u64::MAX).await;
        assert_matches!(
            store.workspace_release_state(&due[0]).await,
            Ok(WorkspaceReleaseState::Ready)
        );
        store.complete_workspace_release(&due[0]).await.unwrap();
        store.complete_workspace_release(&due[0]).await.unwrap();
        assert_eq!(releases(&store, u64::MAX).await, (vec![], None));
        assert_eq!(inbox(&summary(&store, 1).await), InboxState::Settled);
    });
}

#[test]
fn pins_survive_activity_and_snoozes_but_not_settling() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        store
            .create_agent("create", &agent(1), Some(&message(1)))
            .await
            .unwrap();
        let busy = summary(&store, 1).await;
        assert_eq!(inbox(&busy), InboxState::Busy);
        assert_eq!(pinned_at(&busy), None);

        store
            .set_pinned("pin", 1.into(), busy.metadata_version, true)
            .await
            .unwrap();
        let pinned = summary(&store, 1).await;
        assert!(pinned_at(&pinned).is_some());
        assert!(pinned.metadata_version > busy.metadata_version);
        store
            .set_pinned("pin", 1.into(), busy.metadata_version, true)
            .await
            .unwrap();
        store
            .set_pinned("pin-again", 1.into(), pinned.metadata_version, true)
            .await
            .unwrap();
        assert_eq!(summary(&store, 1).await, pinned);

        store.consume_messages(1.into(), None, true).await.unwrap();
        store
            .append_model_response(1.into(), 0.into(), true, &response())
            .await
            .unwrap();
        let idle = summary(&store, 1).await;
        assert_eq!(inbox(&idle), InboxState::Pending);
        assert_eq!(pinned_at(&idle), pinned_at(&pinned));

        let deadline = now() + 60_000;
        store
            .set_inbox(
                "snooze",
                1.into(),
                idle.version,
                InboxAction::Snooze(deadline),
            )
            .await
            .unwrap();
        store.expire_snoozes(deadline).await.unwrap();
        let woken = summary(&store, 1).await;
        assert_eq!(inbox(&woken), InboxState::Pending);
        assert_eq!(pinned_at(&woken), pinned_at(&pinned));
        assert_eq!(woken.metadata_version, pinned.metadata_version);

        store
            .set_inbox("settle", 1.into(), woken.version, InboxAction::Settle)
            .await
            .unwrap();
        let settled = summary(&store, 1).await;
        let metadata = Queries::agent(&store, 1.into(), None).await.unwrap().value;
        assert_eq!(inbox(&settled), InboxState::Settled);
        assert_eq!(pinned_at(&settled), None);
        assert!(settled.metadata_version > woken.metadata_version);
        assert_matches!(
            metadata,
            QueryUpdate::Changed(metadata) if metadata.agent.extensions.is_empty()
        );

        let error = store
            .set_pinned("pin-settled", 1.into(), settled.metadata_version, true)
            .await
            .unwrap_err();
        assert_matches!(error, StoreError::Conflict(_));
        store
            .set_pinned("unpin", 1.into(), settled.metadata_version, false)
            .await
            .unwrap();
        assert_eq!(summary(&store, 1).await, settled);
    });
}

#[test]
fn children_are_scanned_by_parent_without_an_inbox() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        let parent = AgentParent {
            agent: 1.into(),
            call: "call".into(),
        };
        let mut child = agent(2);
        parent.clone().insert(&mut child.extensions).unwrap();
        store.create_agent("parent", &agent(1), None).await.unwrap();
        let before = store.collection_revision().await.unwrap();
        store.create_agent("child", &child, None).await.unwrap();

        let roots = store.agents(AgentsQuery::default()).await.unwrap();
        let children = store
            .agents(AgentsQuery {
                filter: AgentsFilter::Children(1.into(), None, ChildFilter::All),
                ..AgentsQuery::default()
            })
            .await
            .unwrap();
        let scope = AgentsScope::Children(1.into(), None);
        let update = store.agents_updates(scope, before).await.unwrap();
        let summary = children.agents[0].clone();
        let inbox = store
            .set_inbox("settle", 2.into(), summary.version, InboxAction::Settle)
            .await
            .unwrap_err();
        let pin = store
            .set_pinned("pin", 2.into(), summary.metadata_version, true)
            .await
            .unwrap_err();

        assert_eq!(roots.agents.len(), 1);
        assert_matches!(
            roots.agents[0].kind,
            AgentKind::Root {
                inbox: InboxState::Pending,
                ..
            }
        );
        assert_eq!(children.agents.len(), 1);
        assert_eq!(summary.id, 2.into());
        assert_eq!(
            summary.kind,
            AgentKind::Child {
                parent,
                state: ChildState::Idle,
            }
        );
        assert_eq!(
            summary.position.section,
            AgentSection::Child(ChildState::Idle)
        );
        assert_eq!(update.agents, children.agents);
        assert_matches!(inbox, StoreError::Conflict("child agents have no inbox"));
        assert_matches!(pin, StoreError::Conflict("child agents cannot be pinned"));
    });
}

#[test]
fn internal_and_preview_writes_do_not_republish_summaries() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        store.create_agent("create", &agent(1), None).await.unwrap();
        let idle = store.collection_revision().await.unwrap();
        store
            .send_message("send", 1.into(), &message(1))
            .await
            .unwrap();
        let busy = store.collection_revision().await.unwrap();
        assert!(busy > idle);
        store.consume_messages(1.into(), None, true).await.unwrap();
        assert_eq!(store.collection_revision().await.unwrap(), busy);
        store
            .publish_model_response_chunk(1.into(), 0.into(), 0, &ModelResponseChunk::TextStart(0))
            .await
            .unwrap();
        store
            .publish_model_response_chunk(
                1.into(),
                0.into(),
                1,
                &ModelResponseChunk::TextDelta(0, "token".into()),
            )
            .await
            .unwrap();
        store
            .publish_compaction_started(1.into(), 0.into())
            .await
            .unwrap();
        assert_eq!(store.collection_revision().await.unwrap(), busy);
        store
            .append_model_response(1.into(), 0.into(), false, &response())
            .await
            .unwrap();
        assert_eq!(store.collection_revision().await.unwrap(), busy);
        let (update, ()) = future::join(root_updates(&store, busy), async {
            store
                .append_model_response(1.into(), 1.into(), true, &response())
                .await
                .unwrap();
        })
        .await;
        assert_eq!(inbox(&update.agents[0]), InboxState::Pending);
    });
}

#[test]
fn collection_resume_and_deadlines_survive_reopening() {
    let path = std::env::temp_dir().join(format!("fleet-collection-{}.redb", std::process::id()));
    futures_executor::block_on(async {
        let cursor;
        let deadline = now() + 60_000;
        {
            let store = Store::open(&path).unwrap();
            store.create_agent("create", &agent(1), None).await.unwrap();
            cursor = store.collection_revision().await.unwrap();
            store
                .set_inbox("snooze", 1.into(), cursor, InboxAction::Snooze(deadline))
                .await
                .unwrap();
        }
        {
            let store = Store::open(&path).unwrap();
            assert_eq!(store.next_snooze().await.unwrap(), Some(deadline));
            assert_eq!(
                inbox(&root_updates(&store, cursor).await.agents[0]),
                InboxState::Snoozed
            );
            store.expire_snoozes(deadline).await.unwrap();
            settle(&store, "settle").await;
        }
        let store = Store::open(&path).unwrap();
        assert_eq!(
            inbox(&root_updates(&store, cursor).await.agents[0]),
            InboxState::Settled
        );
        assert_eq!(
            agents(&releases(&store, u64::MAX).await.0),
            [AgentId::from(1)]
        );
    });
    std::fs::remove_file(path).unwrap();
}

fn child(id: u128, parent: u128, call: &str) -> Agent {
    let mut child = agent(id);
    AgentParent {
        agent: parent.into(),
        call: call.into(),
    }
    .insert(&mut child.extensions)
    .expect("parent can be recorded");
    child
}

async fn create(store: &Store, agents: &[Agent]) {
    for agent in agents {
        let key = agent.id.to_string();
        store
            .create_agent(&key, agent, None)
            .await
            .expect("agent can be created");
    }
}

fn scope_query(scope: &AgentsScope) -> AgentsQuery {
    let filter = match scope.clone() {
        AgentsScope::Roots => AgentsFilter::Roots(InboxFilter::All),
        AgentsScope::Children(parent, call) => {
            AgentsFilter::Children(parent, call, ChildFilter::All)
        }
    };
    AgentsQuery {
        filter,
        ..AgentsQuery::default()
    }
}

#[test]
fn scoped_updates_resume_pages_of_the_same_scope() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        create(
            &store,
            &[
                agent(1),
                agent(9),
                child(2, 1, "a"),
                child(3, 1, "b"),
                child(4, 2, "a"),
            ],
        )
        .await;
        let scopes = [
            AgentsScope::Roots,
            AgentsScope::Children(1.into(), None),
            AgentsScope::Children(1.into(), Some("a".into())),
        ];
        let mut pages = Vec::new();
        for scope in &scopes {
            pages.push(store.agents(scope_query(scope)).await.unwrap());
        }

        create(
            &store,
            &[
                child(5, 1, "a"),
                agent(7),
                child(6, 1, "b"),
                child(8, 2, "a"),
            ],
        )
        .await;
        store
            .send_message("send", 9.into(), &message(1))
            .await
            .unwrap();
        for id in [2, 4] {
            let key = format!("title-{id}");
            store
                .set_title(&key, id.into(), 1.into(), Some("Title"))
                .await
                .unwrap();
        }

        let mut merged = Vec::new();
        let mut updated = Vec::new();
        for (scope, page) in scopes.iter().zip(pages) {
            let target = store.agents(scope_query(scope)).await.unwrap();
            let last = target
                .agents
                .iter()
                .map(|agent| agent.version)
                .max()
                .unwrap();
            let mut agents = page.agents;
            let mut ids = Vec::new();
            let mut after = page.revision;
            while after < last {
                let update = store.agents_updates(scope.clone(), after).await.unwrap();
                assert_eq!(update.removed, []);
                for summary in update.agents {
                    ids.push(summary.id);
                    agents.retain(|agent| agent.id != summary.id);
                    agents.push(summary);
                }
                after = update.revision;
            }
            agents.sort_by_key(|agent| agent.position);
            merged.push(agents == target.agents);
            updated.push(ids);
        }

        assert_eq!(merged, [true; 3]);
        assert_eq!(
            updated,
            [
                vec![7.into(), 9.into()],
                vec![5.into(), 6.into(), 2.into()],
                vec![5.into(), 2.into()],
            ]
        );
    });
}

#[test]
fn scoped_updates_report_deletions_in_the_scope_of_each_agent() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        create(
            &store,
            &[
                agent(1),
                agent(9),
                child(2, 1, "a"),
                child(3, 1, "b"),
                child(4, 2, "a"),
            ],
        )
        .await;
        let before = store.collection_revision().await.unwrap();
        store.delete_agent(1.into()).await.unwrap();

        let mut removed = Vec::new();
        for scope in [
            AgentsScope::Roots,
            AgentsScope::Children(1.into(), None),
            AgentsScope::Children(1.into(), Some("a".into())),
            AgentsScope::Children(2.into(), None),
        ] {
            let update = store.agents_updates(scope, before).await.unwrap();
            assert_eq!(update.agents, []);
            removed.push((update.revision, update.removed));
        }

        let revision = store.collection_revision().await.unwrap();
        assert_eq!(
            removed,
            [
                (revision, vec![1.into()]),
                (revision, vec![2.into(), 3.into()]),
                (revision, vec![2.into()]),
                (revision, vec![4.into()]),
            ]
        );
    });
}

/// Polls a call until it has read the store and waits for changes.
fn wait<T: core::fmt::Debug>(mut future: Pin<&mut impl Future<Output = T>>) {
    for _ in 0..10 {
        assert_matches!(future.as_mut().now_or_never(), None);
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Waits a bounded time for a call that is already notified.
fn ready<T>(mut future: Pin<&mut impl Future<Output = Result<T, StoreError>>>) -> T {
    for _ in 0..500 {
        if let Some(result) = future.as_mut().now_or_never() {
            return result.expect("updates can be read");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("updates were not returned");
}

#[test]
fn scoped_updates_skip_unrelated_changes_with_bounded_empty_groups() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        create(&store, &[agent(1), agent(2), child(3, 1, "a")]).await;
        let before = store.collection_revision().await.unwrap();
        let others = (10..610).map(|id| child(id, 2, "a")).collect::<Vec<_>>();
        create(&store, &others).await;
        create(&store, &[agent(4), child(5, 1, "a")]).await;

        let mut streams = Vec::new();
        for scope in [AgentsScope::Roots, AgentsScope::Children(1.into(), None)] {
            let mut groups = Vec::new();
            let mut after = before;
            while groups.len() < 3 {
                let update = store.agents_updates(scope.clone(), after).await.unwrap();
                let ids = update
                    .agents
                    .iter()
                    .map(|agent| agent.id)
                    .collect::<Vec<_>>();
                groups.push((update.revision.0 - before.0, ids, update.removed));
                after = update.revision;
            }
            let resumed = store.agents_updates(scope, before).await.unwrap();
            assert_eq!(resumed.revision.0 - before.0, groups[0].0);
            streams.push(groups);
        }

        assert_eq!(
            streams,
            [
                vec![
                    (256, vec![], vec![]),
                    (512, vec![], vec![]),
                    (601, vec![4.into()], vec![])
                ],
                vec![
                    (256, vec![], vec![]),
                    (512, vec![], vec![]),
                    (602, vec![5.into()], vec![])
                ],
            ]
        );
    });
}

#[test]
fn scoped_updates_count_changes_skipped_while_waiting() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        create(&store, &[agent(1), agent(2)]).await;
        let before = store.collection_revision().await.unwrap();
        let others = (10..265).map(|id| child(id, 2, "a")).collect::<Vec<_>>();
        create(&store, &others).await;
        let mut updates = pin!(store.agents_updates(AgentsScope::Children(1.into(), None), before));
        wait(updates.as_mut());
        store
            .set_title("title", 10.into(), 1.into(), Some("Title"))
            .await
            .unwrap();

        let update = ready(updates);
        assert_eq!(update.revision, store.collection_revision().await.unwrap());
        assert_eq!((update.agents, update.removed), (vec![], vec![]));
    });
}

#[test]
fn scoped_updates_report_deletions_after_many_unrelated_ones() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        let others = (10..310).map(|id| child(id, 1, "a"));
        let agents = [agent(1), child(2, 1, "a"), child(999, 2, "a")];
        create(
            &store,
            &agents.into_iter().chain(others).collect::<Vec<_>>(),
        )
        .await;
        let before = store.collection_revision().await.unwrap();
        store.delete_agent(1.into()).await.unwrap();

        let update = store
            .agents_updates(AgentsScope::Children(2.into(), None), before)
            .await
            .unwrap();
        assert_eq!(update.revision, store.collection_revision().await.unwrap());
        assert_eq!((update.agents, update.removed), (vec![], vec![999.into()]));
    });
}

#[test]
fn cancelled_scoped_updates_do_not_consume_changes() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        create(&store, &[agent(1), agent(2)]).await;
        let before = store.collection_revision().await.unwrap();
        let scope = AgentsScope::Children(1.into(), None);
        {
            let mut pending = pin!(store.agents_updates(scope.clone(), before));
            wait(pending.as_mut());
        }
        create(&store, &[child(3, 2, "a"), child(4, 1, "a")]).await;

        let update = store.agents_updates(scope, before).await.unwrap();
        assert_eq!(update.agents[0].id, 4.into());
    });
}
