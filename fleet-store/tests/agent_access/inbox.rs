//! Scratch experiment: one spawn call, concurrent foreground message calls, no mailbox table.

use super::*;
use core::{convert::Infallible, future};
use fleet_core::{
    ErrorHandler, EventPayload, IdleHandler, Model, ModelCompactionResponse, ModelContext,
    ModelContinuation, ModelInput, ModelName, ModelResponseChunk, Models, Role, RoleName, RoleTool,
    Roles, Tool, ToolContext, ToolEvent, ToolName, Toolkit, ToolkitName, Tools,
};
use fleet_store::AgentAccess;
use futures_channel::mpsc;
use futures_util::{
    Stream,
    future::{Either, select},
    stream,
};

async fn spawn(owner: &AgentAccess) -> AgentId {
    let extensions = JsonObject::from_iter([("scratch.inbox".into(), true.into())]);
    owner.create("child", &role(), &extensions).await.unwrap()
}

fn text(value: &str) -> ContentBlock {
    ContentBlock::Text(value.into())
}

async fn reply(access: &AgentAccess, child: AgentId, request: MessageId) -> String {
    let end = access.wait_for_turn_end(child, request).await.unwrap();
    assert_eq!(end.payload, TurnEnd::Completed);
    let query = EventQuery {
        direction: EventDirection::Backward,
        from: Some(end.cursor),
        limit: NonZeroUsize::MIN,
        ..EventQuery::default()
    };
    let events = access.events(child, query).await.unwrap();
    let EventPayload::ModelResponse(response) = &events.first().unwrap().payload else {
        panic!("missing final response");
    };
    let [ModelOutput::Text(answer)] = response.output.as_slice() else {
        panic!("expected one text block");
    };
    answer.clone()
}

#[test]
fn queued_requests_survive_an_unsolicited_turn_and_late_reads() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        root_with(&store, vec![call("drive"), call("a"), call("b")]).await;
        let owner = store.agent_access(1.into()).for_call("drive".into());
        let child = spawn(&owner).await;
        owner.send("start", child, &[]).await.unwrap();
        answer(&store, child, vec![call("background")]).await;
        let a = store.agent_access(1.into()).for_call("a".into());
        let b = store.agent_access(1.into()).for_call("b".into());

        let background = store.agent_access(child).for_call("background".into());
        let note = background
            .send("note", child, &[text("news")])
            .await
            .unwrap();
        let before = store
            .agent_state(child)
            .await
            .unwrap()
            .unwrap()
            .latest_event;
        let first = a.send("request", child, &[text("one")]).await.unwrap();
        let second = b.send("request", child, &[text("two")]).await.unwrap();
        store
            .append_tool_result(child, &result("background"))
            .await
            .unwrap();
        let state = store.agent_state(child).await.unwrap().unwrap();
        let consumed = store
            .consume_messages(child, state.latest_event, false)
            .await
            .unwrap();
        assert!(!consumed);
        store
            .append_model_response(
                child,
                state.latest_event.unwrap(),
                true,
                &response(vec![ModelOutput::Text("news!".into())]),
            )
            .await
            .unwrap();
        let state = store.agent_state(child).await.unwrap().unwrap();
        store.park(child, state.latest_event).await.unwrap();
        let unsolicited = reply(&owner, child, note).await;
        assert_eq!(unsolicited, "news!");
        assert_eq!(
            pending(&store, child).await,
            [
                (first, MessageOrigin::Client),
                (second, MessageOrigin::Client)
            ]
        );

        answer(&store, child, vec![ModelOutput::Text("one!".into())]).await;
        answer(&store, child, vec![ModelOutput::Text("two!".into())]).await;
        let since_send = a
            .events(
                child,
                EventQuery {
                    from: before,
                    ..EventQuery::default()
                },
            )
            .await
            .unwrap();
        let mut responses = since_send.iter().filter_map(|event| match &event.payload {
            EventPayload::ModelResponse(response) => Some(&response.output),
            _ => None,
        });
        let next = responses.next().unwrap();
        let latest = responses.next_back().unwrap();
        assert_eq!(*next, [ModelOutput::Text("news!".into())]);
        assert_eq!(*latest, [ModelOutput::Text("two!".into())]);

        let two = reply(&b, child, second).await;
        let one = reply(&a, child, first).await;
        assert_eq!(one, "one!");
        assert_eq!(two, "two!");
    });
}

