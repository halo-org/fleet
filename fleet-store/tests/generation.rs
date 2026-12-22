//! Scratch native provider against the real scheduler and transactional store.

#![cfg(feature = "queries")]
#![expect(clippy::unused_async_trait_impl, reason = "immediate mock ports")]

use core::{
    assert_matches,
    convert::Infallible,
    fmt,
    pin::pin,
    sync::atomic::{AtomicBool, Ordering},
};
use fleet_core::{
    Agent, AgentId, ClientStore as _, Configured, ContentBlock, ErrorHandler, EventPayload,
    Generation, IdleHandler, JsonObject, Message, MessageMode, MessageOrigin, Model,
    ModelCompactionResponse, ModelContext, ModelContinuation, ModelInput, ModelName, ModelOutput,
    ModelProvenance, ModelProviderToolCall, ModelResponse, ModelResponseChunk as Chunk, ModelUsage,
    Models, ModelsErrorKind, Recovery, Role, RoleName, Roles, RuntimeStore as _, Tool, ToolCall,
    ToolContext, ToolEvent, ToolName, ToolOutput, Toolkit, ToolkitName, Tools, TurnEnd,
};
use fleet_kit::{Preview, Queries as _, QueryUpdate, TurnStatus};
use fleet_store::{Store, StoreError};
use futures_util::{
    FutureExt as _, Stream, StreamExt as _, TryStreamExt as _, future,
    stream::{self, BoxStream},
};
use std::collections::BTreeMap;

fn id() -> AgentId {
    1.into()
}

fn message(number: u128, mode: MessageMode) -> Message {
    Message {
        id: number.into(),
        origin: MessageOrigin::Client,
        mode,
        content: vec![ContentBlock::Text(format!("message {number}"))],
    }
}

fn input(number: u128) -> ModelInput {
    ModelInput::User(
        MessageOrigin::Client,
        message(number, MessageMode::Steer).content,
    )
}

fn consumed(number: u128) -> EventPayload {
    let message = message(number, MessageMode::Steer);
    EventPayload::Input(message.id, message.origin, message.content)
}

fn response(token: &str) -> ModelResponse {
    ModelResponse {
        output: vec![ModelOutput::Text(token.into())],
        usage: ModelUsage {
            input: 10,
            output: 2,
            cache_read: 0,
            cache_write: 0,
            context: 12,
        },
        provenance: ModelProvenance {
            provider_id: "native".into(),
            model_id: "mock".into(),
        },
        continuation_token: Some(token.into()),
    }
}

fn progress() -> ModelResponse {
    let mut response = response("prefix");
    response
        .output
        .push(ModelOutput::ProviderToolCall(ModelProviderToolCall {
            call_id: "lookup".into(),
            name: "search".into(),
            content: Some("found it".into()),
            payload: "replay data".into(),
        }));
    response
}

async fn start(store: &Store) {
    let agent = Agent {
        id: id(),
        role: Configured {
            name: "assistant".into(),
            config: JsonObject::new(),
        },
        extensions: JsonObject::new(),
    };
    store
        .create_agent("start", &agent, Some(&message(1, MessageMode::Queue)))
        .await
        .expect("agent created");
}

async fn history(store: &Store) -> Vec<EventPayload> {
    let mut events = fleet_core::RuntimeStore::events(store, id(), u128::MAX.into(), None)
        .map_ok(|event| event.payload)
        .try_collect::<Vec<_>>()
        .await
        .expect("read history");
    events.reverse();
    events
}

async fn preview(store: &Store, cursor: u128) {
    let mut previews = pin!(store.previews(id()));
    loop {
        let item = previews
            .try_next()
            .await
            .expect("read preview")
            .expect("open stream");
        if matches!(item, Some(Preview::Response { input_cursor, .. }) if input_cursor == cursor.into())
        {
            return;
        }
    }
}

