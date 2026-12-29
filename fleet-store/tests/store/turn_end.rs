#![expect(clippy::unused_async_trait_impl, reason = "synchronous fake providers")]

use super::{agent, message, response, tool_call, tool_result};
use core::{assert_matches, convert::Infallible, pin::pin};
use fleet_core::{
    AgentId, ClientStore as _, Configured, ErrorHandler, EventPayload, IdleHandler, JsonObject,
    MessageMode, MessageOrigin, Model, ModelCompactionResponse, ModelContext, ModelContinuation,
    ModelInput, ModelName, ModelOutput, ModelResponseChunk, Models, Role, RoleName, RoleTool,
    Roles, RuntimeStore as _, Tool, ToolCall, ToolContext, ToolEvent, ToolName, ToolOutput,
    Toolkit, ToolkitName, Tools, TurnEnd,
};
use fleet_store::{Store, StoreError};
use futures_channel::oneshot;
use futures_util::{FutureExt as _, TryStreamExt as _};
use futures_util::{Stream, future, stream};
use std::sync::Mutex;

async fn start_calls(store: &Store, calls: &[(&str, bool)]) -> AgentId {
    let agent = agent();
    let id = agent.id;
    let output = calls
        .iter()
        .map(|(name, background)| ModelOutput::ToolCall(tool_call(name, *background)))
        .collect();
    store
        .create_agent("create", &agent, Some(&message(0, MessageMode::Queue)))
        .await
        .expect("agent created");
    store
        .consume_messages(id, None, true)
        .await
        .expect("input consumed");
    store
        .append_model_response(id, 0.into(), false, &response(output))
        .await
        .expect("calls appended");
    id
}

async fn call_events(store: &Store, id: AgentId) -> Vec<EventPayload> {
    let latest = store
        .agent_state(id)
        .await
        .expect("state loaded")
        .expect("agent exists")
        .latest_event
        .expect("turn started");
    let mut tail = store
        .events(id, latest, Some(1.into()))
        .map_ok(|event| event.payload)
        .try_collect::<Vec<_>>()
        .await
        .expect("events loaded");
    tail.reverse();
    tail
}

#[test]
fn tool_end_survives_reopen_and_rejects_late_results() {
    futures_executor::block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("turn.redb");
        let store = Store::open(&path).unwrap();
        let id = start_calls(&store, &[("a", false)]).await;
        let result = tool_result("a");
        store
            .tool_call_access(id, "a".into())
            .request_turn_end("first")
            .await
            .unwrap();
        drop(store.append_tool_result(id, &result).now_or_never());
        drop(store);

        let store = Store::open(&path).unwrap();
        let duplicate = store.append_tool_result(id, &result).await.unwrap_err();
        assert_matches!(duplicate, StoreError::Conflict(_));
        let stale = store
            .append_model_response(id, 2.into(), true, &response(vec![]))
            .await
            .unwrap_err();
        assert_matches!(stale, StoreError::Conflict(_));
        let tail = call_events(&store, id).await;
        assert_eq!(
            tail,
            [
                EventPayload::ToolResult(result),
                EventPayload::TurnEnd(TurnEnd::ToolRequested)
            ]
        );
        #[cfg(feature = "notifications")]
        assert_eq!(store.next_notification().await.unwrap(), None);
    });
}

#[test]
fn tool_end_depends_on_commit_order_only_for_background_work() {
    use EventPayload::{ToolResult, TurnEnd as End};

    futures_executor::block_on(async {
        for background in [false, true] {
            for order in [["a", "b"], ["b", "a"]] {
                let store = Store::memory().unwrap();
                let id = start_calls(&store, &[("a", false), ("b", background)]).await;
                store
                    .tool_call_access(id, "a".into())
                    .request_turn_end("first")
                    .await
                    .unwrap();
                let sibling = store.tool_call_access(id, "b".into());
                sibling.request_turn_end("first").await.unwrap();
                for name in order {
                    store
                        .append_tool_result(id, &tool_result(name))
                        .await
                        .unwrap();
                }
                let tail = call_events(&store, id).await;
                if background && order.first() == Some(&"a") {
                    assert_matches!(
                        tail.as_slice(),
                        [ToolResult(_), End(TurnEnd::ToolRequested), ToolResult(_)]
                    );
                } else {
                    assert_matches!(tail.as_slice(), [ToolResult(_), ToolResult(_)]);
                }
            }
        }
    });
}

