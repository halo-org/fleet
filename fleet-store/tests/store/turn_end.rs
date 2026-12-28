#![allow(clippy::unused_async_trait_impl, reason = "synchronous fake providers")]

use super::{agent, call_events, message, response, start_calls, tool_call, tool_result};
use core::{assert_matches, convert::Infallible, pin::pin};
use fleet_core::{
    AgentId, ClientStore as _, Configured, ErrorHandler, EventPayload, IdleHandler, JsonObject,
    MessageMode, MessageOrigin, Model, ModelCompactionResponse, ModelContext, ModelContinuation,
    ModelInput, ModelName, ModelOutput, ModelResponseChunk, Models, Role, RoleName, RoleTool,
    Roles, RuntimeStore as _, Tool, ToolCall, ToolContext, ToolEvent, ToolName, ToolOutput,
    Toolkit, ToolkitName, Tools, TurnEnd,
};
use fleet_store::{
    Store, StoreError,
    TurnEndIntent::{Requested, Withdrawn},
};
use futures_channel::oneshot;
use futures_util::{Stream, future, stream};
use std::sync::{Barrier, Mutex};

#[test]
fn independent_intents_survive_suspension_and_lost_replies() {
    futures_executor::block_on(async {
        use futures_util::FutureExt as _;
        let store = Store::memory().unwrap();
        let id = start_calls(&store, &[("a", false)]).await;
        let access = store.turn_end_access(id, "a".into());
        let result = tool_result("a");
        let before = store.agent_state(id).await.unwrap();
        access.withdraw(1).await.unwrap();
        assert_eq!(access.request(1).await.unwrap(), Withdrawn);
        drop(access.request(2).now_or_never());
        drop(access.withdraw(2).now_or_never());
        assert_eq!(access.request(2).await.unwrap(), Withdrawn);
        access.request(u128::MAX).await.unwrap();
        assert_eq!(store.agent_state(id).await.unwrap(), before);
        store
            .suspend_tool_call(id, &result.call_id, Some(0.into()))
            .await
            .unwrap();
        assert!(!store.prepare_tool_call(id, &result.call_id).await.unwrap());
        access.withdraw(2).await.unwrap();
        store.append_tool_result(id, &result).await.unwrap();
        assert_eq!(
            call_events(&store, id).await,
            [
                EventPayload::ToolResult(result),
                EventPayload::TurnEnd(TurnEnd::ToolRequested)
            ]
        );
        assert_matches!(
            access.withdraw(u128::MAX).await.unwrap_err(),
            StoreError::ScopeClosed
        );
        assert_matches!(
            access.request(3).await.unwrap_err(),
            StoreError::ScopeClosed
        );
    });
}

#[test]
fn same_id_is_independent_across_calls_and_agents() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        let id = start_calls(&store, &[("a", false), ("ab", false)]).await;
        let other = fleet_core::Agent {
            id: 2.into(),
            ..agent()
        };
        store
            .create_agent("other", &other, Some(&message(0, MessageMode::Queue)))
            .await
            .unwrap();
        store.consume_messages(other.id, None, true).await.unwrap();
        store
            .append_model_response(
                other.id,
                0.into(),
                false,
                &response(vec![ModelOutput::ToolCall(tool_call("a", false))]),
            )
            .await
            .unwrap();
        let first = store.turn_end_access(id, "a".into());
        let second = store.turn_end_access(id, "ab".into());
        let third = store.turn_end_access(other.id, "a".into());
        first.request(1).await.unwrap();
        first.withdraw(1).await.unwrap();
        assert_eq!(second.request(1).await.unwrap(), Requested);
        assert_eq!(third.request(1).await.unwrap(), Requested);
        assert_eq!(first.request(1).await.unwrap(), Withdrawn);
        store.delete_agent(id).await.unwrap();
        assert_matches!(
            second.withdraw(1).await.unwrap_err(),
            StoreError::ScopeClosed
        );
        store
            .append_tool_result(other.id, &tool_result("a"))
            .await
            .unwrap();
        assert_matches!(
            call_events(&store, other.id).await.last(),
            Some(EventPayload::TurnEnd(TurnEnd::ToolRequested))
        );
    });
}

