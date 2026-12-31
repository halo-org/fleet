//! Tests for resumable store queries.

#![cfg(feature = "queries")]

use core::{assert_matches, pin::pin};
use fleet_core::{
    Agent, ClientStore as _, Compaction, Configured, ContentBlock, JsonObject, Message,
    MessageMode, MessageOrigin, ModelOutput, ModelProvenance, ModelResponse, ModelResponseChunk,
    ModelUsage, RuntimeStore as _, ToolCall, ToolKey, ToolOutput, ToolResult, TurnEnd, Wake,
};
use fleet_kit::{
    AgentActivity, AgentCollection as _, AgentUpdates, AgentsQuery, MessageRecord, Preview,
    Queries as _, QueryUpdate, StashRecord, ToolCallRecord, TurnStatus,
};
use fleet_store::{
    IndexedMessage, MessageAuthor, MessageIndex, MessageIndexQuery, MessagePageStart, MessageScope,
    StashChange, Store, StoreError,
};
use futures_util::{TryStreamExt as _, future};

fn agent() -> Agent {
    Agent {
        id: 1.into(),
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
        mode: MessageMode::Queue,
        content: vec![ContentBlock::Text("Hello".into())],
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
            provider_id: "provider".into(),
            model_id: "model".into(),
        },
        continuation_token: None,
    }
}

fn tool_call(id: &str, is_async: bool) -> ModelOutput {
    ModelOutput::ToolCall(ToolCall {
        id: id.into(),
        tool: ToolKey::Tool("shell".into()),
        is_async,
        input: JsonObject::new(),
    })
}

fn tool_result(id: &str) -> ToolResult {
    ToolResult {
        call_id: id.into(),
        output: ToolOutput {
            content: vec![],
            structured_content: None,
            is_error: true,
        },
    }
}

#[test]
fn wait_for_turn_end_ignores_pending_messages_and_async_tools() {
    let store = Store::memory().unwrap();
    let agent = agent();
    let message_a = message(1);
    let message_b = message(2);
    let response = response(vec![ModelOutput::ToolCall(ToolCall {
        id: "async".into(),
        tool: ToolKey::Tool("shell".into()),
        is_async: true,
        input: JsonObject::new(),
    })]);

    futures_executor::block_on(async {
        store
            .create_agent("create", &agent, Some(&message_a))
            .await
            .unwrap();
        store.consume_messages(agent.id, None, true).await.unwrap();
        store
            .send_message("send", agent.id, &message_b)
            .await
            .unwrap();
        let (turn_end, ()) = future::join(store.wait_for_turn_end(agent.id, message_a.id), async {
            store
                .append_model_response(agent.id, 0.into(), true, &response)
                .await
                .unwrap();
        })
        .await;
        let turn_end = turn_end.unwrap();
        assert_eq!(turn_end.cursor, 2.into());
        assert_eq!(turn_end.payload, TurnEnd::Completed);

        store
            .append_tool_result(
                agent.id,
                &ToolResult {
                    call_id: "async".into(),
                    output: ToolOutput {
                        content: vec![],
                        structured_content: None,
                        is_error: false,
                    },
                },
            )
            .await
            .unwrap();
        let repeated = store
            .wait_for_turn_end(agent.id, message_a.id)
            .await
            .unwrap();
        assert_eq!(repeated, turn_end);
        let pending = store.messages(agent.id, None).await.unwrap();
        assert_eq!(
            pending.value,
            vec![MessageRecord::Pending {
                position: 1,
                message: message_b
            }]
        );
    });
}

#[test]
fn preview_indexes_match_visible_response_blocks() {
    let store = Store::memory().unwrap();
    let agent = agent();
    let response = response(vec![
        ModelOutput::Opaque("private".into()),
        ModelOutput::Text("Done".into()),
    ]);

    futures_executor::block_on(async {
        store
            .create_agent("create", &agent, Some(&message(1)))
            .await
            .unwrap();
        store.consume_messages(agent.id, None, true).await.unwrap();
        let chunks = [
            ModelResponseChunk::TextStart(1),
            ModelResponseChunk::TextDelta(1, "Done".into()),
            ModelResponseChunk::ResponseEnd(response),
        ];
        for (sequence, chunk) in (0..).zip(&chunks) {
            store
                .publish_model_response_chunk(agent.id, 0.into(), sequence, chunk)
                .await
                .unwrap();
            let preview = pin!(store.previews(agent.id))
                .try_next()
                .await
                .unwrap()
                .unwrap();
            let text = if sequence == 0 { "" } else { "Done" };
            assert_eq!(
                preview,
                Some(Preview::Response {
                    input_cursor: 0.into(),
                    output: [(0, fleet_kit::PreviewContent::Text(text.into()))].into(),
                })
            );
        }
    });
}