#[test]
fn steer_a_quiet_stream_and_leave_queued_input_for_the_next_turn() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        start(&store).await;
        let client = async {
            preview(&store, 1).await;
            let activity = store.activity(id(), None).await.unwrap();
            assert_matches!(activity.value, QueryUpdate::Changed(activity) if activity.turn == TurnStatus::Active);
            store
                .send_message("queue", id(), &message(2, MessageMode::Queue))
                .await
                .unwrap();
            store
                .send_message("steer", id(), &message(3, MessageMode::Steer))
                .await
                .unwrap();
        };
        future::join(run(&store, Mock::Live), client).await;
        let events = history(&store).await;
        assert_eq!(
            events,
            [
                consumed(1),
                EventPayload::ModelResponse(progress()),
                consumed(3),
                EventPayload::ModelResponse(response("answer")),
                EventPayload::TurnEnd(TurnEnd::Completed),
                consumed(2),
                EventPayload::ModelResponse(response("next")),
                EventPayload::TurnEnd(TurnEnd::Completed),
            ]
        );
        let initial = store.wait_for_turn_end(id(), 1.into()).await.unwrap();
        let steering = store.wait_for_turn_end(id(), 3.into()).await.unwrap();
        assert_eq!(initial, steering);
    });
}

#[test]
fn dropping_the_runtime_preserves_progress_and_replays_consumed_steering() {
    let path = std::env::temp_dir().join(format!("fleet-generation-{}.redb", std::process::id()));
    futures_executor::block_on(async {
        {
            let store = Store::open(&path).unwrap();
            start(&store).await;
            let client = async {
                preview(&store, 1).await;
                store
                    .send_message("steer", id(), &message(3, MessageMode::Steer))
                    .await
                    .unwrap();
                preview(&store, 2).await;
            };
            assert!(matches!(
                future::select(pin!(run(&store, Mock::Wait)), pin!(client)).await,
                future::Either::Right(_)
            ));
        }
        let store = Store::open(&path).unwrap();
        run(&store, Mock::Switch).await;
        let events = history(&store).await;
        assert_eq!(
            events,
            [
                consumed(1),
                EventPayload::ModelResponse(progress()),
                consumed(3),
                EventPayload::ModelResponse(response("rebuilt")),
                EventPayload::TurnEnd(TurnEnd::Completed)
            ]
        );
    });
    std::fs::remove_file(path).unwrap();
}

#[test]
fn losing_the_checkpoint_reply_cannot_duplicate_progress_or_steering() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        start(&store).await;
        store.consume_messages(id(), None, true).await.unwrap();
        store
            .send_message("steer", id(), &message(2, MessageMode::Steer))
            .await
            .unwrap();
        let before = store.messages(id(), None).await.unwrap();

        let prefix = progress();
        let commit = || store.checkpoint_generation(id(), 0.into(), Some(&prefix));
        if let Some(result) = commit().now_or_never() {
            result.unwrap();
        }
        let stale = commit().await.unwrap_err();
        assert_matches!(stale, StoreError::Conflict(_));
        let update = store.updates(id(), before.revision).await.unwrap();
        assert_eq!(update.events.len(), 2);
        assert_eq!(
            update.messages,
            [fleet_kit::MessageRecord::Consumed(2.into())]
        );
        let events = history(&store).await;
        assert_eq!(
            events,
            [
                consumed(1),
                EventPayload::ModelResponse(prefix),
                consumed(2)
            ]
        );
    });
}

#[test]
fn failure_after_progress_resumes_from_the_committed_token() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        start(&store).await;
        run(&store, Mock::Retry).await;
        let events = history(&store).await;
        assert_eq!(
            events,
            [
                consumed(1),
                EventPayload::ModelResponse(progress()),
                EventPayload::ModelResponse(response("resumed")),
                EventPayload::TurnEnd(TurnEnd::Completed)
            ]
        );
    });
}

#[test]
fn stall_preserves_the_advanced_cursor_until_resume() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        start(&store).await;
        run(&store, Mock::Stall).await;
        let state = store.agent_state(id()).await.unwrap().unwrap();
        assert!(state.is_stalled);
        assert_eq!(state.latest_event, Some(1.into()));
        store.resume_agent("resume", id()).await.unwrap();
        run(&store, Mock::Resume).await;
        let end = store.wait_for_turn_end(id(), 1.into()).await.unwrap();
        assert_eq!(end.payload, TurnEnd::Completed);
    });
}

