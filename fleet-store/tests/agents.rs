//! Collection scans, lifecycle transitions, and resumption across raced reads.

#![cfg(feature = "queries")]

use core::{assert_matches, num::NonZeroUsize};
use fleet_core::{
    Agent, AgentId, ClientStore as _, Configured, ContentBlock, JsonObject, Message, MessageMode,
    ModelOutput, ModelProvenance, ModelResponse, ModelResponseChunk, ModelUsage, RuntimeStore as _,
    ToolCall, ToolKey, ToolOutput, ToolResult,
};
use fleet_kit::{
    AgentCollection as _, AgentKind, AgentParent, AgentSection, AgentSummary, AgentsFilter,
    AgentsQuery, ChildFilter, ChildState, CollectionRevision, EventDirection, Extension as _,
    InboxAction, InboxFilter, InboxState, Queries, QueryUpdate,
};
use fleet_store::{Store, StoreError, WorkspaceRelease, WorkspaceReleaseState};
use futures_util::future;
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
        let update = store
            .agents_updates(unsettled.revision.min(settled.revision))
            .await
            .unwrap();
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
        let catchup = store.agents_updates(update.revision).await.unwrap();
        assert_eq!(catchup.agents, later.agents);
        assert_eq!(catchup.revision, later.revision);
        assert_eq!(inbox(&catchup.agents[0]), InboxState::Settled);
        assert_eq!(
            store.agents_updates(update.revision).await.unwrap(),
            catchup
        );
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

            let update = store.agents_updates(settled.version).await.unwrap();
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
        let expired = store.agents_updates(before_expiry).await.unwrap();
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
        let update = store.agents_updates(before).await.unwrap();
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
        let (update, ()) = future::join(store.agents_updates(busy), async {
            store
                .append_model_response(1.into(), 1.into(), true, &response())
                .await
                .unwrap();
        })
        .await;
        assert_eq!(inbox(&update.unwrap().agents[0]), InboxState::Pending);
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
                inbox(&store.agents_updates(cursor).await.unwrap().agents[0]),
                InboxState::Snoozed
            );
            store.expire_snoozes(deadline).await.unwrap();
            settle(&store, "settle").await;
        }
        let store = Store::open(&path).unwrap();
        assert_eq!(
            inbox(&store.agents_updates(cursor).await.unwrap().agents[0]),
            InboxState::Settled
        );
        assert_eq!(
            agents(&releases(&store, u64::MAX).await.0),
            [AgentId::from(1)]
        );
    });
    std::fs::remove_file(path).unwrap();
}