#[test]
fn compaction_notifications_are_transient_and_superseded() {
    let store = Store::memory().unwrap();
    let agent = agent();
    let response = response(vec![]);
    let compaction = Compaction {
        last_event: 2.into(),
        input: vec![],
        pending_tool_calls: vec![],
        usage: response.usage,
    };

    futures_executor::block_on(async {
        store
            .create_agent("create", &agent, Some(&message(1)))
            .await
            .unwrap();
        store.consume_messages(agent.id, None, true).await.unwrap();
        store
            .append_model_response(agent.id, 0.into(), true, &response)
            .await
            .unwrap();
        let state = store.agent_state(agent.id).await.unwrap();
        let activity = store.activity(agent.id, None).await.unwrap();
        let mut previews = pin!(store.previews(agent.id));
        let preview = previews.try_next().await.unwrap().unwrap();
        assert_eq!(preview, None);

        store
            .publish_compaction_started(agent.id, 2.into())
            .await
            .unwrap();
        let preview = previews.try_next().await.unwrap().unwrap();
        assert_eq!(
            preview,
            Some(Preview::Compaction {
                input_cursor: 2.into()
            })
        );
        store
            .publish_compaction_started(agent.id, 2.into())
            .await
            .unwrap();
        let repeated = pin!(store.previews(agent.id))
            .try_next()
            .await
            .unwrap()
            .unwrap();
        assert_eq!(repeated, preview);
        let current_state = store.agent_state(agent.id).await.unwrap();
        let current_activity = store.activity(agent.id, None).await.unwrap();
        assert_eq!(current_state, state);
        assert_eq!(current_activity, activity);

        store
            .append_compaction(agent.id, 2.into(), &compaction)
            .await
            .unwrap();
        store
            .publish_compaction_started(agent.id, 2.into())
            .await
            .unwrap();
        let preview = previews.try_next().await.unwrap().unwrap();
        assert_eq!(preview, None);

        store
            .publish_compaction_started(agent.id, 3.into())
            .await
            .unwrap();
        let preview = previews.try_next().await.unwrap().unwrap();
        assert_eq!(
            preview,
            Some(Preview::Compaction {
                input_cursor: 3.into()
            })
        );
        store
            .interrupt_agent("interrupt", agent.id, true, None)
            .await
            .unwrap();
        store
            .publish_compaction_started(agent.id, 3.into())
            .await
            .unwrap();
        let preview = previews.try_next().await.unwrap().unwrap();
        assert_eq!(preview, None);
    });
}

#[test]
fn compaction_notifications_preserve_response_sequence_invalidation() {
    let store = Store::memory().unwrap();
    let agent = agent();
    let chunk = ModelResponseChunk::TextStart(0);

    futures_executor::block_on(async {
        store
            .create_agent("create", &agent, Some(&message(1)))
            .await
            .unwrap();
        store.consume_messages(agent.id, None, true).await.unwrap();
        store
            .publish_model_response_chunk(agent.id, 0.into(), 0, &chunk)
            .await
            .unwrap();
        let mut previews = pin!(store.previews(agent.id));
        let preview = previews.try_next().await.unwrap().unwrap().unwrap();
        assert_matches!(preview, Preview::Response { .. });

        for _ in 0..2 {
            store
                .publish_compaction_started(agent.id, 0.into())
                .await
                .unwrap();
            let preview = previews.try_next().await.unwrap().unwrap();
            assert_eq!(
                preview,
                Some(Preview::Compaction {
                    input_cursor: 0.into()
                })
            );
            store
                .publish_model_response_chunk(agent.id, 0.into(), 0, &chunk)
                .await
                .unwrap();
            let preview = previews.try_next().await.unwrap().unwrap();
            assert_eq!(preview, None);
        }
    });
}