#[test]
fn invalid_progress_reports_a_provider_mistake_instead_of_a_conflict() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        start(&store).await;
        run(&store, Mock::Invalid).await;
        let events = history(&store).await;
        assert_eq!(
            events,
            [
                consumed(1),
                EventPayload::ModelResponse(progress()),
                EventPayload::ModelResponse(response("resumed")),
                EventPayload::TurnEnd(TurnEnd::Completed)
            ]
        );
    });
}

#[test]
fn interrupt_drops_the_stream_and_fences_stale_checkpoints() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        start(&store).await;
        let client = async {
            preview(&store, 1).await;
            store
                .interrupt_agent("stop", id(), false, None)
                .await
                .unwrap();
            let error = store
                .checkpoint_generation(id(), 1.into(), Some(&progress()))
                .await
                .unwrap_err();
            assert_matches!(error, StoreError::Conflict(_));
        };
        future::join(run(&store, Mock::Wait), client).await;
        let events = history(&store).await;
        assert_eq!(
            events,
            [
                consumed(1),
                EventPayload::ModelResponse(progress()),
                EventPayload::TurnEnd(TurnEnd::Interrupted)
            ]
        );
    });
}

#[derive(Clone, Copy)]
enum Mock {
    Live,
    Wait,
    Retry,
    Stall,
    Resume,
    Invalid,
    Switch,
}

#[derive(Debug)]
struct Failure(ModelsErrorKind, Recovery);

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl core::error::Error for Failure {}

impl fleet_core::Error<ModelsErrorKind> for Failure {
    fn kind(&self) -> ModelsErrorKind {
        self.0
    }
    fn recovery(&self) -> Recovery {
        self.1
    }
}

impl Models for Mock {
    type Error = Failure;

    async fn get(&self, name: &ModelName) -> Result<Option<Model>, Failure> {
        Ok(Some(Model {
            name: name.clone(),
            context_window: 1000,
            compaction_threshold: 900,
            extensions: JsonObject::new(),
        }))
    }

    fn generate(
        &self,
        _: &ModelContext,
        _: Option<&ModelContinuation>,
        _: &[ModelInput],
    ) -> impl Stream<Item = Result<Chunk, Failure>> + Send {
        stream::once(async { panic!("expected generation access") })
    }