#[test]
fn cancelling_a_sender_does_not_retract_accepted_work_or_close_the_child() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        root(&store).await;
        let child = spawn(&store.agent_access(1.into()).for_call("drive".into())).await;
        let sender = store.agent_access(1.into()).for_call("other".into());
        drop(sender.send("key", child, &[]).now_or_never());
        store
            .interrupt_tool_calls("stop", 1.into(), &["other".into()])
            .await
            .unwrap();
        let error = sender.send("new", child, &[]).await.unwrap_err();
        assert_matches!(error, StoreError::ScopeClosed);
        store
            .append_tool_result(1.into(), &result("other"))
            .await
            .unwrap();
        assert_eq!(store.reconcile_agent_scopes().await.unwrap(), 1);
        let sent = sender.send("key", child, &[]).await.unwrap();
        let error = sender
            .send("key", child, &[text("changed")])
            .await
            .unwrap_err();
        assert_matches!(error, StoreError::IdempotencyConflict);
        assert_eq!(
            pending(&store, child).await,
            [(sent, MessageOrigin::Client)]
        );
        answer(&store, child, vec![ModelOutput::Text("done".into())]).await;
        let answer = reply(&sender, child, sent).await;
        assert_eq!(answer, "done");
    });
}

#[test]
fn cancelling_spawn_fences_sends_then_reconciles_pending_and_active_requests() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        root(&store).await;
        let child = spawn(&store.agent_access(1.into()).for_call("drive".into())).await;
        let sender = store.agent_access(1.into()).for_call("other".into());
        let active = sender.send("first", child, &[]).await.unwrap();
        let queued = sender.send("second", child, &[]).await.unwrap();
        store
            .interrupt_tool_calls("stop", 1.into(), &["drive".into()])
            .await
            .unwrap();
        let error = sender.send("late", child, &[]).await.unwrap_err();
        assert_matches!(error, StoreError::ScopeClosed);
        let repeated = sender.send("second", child, &[]).await.unwrap();
        assert_eq!(repeated, queued);

        // The child's runtime can still win the race with the scope reconciler.
        let consumed = store.consume_messages(child, None, true).await.unwrap();
        assert!(consumed);
        assert_eq!(store.reconcile_agent_scopes().await.unwrap(), 1);
        let error = sender.wait_for_turn_end(child, queued).await.unwrap_err();
        assert_matches!(error, StoreError::MessageNotFound);
        let state = store.agent_state(child).await.unwrap().unwrap();
        store
            .settle_interrupt(child, state.latest_event, &[])
            .await
            .unwrap();
        let end = sender.wait_for_turn_end(child, active).await.unwrap();
        assert_eq!(end.payload, TurnEnd::Interrupted);
        assert_eq!(store.reconcile_agent_scopes().await.unwrap(), 0);
        assert_eq!(released(&store).await, [child]);
    });
}

#[test]
fn only_direct_parent_calls_can_use_the_inbox() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        root(&store).await;
        let owner = store.agent_access(1.into()).for_call("drive".into());
        let child = spawn(&owner).await;
        owner.send("start", child, &[]).await.unwrap();
        answer(&store, child, vec![call("nested")]).await;
        let grandchild = spawn(&store.agent_access(child).for_call("nested".into())).await;
        let sender = store.agent_access(1.into()).for_call("other".into());
        let error = sender.send("skip", grandchild, &[]).await.unwrap_err();
        assert_matches!(error, StoreError::AgentDenied);
    });
}

#[test]
fn an_inbox_needs_an_async_owner_and_a_real_scope() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        let ModelOutput::ToolCall(mut drive) = call("drive") else {
            unreachable!()
        };
        drive.is_async = false;
        root_with(&store, vec![ModelOutput::ToolCall(drive), call("other")]).await;
        let owner = store.agent_access(1.into()).for_call("drive".into());
        let sender = store.agent_access(1.into()).for_call("other".into());
        let child = spawn(&owner).await;
        let error = sender.send("request", child, &[]).await.unwrap_err();
        assert_matches!(error, StoreError::AgentDenied);

        store
            .detach_tool_call(1.into(), &"drive".into(), &result("drive").output)
            .await
            .unwrap();
        sender.send("request", child, &[]).await.unwrap();
        let mut copy = owner.get(child).await.unwrap();
        copy.id = 2.into();
        store.create_agent("copy", &copy, None).await.unwrap();
        let error = sender.send("copy", copy.id, &[]).await.unwrap_err();
        assert_matches!(error, StoreError::ScopeClosed);
    });
}

struct Script;

#[derive(Clone, Copy)]
enum Stop {
    MidTurn,
    AfterReplies,
}

struct Calls<'a> {
    store: &'a Store,
    hold: Option<(Stop, mpsc::UnboundedSender<AgentId>)>,
}