#[test]
fn updates_resume_complete_revisions_after_reopening() {
    let path =
        std::env::temp_dir().join(format!("fleet-store-queries-{}.redb", std::process::id()));
    let agent = agent();
    let message_a = message(1);
    let message_b = message(2);

    futures_executor::block_on(async {
        {
            let store = Store::open(&path).unwrap();
            store
                .create_agent("create", &agent, Some(&message_a))
                .await
                .unwrap();
            store.consume_messages(agent.id, None, true).await.unwrap();
            store
                .append_model_response(agent.id, 0.into(), true, &response(vec![]))
                .await
                .unwrap();
        }

        let store = Store::open(&path).unwrap();
        let consumed = store.updates(agent.id, 1.into()).await.unwrap();
        assert_eq!(consumed.revision, 2.into());
        assert_eq!(
            consumed.messages,
            vec![MessageRecord::Consumed(message_a.id)]
        );
        assert_eq!(consumed.events.len(), 1);
        assert_eq!(consumed.activity, QueryUpdate::Unchanged);
        let completed = store.updates(agent.id, consumed.revision).await.unwrap();
        assert_eq!(completed.revision, 3.into());
        assert_eq!(completed.events.len(), 2);

        let (updates, ()) = future::join(store.updates(agent.id, completed.revision), async {
            store
                .send_message("send", agent.id, &message_b)
                .await
                .unwrap();
        })
        .await;
        let updates = updates.unwrap();
        assert_eq!(updates.revision, 4.into());
        assert_eq!(
            updates.messages,
            vec![MessageRecord::Pending {
                position: 1,
                message: message_b
            }]
        );
        let repeated = store.updates(agent.id, completed.revision).await.unwrap();
        assert_eq!(repeated, updates);
    });

    std::fs::remove_file(path).unwrap();
}

#[test]
fn tool_calls_report_only_detaches_that_unblock_calls() {
    let store = Store::memory().unwrap();
    let agent = agent();
    let calls = response(vec![tool_call("async", true), tool_call("sync", false)]);
    let detach = tool_result("sync").output;

    futures_executor::block_on(async {
        store
            .create_agent("create", &agent, Some(&message(1)))
            .await
            .unwrap();
        store.consume_messages(agent.id, None, true).await.unwrap();
        store
            .append_model_response(agent.id, 0.into(), false, &calls)
            .await
            .unwrap();
        let start = store.tool_calls(agent.id, None).await.unwrap().revision;
        store
            .detach_tool_call(agent.id, &"async".into(), &detach)
            .await
            .unwrap();
        let unchanged = store.tool_calls(agent.id, Some(start)).await.unwrap();
        store
            .detach_tool_call(agent.id, &"sync".into(), &detach)
            .await
            .unwrap();
        let changed = store.tool_calls(agent.id, Some(start)).await.unwrap();
        store
            .detach_tool_call(agent.id, &"sync".into(), &detach)
            .await
            .unwrap();
        let repeated = store.tool_calls(agent.id, None).await.unwrap();

        assert_eq!((unchanged.revision, unchanged.value), (start, vec![]));
        assert_eq!(
            changed.value,
            [ToolCallRecord::Pending {
                id: "sync".into(),
                tool: ToolKey::Tool("shell".into()),
                is_async: true,
                interrupt_pending: false,
                subagents: 0,
            }]
        );
        assert_eq!(repeated.revision, changed.revision);
    });
}