#[test]
fn errors_and_detaches_veto_pending_requests() {
    futures_executor::block_on(async {
        for detach in [false, true] {
            let store = Store::memory().unwrap();
            let id = start_calls(&store, &[("a", false)]).await;
            let mut result = tool_result("a");
            store
                .tool_call_access(id, "a".into())
                .request_turn_end("end")
                .await
                .unwrap();
            if detach {
                store
                    .detach_tool_call(id, &result.call_id, &result.output)
                    .await
                    .unwrap();
            } else {
                result.output.is_error = true;
            }
            store.append_tool_result(id, &result).await.unwrap();
            assert_eq!(
                call_events(&store, id).await.last(),
                Some(&EventPayload::ToolResult(result))
            );
        }
    });
}

#[test]
fn requests_share_neither_keys_nor_authority_across_drivers() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        let id = start_calls(&store, &[("a", false), ("b", true)]).await;
        let a = store.tool_call_access(id, "a".into());
        let b = store.tool_call_access(id, "b".into());
        let before = store.agent_state(id).await.unwrap();
        let first = a.request_turn_end("first").await.unwrap();
        let foreign = b.request_turn_end("first").await.unwrap();
        let error = a.withdraw_turn_end(&foreign).await.unwrap_err();
        assert_matches!(error, StoreError::Conflict(_));
        a.withdraw_turn_end(&first).await.unwrap();
        let second = a.request_turn_end("second").await.unwrap();
        assert_ne!(first, second);
        assert_eq!(store.agent_state(id).await.unwrap(), before);

        let result = tool_result("a");
        store
            .suspend_tool_call(id, &result.call_id, Some(0.into()))
            .await
            .unwrap();
        store.prepare_tool_call(id, &result.call_id).await.unwrap();
        let replay = a.request_turn_end("first").await.unwrap();
        assert_eq!(first, replay);
        a.withdraw_turn_end(&second).await.unwrap();
        store.append_tool_result(id, &result).await.unwrap();
        assert_eq!(
            call_events(&store, id).await,
            [EventPayload::ToolResult(result)]
        );
        let error = a.request_turn_end("first").await.unwrap_err();
        assert_matches!(error, StoreError::ScopeClosed);
    });
}

#[cfg(feature = "tool-access")]
#[test]
fn changing_the_path_does_not_grant_another_attempts_turn_access() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        let id = start_calls(&store, &[("a", false)]).await;
        let root = store.tool_access_scope(id, "a".into());
        let tool = tool_call("a", false).tool;
        let input = JsonObject::new();
        root.start("leaf", &tool, &input, 4096).await.unwrap();
        let path = vec![(0, "leaf".into())];
        let leaf = root.clone().nested(path.clone());
        let token = root.tool_calls().request_turn_end("end").await.unwrap();
        for access in [
            root.tool_calls(),
            leaf.tool_calls(),
            store.tool_call_access(id, "a".into()),
        ] {
            let unbound = access.nested(path.clone());
            let request = unbound.request_turn_end("end").await.unwrap_err();
            let withdraw = unbound.withdraw_turn_end(&token).await.unwrap_err();
            assert_matches!(request, StoreError::ScopeClosed);
            assert_matches!(withdraw, StoreError::ScopeClosed);
        }
    });
}

#[cfg(feature = "tool-access")]
#[test]
fn only_the_winning_attempt_commits_local_edits() {
    futures_executor::block_on(async {
        for withdraw in [false, true] {
            let store = Store::memory().unwrap();
            let id = start_calls(&store, &[("a", false)]).await;
            let root = store.tool_access_scope(id, "a".into());
            let tool = tool_call("a", false).tool;
            let input = JsonObject::new();
            let result = tool_result("a");
            root.start("leaf", &tool, &input, 4096).await.unwrap();
            let attempt = || root.clone().nested(vec![(0, "leaf".into())]);
            let loser = attempt();
            let edits = loser.tool_calls();
            if withdraw {
                let token = root.tool_calls().request_turn_end("request").await.unwrap();
                edits.withdraw_turn_end(&token).await.unwrap();
            } else {
                edits.request_turn_end("request").await.unwrap();
            }
            attempt()
                .finish(&tool, &input, &result.output)
                .await
                .unwrap();
            loser.finish(&tool, &input, &result.output).await.unwrap();
            let error = edits.request_turn_end("late").await.unwrap_err();
            assert_matches!(error, StoreError::ScopeClosed);
            store.append_tool_result(id, &result).await.unwrap();
            assert_eq!(
                call_events(&store, id).await.len(),
                if withdraw { 2 } else { 1 }
            );
        }
    });
}