impl Tools for Calls<'_> {
    type Error = Infallible;

    fn load(
        &self,
        names: &[ToolName],
        _: &[ToolkitName],
    ) -> impl Future<Output = Result<(Vec<Tool>, Vec<Toolkit>), Infallible>> + Send {
        let tools = names
            .iter()
            .map(|name| Tool {
                name: name.clone(),
                description: None,
                is_async: false,
                input_schema: JsonObject::new(),
                output_schema: None,
                extensions: JsonObject::new(),
            })
            .collect();
        future::ready(Ok((tools, vec![])))
    }

    fn execute(
        &self,
        context: &ToolContext,
        is_retry: bool,
        input: &JsonObject,
    ) -> impl Stream<Item = Result<ToolEvent, Infallible>> + Send {
        stream::once(async move {
            assert_eq!(is_retry, self.hold.is_none());
            let access = self
                .store
                .agent_access(context.agent_id)
                .for_call(context.call_id.clone());
            if context.call_id.as_ref() == "spawn" {
                let child = spawn(&access).await;
                assert!(!is_retry);
                return Ok(ToolEvent::Detached(ToolOutput {
                    content: vec![text(&child.to_string())],
                    ..result("spawn").output
                }));
            }
            let child = input
                .get("child")
                .unwrap()
                .as_str()
                .unwrap()
                .parse::<u128>()
                .unwrap()
                .into();
            let id = access
                .send("request", child, &[text(context.call_id.as_ref())])
                .await
                .unwrap();
            if let Some((Stop::MidTurn, hold)) = &self.hold {
                hold.unbounded_send(child).unwrap();
            }
            let answer = reply(&access, child, id).await;
            assert_eq!(answer, format!("reply to {}", context.call_id));
            if let Some((Stop::AfterReplies, hold)) = &self.hold {
                hold.unbounded_send(child).unwrap();
                return future::pending().await;
            }
            Ok(ToolEvent::Output(ToolOutput {
                content: vec![text(&answer)],
                structured_content: None,
                is_error: false,
            }))
        })
        .chain(stream::iter([Ok(ToolEvent::Suspended(None))]))
    }

    fn interrupt(
        &self,
        context: &ToolContext,
        _: &JsonObject,
    ) -> impl Future<Output = Result<ToolOutput, Infallible>> + Send {
        assert_eq!(context.call_id.as_ref(), "spawn");
        future::ready(Ok(result("spawn").output))
    }

    fn unknown_tool_output(
        &self,
        _: AgentId,
        _: &ToolCall,
    ) -> impl Future<Output = Result<ToolOutput, Infallible>> + Send {
        futures_util::future::lazy(|_| unreachable!())
    }
}

impl Roles for Script {
    type Error = Infallible;

    fn get(
        &self,
        name: &RoleName,
    ) -> impl Future<Output = Result<Option<Role>, Infallible>> + Send {
        let tools = ["spawn", "message"]
            .into_iter()
            .map(|name| {
                (
                    name.into(),
                    RoleTool {
                        tool: Configured {
                            name: name.into(),
                            config: JsonObject::new(),
                        },
                        is_hidden: false,
                    },
                )
            })
            .collect();
        future::ready(Ok(Some(Role {
            name: name.clone(),
            model: Configured {
                name: "test".into(),
                config: JsonObject::new(),
            },
            tools,
            toolkits: BTreeMap::new(),
            parameters: BTreeMap::new(),
            system_prompt: String::new(),
            compaction: None,
            extensions: JsonObject::new(),
        })))
    }
}

impl Models for Calls<'_> {
    type Error = Infallible;

    fn get(
        &self,
        name: &ModelName,
    ) -> impl Future<Output = Result<Option<Model>, Infallible>> + Send {
        future::ready(Ok(Some(Model {
            name: name.clone(),
            context_window: 1000,
            compaction_threshold: 900,
            extensions: JsonObject::new(),
        })))
    }

    fn generate(
        &self,
        context: &ModelContext,
        _: Option<&ModelContinuation>,
        input: &[ModelInput],
    ) -> impl Stream<Item = Result<ModelResponseChunk, Infallible>> + Send {
        let output = match input.last().unwrap() {
            ModelInput::User(_, blocks) if context.agent_id != 1.into() => {
                let [ContentBlock::Text(prompt)] = blocks.as_slice() else {
                    unreachable!()
                };
                vec![ModelOutput::Text(format!("reply to {prompt}"))]
            }
            ModelInput::User(MessageOrigin::Client, _) => vec![ModelOutput::ToolCall(ToolCall {
                id: "spawn".into(),
                tool: ToolKey::Tool("spawn".into()),
                is_async: false,
                input: JsonObject::new(),
            })],
            ModelInput::ToolCallDetached(ready) => {
                let blocks = &ready.output.content;
                let [ContentBlock::Text(id)] = blocks.as_slice() else {
                    unreachable!()
                };
                ["alpha", "beta"]
                    .into_iter()
                    .map(|request| {
                        ModelOutput::ToolCall(ToolCall {
                            id: request.into(),
                            tool: ToolKey::Tool("message".into()),
                            is_async: false,
                            input: JsonObject::from_iter([("child".into(), id.clone().into())]),
                        })
                    })
                    .collect()
            }
            ModelInput::ToolResult(_) => vec![ModelOutput::Text("done".into())],
            _ => unreachable!(),
        };
        stream::once(async move {
            if context.agent_id != 1.into()
                && let Some((Stop::MidTurn, hold)) = &self.hold
            {
                hold.unbounded_send(context.agent_id).unwrap();
                return future::pending().await;
            }
            Ok(ModelResponseChunk::ResponseEnd(response(output)))
        })
    }

    fn compact(
        &self,
        _: &ModelContext,
        _: Option<&ModelContinuation>,
        _: &[ModelInput],
        _: Option<&str>,
    ) -> impl Future<Output = Result<ModelCompactionResponse, Infallible>> + Send {
        futures_util::future::lazy(|_| unreachable!())
    }
}