#[test]
fn updates_report_pending_interrupts() {
    let store = Store::memory().unwrap();
    let agent = agent();
    let pending = |id: &str, is_async, interrupt_pending| ToolCallRecord::Pending {
        id: id.into(),
        tool: ToolKey::Tool("shell".into()),
        is_async,
        interrupt_pending,
        subagents: 0,
    };
    let activity = |interrupt_pending, interrupt_includes_async_tool_calls| {
        QueryUpdate::Changed(AgentActivity {
            turn: TurnStatus::Active,
            interrupt_pending,
            interrupt_includes_async_tool_calls,
            ..AgentActivity::default()
        })
    };

    futures_executor::block_on(async {
        store
            .create_agent("create", &agent, Some(&message(1)))
            .await
            .unwrap();
        store.consume_messages(agent.id, None, true).await.unwrap();
        store
            .append_model_response(
                agent.id,
                0.into(),
                false,
                &response(vec![tool_call("async", true), tool_call("sync", false)]),
            )
            .await
            .unwrap();
        let changes = async |since| {
            let calls = store.tool_calls(agent.id, Some(since)).await.unwrap();
            let activity = store.activity(agent.id, Some(since)).await.unwrap();
            (calls.revision, calls.value, activity.value)
        };
        let start = store.tool_calls(agent.id, None).await.unwrap().revision;

        store
            .interrupt_tool_calls("call", agent.id, &["async".into()])
            .await
            .unwrap();
        let (revision, calls, update) = changes(start).await;
        assert_eq!(calls, [pending("async", true, true)]);
        assert_eq!(update, QueryUpdate::Unchanged);
        let calls = store.tool_calls(agent.id, None).await.unwrap().value;
        assert_eq!(
            calls,
            [pending("async", true, true), pending("sync", false, false)]
        );

        store
            .interrupt_tool_calls("call again", agent.id, &["async".into()])
            .await
            .unwrap();
        let (revision, calls, update) = changes(revision).await;
        assert_eq!(calls, []);
        assert_eq!(update, QueryUpdate::Unchanged);

        store
            .interrupt_agent("turn", agent.id, false, None)
            .await
            .unwrap();
        let (revision, calls, update) = changes(revision).await;
        assert_eq!(calls, []);
        assert_eq!(update, activity(true, false));

        store
            .interrupt_agent("everything", agent.id, true, None)
            .await
            .unwrap();
        let (revision, calls, update) = changes(revision).await;
        assert_eq!(calls, []);
        assert_eq!(update, activity(true, true));

        store
            .settle_interrupt(
                agent.id,
                Some(1.into()),
                &[tool_result("async"), tool_result("sync")],
            )
            .await
            .unwrap();
        let updates = store.updates(agent.id, revision).await.unwrap();
        assert_eq!(
            updates.activity,
            QueryUpdate::Changed(AgentActivity::default())
        );
        assert_eq!(
            updates.tool_calls,
            ["async", "sync"].map(|id| ToolCallRecord::Resolved {
                id: id.into(),
                subagents: 0,
            })
        );
        assert_eq!(updates.events.len(), 3);
        let superseded = store.updates(agent.id, start).await.unwrap();
        assert_eq!(superseded, updates);
    });
}

#[test]
fn stash_survives_restart_without_creating_work() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fleet.db");
    let agent = agent();
    let id = agent.id;
    let save = || StashChange::Save(9.into(), message(9).content);
    let edited = vec![ContentBlock::Text("Later".into())];

    futures_executor::block_on(async {
        let store = Store::open(&path).unwrap();
        store.create_agent("create", &agent, None).await.unwrap();
        let state = store.agent_state(id).await.unwrap();
        let agents = store.agents(AgentsQuery::default()).await.unwrap();
        let start = store.stash(id, None).await.unwrap().revision;
        let (update, saved) = future::join(
            store.updates(id, start),
            store.change_stash("save", id, save()),
        )
        .await;
        saved.unwrap();
        let update = update.unwrap();
        let first = store.stash(id, None).await.unwrap();
        assert_eq!(
            update,
            AgentUpdates {
                revision: first.revision,
                stash: first.value,
                ..AgentUpdates::default()
            }
        );
        store
            .change_stash("second", id, StashChange::Save(2.into(), vec![]))
            .await
            .unwrap();
        store
            .change_stash("edit", id, StashChange::Edit(9.into(), edited.clone()))
            .await
            .unwrap();
        let snapshot = store.stash(id, None).await.unwrap();
        assert_matches!(snapshot.value.as_slice(), [
            StashRecord::Stashed { position: newer, .. },
            StashRecord::Stashed { position, content, .. },
        ] if newer > position && content == &edited);
        drop(store);

        let store = Store::open(&path).unwrap();
        store.change_stash("save", id, save()).await.unwrap();
        assert_eq!(store.stash(id, Some(start)).await.unwrap(), snapshot);
        assert_eq!(store.stash(id, None).await.unwrap(), snapshot);
        assert_eq!(store.agents(AgentsQuery::default()).await.unwrap(), agents);
        assert_eq!(store.agent_state(id).await.unwrap(), state);
        let messages = store.messages(id, Some(start)).await.unwrap();
        assert_eq!(messages.value, []);
        assert_eq!(
            pin!(store.wakes()).try_next().await.unwrap(),
            Some(Wake::Idle)
        );
        assert!(!store.consume_messages(id, None, true).await.unwrap());
        let search = MessageIndexQuery::Search("Later".into());
        let result = store
            .message_index(id, MessageScope::All, search)
            .await
            .unwrap();
        assert_eq!(result.value, MessageIndex::Matches(vec![]));
        let error = store.wait_for_turn_end(id, 9.into()).await.unwrap_err();
        assert_matches!(error, StoreError::MessageNotFound);
        store.delete_agent(id).await.unwrap();
        store.change_stash("save", id, save()).await.unwrap();
        let error = store.stash(id, None).await.unwrap_err();
        assert_matches!(error, StoreError::AgentNotFound);
    });
}