#[cfg(feature = "tool-access")]
#[test]
fn checkpoints_keep_edits_across_restart_and_forgotten_child_keys() {
    futures_executor::block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("turn.redb");
        let tool = tool_call("a", false).tool;
        let input = JsonObject::new();
        let result = tool_result("a");
        let (id, first) = {
            let store = Store::open(&path).unwrap();
            let id = start_calls(&store, &[("a", false)]).await;
            let root = store.tool_access_scope(id, "a".into());
            root.start("leaf", &tool, &input, 4096).await.unwrap();
            let leaf = root.nested(vec![(0, "leaf".into())]);
            let first = leaf.tool_calls().request_turn_end("end").await.unwrap();
            leaf.checkpoint(b"saved", &[], 4096).await.unwrap();
            (id, first)
        };
        let store = Store::open(&path).unwrap();
        let root = store.tool_access_scope(id, "a".into());
        root.complete("leaf", 0, &tool, &input, &result.output)
            .await
            .unwrap();
        root.checkpoint(b"saved", &["leaf".into()], 4096)
            .await
            .unwrap();
        let (_, generation) = root.start("leaf", &tool, &input, 4096).await.unwrap();
        let leaf = root.clone().nested(vec![(generation, "leaf".into())]);
        let second = leaf.tool_calls().request_turn_end("end").await.unwrap();
        assert_ne!(first, second);
        root.tool_calls().withdraw_turn_end(&second).await.unwrap();
        leaf.finish(&tool, &input, &result.output).await.unwrap();
        store.append_tool_result(id, &result).await.unwrap();
        assert_eq!(
            call_events(&store, id).await,
            [
                EventPayload::ToolResult(result),
                EventPayload::TurnEnd(TurnEnd::ToolRequested)
            ]
        );
    });
}

struct Driver<'a> {
    store: &'a Store,
    stop: Mutex<Option<oneshot::Sender<()>>>,
    action: &'static str,
}

impl Driver<'_> {
    async fn run(&self) {
        fleet_core::run(self, self, self.store, self, self, self).await;
    }
}

impl IdleHandler for Driver<'_> {
    async fn on_idle(&self) {}
}

impl ErrorHandler for Driver<'_> {
    fn handle_error<E: core::error::Error>(&self, error: E) -> impl Future<Output = ()> + Send {
        let message = error.to_string();
        async move { panic!("{message}") }
    }

    fn handle_error_with_backoff<E: core::error::Error>(
        &self,
        error: E,
        _: u32,
    ) -> impl Future<Output = ()> + Send {
        self.handle_error(error)
    }
}

impl Roles for Driver<'_> {
    type Error = Infallible;

    async fn get(&self, name: &RoleName) -> Result<Option<Role>, Self::Error> {
        let tool = RoleTool {
            tool: Configured {
                name: "shell".into(),
                config: JsonObject::new(),
            },
            is_hidden: false,
        };
        Ok(Some(Role {
            name: name.clone(),
            parameters: std::collections::BTreeMap::new(),
            model: Configured {
                name: "test".into(),
                config: JsonObject::new(),
            },
            tools: [("shell".into(), tool)].into(),
            toolkits: std::collections::BTreeMap::new(),
            system_prompt: String::new(),
            compaction: None,
            extensions: JsonObject::new(),
        }))
    }
}

impl Models for Driver<'_> {
    type Error = Infallible;

    async fn get(&self, name: &ModelName) -> Result<Option<Model>, Self::Error> {
        Ok(Some(Model {
            name: name.clone(),
            context_window: 1024,
            compaction_threshold: None,
            extensions: JsonObject::new(),
        }))
    }

    fn generate(
        &self,
        _: &ModelContext,
        _: Option<&ModelContinuation>,
        input: &[ModelInput],
    ) -> impl Stream<Item = Result<ModelResponseChunk, Self::Error>> + Send {
        let chunk = if matches!(input, [ModelInput::User(..)]) && self.action == "yield" {
            ModelResponseChunk::Yield(response(vec![ModelOutput::ToolCall(tool_call("a", false))]))
        } else {
            ModelResponseChunk::ResponseEnd(response(vec![ModelOutput::Text("follow-up".into())]))
        };
        stream::iter([Ok(chunk)])
    }

    async fn compact(
        &self,
        _: &ModelContext,
        _: Option<&ModelContinuation>,
        _: &[ModelInput],
        _: Option<&str>,
    ) -> Result<ModelCompactionResponse, Self::Error> {
        unreachable!()
    }
}