#[test]
fn request_withdraw_and_resolution_race_at_the_store() {
    use futures_executor::block_on;
    for _ in 0..32 {
        let store = Store::memory().unwrap();
        let id = block_on(start_calls(&store, &[("a", false)]));
        let access = store.turn_end_access(id, "a".into());
        let start = Barrier::new(3);
        let (request, withdraw) = std::thread::scope(|scope| {
            let request = scope.spawn(|| {
                start.wait();
                block_on(access.request(1))
            });
            let withdraw = scope.spawn(|| {
                start.wait();
                block_on(access.withdraw(1))
            });
            start.wait();
            block_on(store.append_tool_result(id, &tool_result("a"))).unwrap();
            (request.join().unwrap(), withdraw.join().unwrap())
        });
        let tail = block_on(call_events(&store, id));
        match (request, withdraw) {
            (Ok(Requested), Err(StoreError::ScopeClosed)) => assert_matches!(
                tail.as_slice(),
                [
                    EventPayload::ToolResult(_),
                    EventPayload::TurnEnd(TurnEnd::ToolRequested)
                ]
            ),
            (Ok(_) | Err(StoreError::ScopeClosed), Ok(()))
            | (Err(StoreError::ScopeClosed), Err(StoreError::ScopeClosed)) => {
                assert_matches!(tail.as_slice(), [EventPayload::ToolResult(_)]);
            }
            unexpected => panic!("not serializable: {unexpected:?}"),
        }
    }
}

#[test]
fn receipts_are_bounded_and_removed_from_live_records() {
    use redb::{ReadableDatabase as _, ReadableTable as _};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("size.redb");
    let sizes = || {
        let db = redb::Database::open(&path).unwrap();
        let tx = db.begin_read().unwrap();
        let table = tx
            .open_table(redb::TableDefinition::<&[u8], &[u8]>::new("records"))
            .unwrap();
        table
            .iter()
            .unwrap()
            .filter_map(|entry| {
                let (_, value) = entry.unwrap();
                let bytes = value.value();
                let field = b"turn_end_intents";
                bytes
                    .windows(field.len())
                    .any(|s| s == field)
                    .then_some(bytes.len())
            })
            .collect::<Vec<_>>()
    };
    futures_executor::block_on(async {
        let store = Store::open(&path).unwrap();
        let id = start_calls(&store, &[("a", false)]).await;
        let access = store.turn_end_access(id, "a".into());
        for i in 0..256 {
            access.request(u128::MAX - i).await.unwrap();
        }
        assert_matches!(
            access.request(0).await.unwrap_err(),
            StoreError::BudgetExceeded
        );
        access.withdraw(u128::MAX).await.unwrap();
        assert_eq!(access.request(u128::MAX).await.unwrap(), Withdrawn);
        drop(access);
        drop(store);
        let full = sizes();
        println!("live call record bytes at capacity: {}", full[0]);
        assert_matches!(full.as_slice(), [size] if *size < 16 * 1024);
        let store = Store::open(&path).unwrap();
        store
            .append_tool_result(id, &tool_result("a"))
            .await
            .unwrap();
        drop(store);
        assert!(sizes().is_empty());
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
            .turn_end_access(context.agent_id, context.call_id.clone());
        stream::once(async move {
            let current = access.request(7).await.expect("call is open");
            if is_retry {
                assert_eq!(
                    current,
                    if self.action == "revoke" {
                        Withdrawn
                    } else {
                        Requested
                    }
                );
            } else {
                assert_eq!(current, Requested);
                if self.action == "revoke" {
                    access.withdraw(7).await.expect("call is open");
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
                assert!(call_events(&store, id).await.is_empty());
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