#[test]
fn stash_transfers_require_fresh_ids_and_queued_client_messages() {
    let store = Store::memory().unwrap();
    let agent = agent();
    let id = agent.id;
    let stash = |source: u128, destination: u128| StashChange::FromQueue {
        source: source.into(),
        destination: destination.into(),
    };
    let send = |destination: u128| StashChange::Send {
        source: 4.into(),
        destination: destination.into(),
        mode: MessageMode::Queue,
    };
    let steer = Message {
        mode: MessageMode::Steer,
        ..message(2)
    };
    let tool = Message {
        origin: MessageOrigin::ToolCall("timer".into()),
        ..message(3)
    };

    futures_executor::block_on(async {
        store
            .create_agent("create", &agent, Some(&message(1)))
            .await
            .unwrap();
        store.send_message("steer", id, &steer).await.unwrap();
        store.send_message("tool", id, &tool).await.unwrap();
        let pending = store.messages(id, None).await.unwrap();
        for change in [stash(1, 1), stash(1, 3), stash(2, 4), stash(3, 4)] {
            let error = store.change_stash("stash", id, change).await.unwrap_err();
            assert_matches!(error, StoreError::Conflict(_));
        }
        assert_eq!(store.messages(id, None).await.unwrap(), pending);
        let snapshot = store.stash(id, None).await.unwrap();
        assert_eq!(snapshot.value, []);

        store.change_stash("stash", id, stash(1, 4)).await.unwrap();
        let saved = store.stash(id, None).await.unwrap();
        for destination in [1, 3, 4] {
            let error = store
                .change_stash("send", id, send(destination))
                .await
                .unwrap_err();
            assert_matches!(error, StoreError::Conflict(_));
        }
        assert_eq!(store.stash(id, None).await.unwrap(), saved);
        store.change_stash("send", id, send(5)).await.unwrap();
        store.change_stash("stash", id, stash(1, 4)).await.unwrap();
        store.change_stash("send", id, send(5)).await.unwrap();
        let error = store
            .send_message("reuse", id, &message(4))
            .await
            .unwrap_err();
        assert_matches!(error, StoreError::Conflict(_));
        let error = store
            .change_stash("reuse", id, stash(5, 4))
            .await
            .unwrap_err();
        assert_matches!(error, StoreError::Conflict(_));
        let pending = store.messages(id, None).await.unwrap();
        let messages = pending
            .value
            .into_iter()
            .map(|record| {
                let MessageRecord::Pending { message, .. } = record else {
                    panic!()
                };
                message
            })
            .collect::<Vec<_>>();
        assert_eq!(messages, [steer, message(5), tool]);
    });
}

#[test]
fn message_index_only_includes_client_text_as_consumed() {
    let store = Store::memory().unwrap();
    let agent = agent();
    let page = || MessageIndexQuery::Page {
        start: MessagePageStart::Latest,
        limit: 10.try_into().unwrap(),
        highlight: None,
    };
    let tool = Message {
        origin: MessageOrigin::ToolCall("timer".into()),
        mode: MessageMode::Steer,
        ..message(3)
    };

    futures_executor::block_on(async {
        store
            .create_agent("create", &agent, Some(&message(1)))
            .await
            .unwrap();
        store
            .send_message("send", agent.id, &message(2))
            .await
            .unwrap();
        store.send_message("tool", agent.id, &tool).await.unwrap();
        store
            .withdraw_message("withdraw", agent.id, 1.into())
            .await
            .unwrap();
        store
            .edit_message(
                "edit",
                agent.id,
                2.into(),
                &[ContentBlock::Text("Edited".into())],
            )
            .await
            .unwrap();
        store.consume_messages(agent.id, None, true).await.unwrap();
        let empty = store
            .message_index(agent.id, MessageScope::All, page())
            .await
            .unwrap();
        assert_eq!(
            empty.value,
            MessageIndex::Page {
                total: 0,
                messages: vec![]
            }
        );

        store
            .consume_messages(agent.id, Some(0.into()), true)
            .await
            .unwrap();
        let result = store
            .message_index(agent.id, MessageScope::All, page())
            .await
            .unwrap();
        assert_eq!(
            result.value,
            MessageIndex::Page {
                total: 1,
                messages: vec![IndexedMessage {
                    position: 1,
                    cursor: 1.into(),
                    author: MessageAuthor::User,
                    run: 0,
                    preview: "Edited".into()
                }],
            }
        );
    });
}