impl Tools for Driver<'_> {
    type Error = Infallible;

    async fn load(
        &self,
        _: &[ToolName],
        _: &[ToolkitName],
    ) -> Result<(Vec<Tool>, Vec<Toolkit>), Self::Error> {
        Ok((
            vec![Tool {
                name: "shell".into(),
                description: None,
                is_async: false,
                input_schema: JsonObject::new(),
                output_schema: None,
                extensions: JsonObject::new(),
            }],
            vec![],
        ))
    }

    fn execute(
        &self,
        context: &ToolContext,
        is_retry: bool,
        _: &JsonObject,
    ) -> impl Stream<Item = Result<ToolEvent, Self::Error>> + Send {
        let access = self
            .store
            .tool_call_access(context.agent_id, context.call_id.clone());
        stream::once(async move {
            let id = access.request_turn_end("end").await.expect("call is open");
            if !is_retry {
                if self.action == "revoke" {
                    access.withdraw_turn_end(&id).await.expect("call is open");
                }
                let stop = self.stop.lock().expect("never poisoned").take();
                if let Some(stop) = stop {
                    stop.send(()).expect("receiver waiting");
                    future::pending::<()>().await;
                }
            }
            Ok(ToolEvent::Output(tool_result("a").output))
        })
    }

    async fn interrupt(&self, _: &ToolContext, _: &JsonObject) -> Result<ToolOutput, Self::Error> {
        Ok(tool_result("a").output)
    }

    async fn unknown_tool_output(
        &self,
        _: AgentId,
        _: &ToolCall,
    ) -> Result<ToolOutput, Self::Error> {
        unreachable!()
    }
}

#[test]
fn runtime_replays_after_restart_without_resurrecting_withdrawals() {
    use EventPayload::{ModelResponse, ToolResult, TurnEnd as End};
    futures_executor::block_on(async {
        for action in ["request", "revoke", "interrupt", "interrupt call"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("turn.redb");
            let id = {
                let store = Store::open(&path).unwrap();
                let id = start_calls(&store, &[("a", false)]).await;
                let (stop, stopped) = oneshot::channel();
                let driver = Driver {
                    store: &store,
                    action,
                    stop: Mutex::new(Some(stop)),
                };
                let run = pin!(driver.run());
                assert!(matches!(
                    future::select(stopped, run).await,
                    future::Either::Left((Ok(()), _))
                ));
                assert_eq!(call_events(&store, id).await, []);
                id
            };
            let store = Store::open(&path).unwrap();
            match action {
                "interrupt" => store
                    .interrupt_agent("stop", id, false, None)
                    .await
                    .unwrap(),
                "interrupt call" => store
                    .interrupt_tool_calls("stop", id, &["a".into()])
                    .await
                    .unwrap(),
                _ => {}
            }
            Driver {
                store: &store,
                action,
                stop: Mutex::new(None),
            }
            .run()
            .await;
            let tail = call_events(&store, id).await;
            match action {
                "request" => assert_matches!(
                    tail.as_slice(),
                    [ToolResult(_), End(TurnEnd::ToolRequested)]
                ),
                "interrupt" => {
                    assert_matches!(tail.as_slice(), [ToolResult(_), End(TurnEnd::Interrupted)]);
                }
                _ => assert_matches!(
                    tail.as_slice(),
                    [ToolResult(_), ModelResponse(_), End(TurnEnd::Completed)]
                ),
            }
            let state = store.agent_state(id).await.unwrap().unwrap();
            assert_eq!(state.parked_at, state.latest_event);
        }
    });
}

#[test]
fn runtime_honors_a_request_after_yield_but_not_over_new_input() {
    use EventPayload::{Input, ModelResponse, ToolResult, TurnEnd as End};
    futures_executor::block_on(async {
        for action in ["yield", "queue", "steer", "self queue", "self steer"] {
            let store = Store::memory().unwrap();
            let id = agent().id;
            if action == "yield" {
                store
                    .create_agent("create", &agent(), Some(&message(0, MessageMode::Queue)))
                    .await
                    .unwrap();
            } else {
                start_calls(&store, &[("a", false)]).await;
                let mut input = message(
                    1,
                    if action.ends_with("steer") {
                        MessageMode::Steer
                    } else {
                        MessageMode::Queue
                    },
                );
                if action.starts_with("self") {
                    input.origin = MessageOrigin::ToolCall("a".into());
                }
                store.send_message("send", id, &input).await.unwrap();
            }
            Driver {
                store: &store,
                action,
                stop: Mutex::new(None),
            }
            .run()
            .await;
            let tail = call_events(&store, id).await;
            match action {
                "yield" => assert_matches!(
                    tail.as_slice(),
                    [ToolResult(_), End(TurnEnd::ToolRequested)]
                ),
                "queue" => assert_matches!(
                    tail.as_slice(),
                    [
                        ToolResult(_),
                        End(TurnEnd::ToolRequested),
                        Input(..),
                        ModelResponse(_),
                        End(TurnEnd::Completed)
                    ]
                ),
                "steer" => assert_matches!(
                    tail.as_slice(),
                    [
                        ToolResult(_),
                        Input(..),
                        ModelResponse(_),
                        End(TurnEnd::Completed)
                    ]
                ),
                _ => assert_matches!(
                    tail.as_slice(),
                    [
                        Input(..),
                        ToolResult(_),
                        ModelResponse(_),
                        End(TurnEnd::Completed)
                    ]
                ),
            }
        }
    });
}