    fn generate_scoped(
        &self,
        _: &ModelContext,
        continuation: Option<&ModelContinuation>,
        items: &[ModelInput],
        mut generation: Generation<'_>,
    ) -> impl Stream<Item = Result<Chunk, Failure>> + Send {
        let finish = |token| stream::iter([Ok(Chunk::ResponseEnd(response(token)))]).boxed();
        match (self, continuation.map(|c| c.token.as_str())) {
            (Self::Live, Some("answer")) => {
                assert_eq!(items, [input(2)]);
                return finish("next");
            }
            (Self::Retry | Self::Resume | Self::Invalid, Some("prefix")) => {
                assert!(items.is_empty());
                return finish("resumed");
            }
            (Self::Switch, Some("prefix")) => {
                assert_eq!(items, [input(3)]);
                return stream::iter([Err(Failure(
                    ModelsErrorKind::InvalidContinuation,
                    Recovery::Never,
                ))])
                .boxed();
            }
            (Self::Switch, None) => {
                let prefix = progress();
                assert_eq!(
                    items,
                    [
                        input(1),
                        ModelInput::Assistant(prefix.provenance, prefix.output),
                        input(3)
                    ]
                );
                return finish("rebuilt");
            }
            (Self::Resume, None) => panic!("lost checkpoint"),
            (_, None) => assert_eq!(items, [input(1)]),
            _ => panic!("unexpected continuation"),
        }

        let mode = *self;
        let active: BoxStream<'_, _> = stream::once(async move {
            let messages = generation.checkpoint(Some(progress())).await;
            assert!(messages.is_empty());
            generation
        })
        .flat_map(move |mut generation| {
            stream::iter([Ok(Chunk::TextStart(0))]).chain(stream::once(async move {
                if matches!(mode, Self::Retry) {
                    return Err(Failure(ModelsErrorKind::Other, Recovery::Unknown));
                }
                if matches!(mode, Self::Stall) {
                    return Err(Failure(ModelsErrorKind::Other, Recovery::Never));
                }
                if matches!(mode, Self::Invalid) {
                    let mut invalid = response("invalid");
                    invalid.output.push(ModelOutput::ToolCall(ToolCall {
                        id: "not-provider-owned".into(),
                        tool: fleet_core::ToolKey::Tool("shell".into()),
                        is_async: false,
                        input: JsonObject::new(),
                    }));
                    generation.checkpoint(Some(invalid)).await;
                    panic!("checkpoint should be rejected");
                }
                loop {
                    generation.changed().await;
                    let steering = generation.checkpoint(None).await;
                    if !steering.is_empty() {
                        assert_eq!(steering, [message(3, MessageMode::Steer)]);
                        break;
                    }
                }
                Ok(if matches!(mode, Self::Live) {
                    Chunk::ResponseEnd(response("answer"))
                } else {
                    Chunk::TextStart(0)
                })
            }))
        })
        .chain(stream::pending())
        .boxed();
        stream::iter([Ok(Chunk::TextStart(0))])
            .chain(active)
            .boxed()
    }

    async fn compact(
        &self,
        _: &ModelContext,
        _: Option<&ModelContinuation>,
        _: &[ModelInput],
        _: Option<&str>,
    ) -> Result<ModelCompactionResponse, Failure> {
        unreachable!()
    }
}

async fn run(store: &Store, model: Mock) {
    let errors = Errors::default();
    fleet_core::run(Harness, &errors, store, Harness, &model, Harness).await;
    assert_eq!(
        errors.backoff.into_inner(),
        matches!(model, Mock::Invalid | Mock::Retry)
    );
}

struct Harness;

impl IdleHandler for Harness {
    async fn on_idle(&self) {}
}

#[derive(Default)]
struct Errors {
    backoff: AtomicBool,
}

impl ErrorHandler for Errors {
    fn handle_error<E: core::error::Error>(&self, _: E) -> impl Future<Output = ()> + Send {
        future::ready(())
    }
    fn handle_error_with_backoff<E: core::error::Error>(
        &self,
        error: E,
        retries: u32,
    ) -> impl Future<Output = ()> + Send {
        assert!(!self.backoff.swap(true, Ordering::Relaxed), "{error:?}");
        assert_eq!(retries, 0, "{error:?}");
        future::ready(())
    }
}

impl Roles for Harness {
    type Error = Infallible;
    async fn get(&self, name: &RoleName) -> Result<Option<Role>, Infallible> {
        Ok(Some(Role {
            name: name.clone(),
            model: Configured {
                name: "mock".into(),
                config: JsonObject::new(),
            },
            parameters: BTreeMap::new(),
            tools: BTreeMap::new(),
            toolkits: BTreeMap::new(),
            system_prompt: String::new(),
            compaction: None,
            extensions: JsonObject::new(),
        }))
    }
}

impl Tools for Harness {
    type Error = Infallible;
    async fn load(
        &self,
        _: &[ToolName],
        _: &[ToolkitName],
    ) -> Result<(Vec<Tool>, Vec<Toolkit>), Infallible> {
        unreachable!()
    }
    fn execute(
        &self,
        _: &ToolContext,
        _: bool,
        _: &JsonObject,
    ) -> impl Stream<Item = Result<ToolEvent, Infallible>> + Send {
        stream::empty()
    }
    async fn interrupt(&self, _: &ToolContext, _: &JsonObject) -> Result<ToolOutput, Infallible> {
        unreachable!()
    }
    async fn unknown_tool_output(
        &self,
        _: AgentId,
        _: &ToolCall,
    ) -> Result<ToolOutput, Infallible> {
        unreachable!()
    }
}