#[test]
fn message_index_search_keeps_one_revision_across_batches() {
    let store = Store::memory().unwrap();
    let agent = agent();
    let first = Message {
        content: vec![ContentBlock::Text("Hello".repeat(60_000))],
        ..message(1)
    };
    futures_executor::block_on(async {
        store
            .create_agent("create", &agent, Some(&first))
            .await
            .unwrap();
        store.consume_messages(agent.id, None, true).await.unwrap();
        store
            .send_message("second", agent.id, &message(2))
            .await
            .unwrap();
        store
            .consume_messages(agent.id, Some(0.into()), true)
            .await
            .unwrap();
        store
            .send_message("third", agent.id, &message(3))
            .await
            .unwrap();
        let revision = store.activity(agent.id, None).await.unwrap().revision;

        let query = MessageIndexQuery::Search("hello".into());
        let (result, appended) = future::join(
            store.message_index(agent.id, MessageScope::User, query),
            store.consume_messages(agent.id, Some(1.into()), true),
        )
        .await;
        assert!(appended.unwrap());
        let result = result.unwrap();
        assert_eq!(result.revision, revision);
        assert_eq!(result.value, MessageIndex::Matches(vec![1, 2]));
    });
}

#[test]
fn changed_messages_are_reported_in_queue_order() {
    let store = Store::memory().unwrap();
    let agent = agent();
    let from_call = Message {
        origin: MessageOrigin::ToolCall("timer".into()),
        ..message(3)
    };
    let edited = Message {
        content: vec![ContentBlock::Text("Edited".into())],
        ..message(1)
    };
    let pending = |position, message| MessageRecord::Pending { position, message };

    futures_executor::block_on(async {
        store
            .create_agent("create", &agent, Some(&message(1)))
            .await
            .unwrap();
        store
            .send_message("send 2", agent.id, &message(2))
            .await
            .unwrap();
        store
            .send_message("send 3", agent.id, &from_call)
            .await
            .unwrap();
        let sent = store.messages(agent.id, None).await.unwrap().revision;
        store
            .send_message("send 4", agent.id, &message(4))
            .await
            .unwrap();
        let updates = store.updates(agent.id, sent).await.unwrap();
        assert_eq!(
            updates.messages,
            [pending(2, message(4)), pending(3, from_call.clone())]
        );

        store
            .edit_message("edit", agent.id, 1.into(), &edited.content)
            .await
            .unwrap();
        store
            .withdraw_message("withdraw", agent.id, 2.into())
            .await
            .unwrap();
        let withdrawn = store.messages(agent.id, None).await.unwrap().revision;
        store
            .move_message("move", agent.id, 3.into(), Some(1.into()))
            .await
            .unwrap();
        let updates = store.updates(agent.id, withdrawn).await.unwrap();
        assert_eq!(
            updates.messages,
            [pending(0, from_call.clone()), pending(1, edited.clone())]
        );
        let changed = store.messages(agent.id, Some(updates.revision)).await;
        assert_eq!(changed.unwrap().value, []);
        let changed = store.messages(agent.id, Some(sent)).await.unwrap();
        assert_eq!(
            changed.value,
            [
                pending(0, from_call.clone()),
                MessageRecord::Deleted(2.into()),
                pending(1, edited.clone()),
                pending(2, message(4)),
            ]
        );
        let queue = store.messages(agent.id, None).await.unwrap();
        assert_eq!(
            queue.value,
            [
                pending(0, from_call),
                pending(1, edited),
                pending(2, message(4))
            ]
        );
    });
}