impl IdleHandler for Script {
    async fn on_idle(&self) {}
}

impl ErrorHandler for Script {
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

#[test]
fn concurrent_message_tools_retry_after_restart_then_spawn_is_cancelled() {
    for stop in [Stop::MidTurn, Stop::AfterReplies] {
        restart(stop);
    }
}

fn restart(stop: Stop) {
    let path = std::env::temp_dir().join(format!("fleet-inbox-{}.redb", std::process::id()));
    futures_executor::block_on(async {
        let parent = Agent {
            id: 1.into(),
            role: role(),
            extensions: JsonObject::new(),
        };
        let child = {
            let store = Store::open(&path).unwrap();
            store
                .create_agent("start", &parent, Some(&person(1)))
                .await
                .unwrap();
            let (tx, mut rx) = mpsc::unbounded();
            let calls = Calls {
                store: &store,
                hold: Some((stop, tx)),
            };
            let run = fleet_core::run(Script, Script, &store, Script, &calls, &calls);
            let both = async {
                let child = rx.next().await.unwrap();
                assert_eq!(rx.next().await, Some(child));
                if matches!(stop, Stop::MidTurn) {
                    // Two committed sends and one blocked child generation, in any order.
                    assert_eq!(rx.next().await, Some(child));
                    assert_eq!(pending(&store, child).await.len(), 1);
                }
                child
            };
            match select(pin!(run), pin!(both)).await {
                Either::Left(_) => panic!("spawn ended"),
                Either::Right((child, _)) => child,
            }
        };
        let store = Store::open(&path).unwrap();
        assert_eq!(store.reconcile_agent_scopes().await.unwrap(), 1);
        let owner = store.agent_access(parent.id).for_call("spawn".into());
        assert_eq!(store.next_tool_call_wake().await.unwrap(), None);
        assert!(
            store
                .agent_state(parent.id)
                .await
                .unwrap()
                .unwrap()
                .suspended_tool_calls
                .contains(&"spawn".into())
        );
        let calls = Calls {
            store: &store,
            hold: None,
        };
        let run = fleet_core::run(Script, Script, &store, Script, &calls, &calls);
        run.await;
        let end = owner.wait_for_turn_end(parent.id, 1.into()).await.unwrap();
        assert_eq!(end.payload, TurnEnd::Completed);
        assert_eq!(store.reconcile_agent_scopes().await.unwrap(), 1);
        store
            .interrupt_tool_calls("cancel", parent.id, &["spawn".into()])
            .await
            .unwrap();
        fleet_core::run(Script, Script, &store, Script, &calls, &calls).await;
        assert_eq!(store.reconcile_agent_scopes().await.unwrap(), 0);
        let events = owner.events(child, EventQuery::default()).await.unwrap();
        let inputs = events
            .iter()
            .filter(|event| matches!(event.payload, EventPayload::Input(..)))
            .count();
        let turns = events
            .iter()
            .filter(|event| matches!(event.payload, EventPayload::TurnEnd(_)))
            .count();
        assert_eq!((inputs, turns), (2, 2));
        let events = owner
            .events(parent.id, EventQuery::default())
            .await
            .unwrap();
        let results = events
            .into_iter()
            .filter_map(|event| match event.payload {
                EventPayload::ToolResult(result) => {
                    Some((result.call_id.to_string(), result.output.content))
                }
                _ => None,
            })
            .collect::<BTreeMap<_, _>>();
        assert_eq!(
            results,
            BTreeMap::from([
                ("alpha".into(), vec![text("reply to alpha")]),
                ("beta".into(), vec![text("reply to beta")]),
                ("spawn".into(), vec![]),
            ])
        );
    });
    std::fs::remove_file(path).unwrap();
}
