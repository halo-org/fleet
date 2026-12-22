//! Scratch experiment: one native loop, several durable generation boundaries.

#![cfg(test)]
#![expect(
    clippy::unused_async_trait_impl,
    reason = "test ports return immediately"
)]

use core::{assert_matches, convert::Infallible, fmt};
use fleet_core::{
    Agent, AgentId, ClientStore as _, Configured, ContentBlock, ErrorHandler, EventPayload,
    IdleHandler, JsonObject, Message, MessageMode, MessageOrigin, Model, ModelCompaction,
    ModelCompactionResponse, ModelContext, ModelContinuation, ModelInput, ModelName, ModelOutput,
    ModelProvenance, ModelProviderToolCall, ModelResponse, ModelResponseChunk as Chunk, ModelUsage,
    Models, ModelsErrorKind, Role, RoleName, RoleTool, Roles, RuntimeStore as _, Tool, ToolCall,
    ToolContext, ToolEvent, ToolName, ToolOutput, Toolkit, ToolkitName, Tools, TurnEnd,
};
use fleet_store::Store;
use futures_util::{Stream, StreamExt as _, TryStreamExt as _, stream};
use std::{collections::BTreeMap, env, process};

fn message(id: u128, mode: MessageMode, text: &str) -> Message {
    Message {
        id: id.into(),
        origin: MessageOrigin::Client,
        mode,
        content: vec![ContentBlock::Text(text.into())],
    }
}

fn user(text: &str) -> ModelInput {
    ModelInput::User(MessageOrigin::Client, vec![ContentBlock::Text(text.into())])
}

fn provenance() -> ModelProvenance {
    ModelProvenance {
        provider_id: "native".into(),
        model_id: "researcher".into(),
    }
}

fn response(token: &str, text: &str) -> ModelResponse {
    ModelResponse {
        output: vec![ModelOutput::Text(text.into())],
        usage: ModelUsage {
            input: 2,
            output: 3,
            cache_read: 0,
            cache_write: 0,
            context: 5,
        },
        provenance: provenance(),
        continuation_token: Some(token.into()),
    }
}

fn search() -> ModelResponse {
    ModelResponse {
        output: vec![ModelOutput::ProviderToolCall(ModelProviderToolCall {
            call_id: "lookup".into(),
            name: "search".into(),
            content: Some("Found two results".into()),
            payload: "private search trace".into(),
        })],
        ..response("hits:a,b", "")
    }
}

async fn create(store: &Store) {
    let agent = Agent {
        id: 1.into(),
        role: Configured {
            name: "assistant".into(),
            config: JsonObject::new(),
        },
        extensions: JsonObject::new(),
    };
    let start = message(1, MessageMode::Queue, "research");
    store
        .create_agent("create", &agent, Some(&start))
        .await
        .unwrap();
}

async fn send(store: &Store, id: u128, mode: MessageMode, text: &str) {
    store
        .send_message(text, 1.into(), &message(id, mode, text))
        .await
        .unwrap();
}

async fn history(store: &Store) -> Vec<EventPayload> {
    let state = store.agent_state(1.into()).await.unwrap().unwrap();
    let mut events = store
        .events(1.into(), state.latest_event.unwrap(), None)
        .map_ok(|event| event.payload)
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    events.reverse();
    events
}

#[test]
fn restart_mid_generation() {
    struct Database(std::path::PathBuf);

    impl Drop for Database {
        fn drop(&mut self) {
            drop(std::fs::remove_file(&self.0));
        }
    }

    const CHILD: &str = "FLEET_YIELD_TEST_DB";
    if let Some(path) = env::var_os(CHILD) {
        futures_executor::block_on(async {
            let store = Store::open(path).unwrap();
            create(&store).await;
            let client = &store;
            run(&store, |token, input| async move {
                match token.as_deref() {
                    None => {
                        assert_eq!(input, [user("research")]);
                        send(client, 2, MessageMode::Steer, "only b").await;
                        Ok(Chunk::Yield(search()))
                    }
                    Some("hits:a,b") => {
                        assert_eq!(input, [user("only b")]);
                        process::exit(77);
                    }
                    _ => unreachable!(),
                }
            })
            .await;
            panic!("never resumed");
        });
    }

    let path = env::temp_dir().join(format!("fleet-yield-{}.redb", getrandom::u64().unwrap()));
    std::fs::File::create_new(&path).unwrap();
    let database = Database(path);
    let status = process::Command::new(env::current_exe().unwrap())
        .args(["--exact", "restart_mid_generation"])
        .env(CHILD, &database.0)
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(77));

    futures_executor::block_on(async {
        let store = Store::open(&database.0).unwrap();
        let state = store.agent_state(1.into()).await.unwrap().unwrap();
        assert!(!state.has_pending_messages);
        assert_ne!(state.latest_event, state.parked_at);
        let prefix = history(&store).await;
        assert_matches!(
            prefix.as_slice(),
            [EventPayload::Input(..), EventPayload::ModelResponse(r), EventPayload::Input(..)]
                if *r == search()
        );

        run(&store, |token, input| async move {
            let token = token.expect("lost the checkpoint");
            if let Some(hits) = token.strip_prefix("hits:") {
                let selected = hits
                    .split(',')
                    .find(|hit| input == [user(&format!("only {hit}"))])
                    .unwrap();
                return Ok(Chunk::Yield(response(
                    &format!("selected:{selected}"),
                    &format!("Reading {selected}"),
                )));
            }
            assert!(input.is_empty());
            let selected = token.strip_prefix("selected:").unwrap();
            Ok(Chunk::ResponseEnd(response(
                "done",
                &format!("Answer from {selected}"),
            )))
        })
        .await;

        let events = history(&store).await;
        assert!(events.starts_with(&prefix));
        assert_eq!(
            events[prefix.len()..],
            [
                EventPayload::ModelResponse(response("selected:b", "Reading b")),
                EventPayload::ModelResponse(response("done", "Answer from b")),
                EventPayload::TurnEnd(TurnEnd::Completed),
            ]
        );
    });
}

#[test]
fn steering_precedes_resume_and_retry_but_queue_waits_for_completion() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        create(&store).await;
        let client = &store;
        run(&store, |token, input| async move {
            match token.as_deref() {
                None => {
                    assert_eq!(input, [user("research")]);
                    send(client, 2, MessageMode::Queue, "later").await;
                    send(client, 3, MessageMode::Steer, "brief").await;
                    send(client, 4, MessageMode::Steer, "only a").await;
                    Ok(Chunk::Yield(search()))
                }
                Some("hits:a,b") if input == [user("brief"), user("only a")] => {
                    send(client, 5, MessageMode::Steer, "cite it").await;
                    Err(Failure(ModelsErrorKind::Other))
                }
                Some("hits:a,b") => {
                    assert_eq!(input, [user("brief"), user("only a"), user("cite it")]);
                    Ok(Chunk::ResponseEnd(response("done", "Answer [a]")))
                }
                Some("done") => {
                    assert_eq!(input, [user("later")]);
                    Ok(Chunk::ResponseEnd(response("next", "Second answer")))
                }
                _ => unreachable!(),
            }
        })
        .await;

        let events = history(&store).await;
        assert_matches!(events.as_slice(), [
            EventPayload::Input(..), EventPayload::ModelResponse(_),
            EventPayload::Input(..), EventPayload::Input(..), EventPayload::Input(..),
            EventPayload::ModelResponse(_), EventPayload::TurnEnd(TurnEnd::Completed),
            EventPayload::Input(id, ..), EventPayload::ModelResponse(_),
            EventPayload::TurnEnd(TurnEnd::Completed),
        ] if *id == 2.into());
    });
}

#[test]
fn compaction_replaces_the_checkpoint_before_steering() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        create(&store).await;
        let client = &store;
        run(&store, |token, input| async move {
            assert_eq!(token, None);
            if input == [user("research")] {
                send(client, 2, MessageMode::Steer, "only a").await;
                let mut step = search();
                step.usage.context = 3000;
                return Ok(Chunk::Yield(step));
            }
            assert_matches!(input.as_slice(), [ModelInput::Compaction(_, summary), steer]
                if summary.redacted_content.as_deref() == Some("hits:a,b") && *steer == user("only a"));
            Ok(Chunk::ResponseEnd(response("done", "Answer from a")))
        }).await;

        let events = history(&store).await;
        assert_matches!(
            events.as_slice(),
            [
                EventPayload::Input(..),
                EventPayload::ModelResponse(_),
                EventPayload::Compaction(_),
                EventPayload::Input(..),
                EventPayload::ModelResponse(_),
                EventPayload::TurnEnd(TurnEnd::Completed),
            ]
        );
    });
}

#[test]
fn losing_a_yield_race_rebuilds_from_the_winner_when_its_token_is_rejected() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        create(&store).await;
        let other = &store;
        run(&store, |token, input| async move {
            if input == [user("research")] {
                return Ok(Chunk::Yield(response("plan", "Planning")));
            }
            if token.as_deref() == Some("hits:a,b") {
                assert!(input.is_empty());
                return Err(Failure(ModelsErrorKind::InvalidContinuation));
            }
            if token.as_deref() == Some("plan") {
                assert!(input.is_empty());
                let state = other.agent_state(1.into()).await.unwrap().unwrap();
                other
                    .append_model_response(1.into(), state.latest_event.unwrap(), false, &search())
                    .await
                    .unwrap();
                return Ok(Chunk::Yield(response("lost", "stale")));
            }
            assert_eq!(token, None);
            assert_eq!(
                input,
                [
                    user("research"),
                    ModelInput::Assistant(provenance(), response("plan", "Planning").output),
                    ModelInput::Assistant(provenance(), search().output)
                ]
            );
            Ok(Chunk::ResponseEnd(response("done", "Rebuilt")))
        })
        .await;

        let events = history(&store).await;
        assert_eq!(
            events[1..],
            [
                EventPayload::ModelResponse(response("plan", "Planning")),
                EventPayload::ModelResponse(search()),
                EventPayload::ModelResponse(response("done", "Rebuilt")),
                EventPayload::TurnEnd(TurnEnd::Completed),
            ]
        );
    });
}

#[test]
fn interrupt_ends_the_turn_but_does_not_revoke_the_prefix() {
    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        create(&store).await;
        let client = &store;
        run(&store, |token, input| async move {
            match token.as_deref() {
                None => Ok(Chunk::Yield(search())),
                Some("hits:a,b") if input.is_empty() => {
                    let next = message(2, MessageMode::Queue, "new task");
                    client
                        .interrupt_agent("stop", 1.into(), false, Some(&next))
                        .await
                        .unwrap();
                    core::future::pending().await
                }
                Some("hits:a,b") => {
                    assert_eq!(input, [user("new task")]);
                    Ok(Chunk::ResponseEnd(response("done", "New answer")))
                }
                _ => unreachable!(),
            }
        })
        .await;

        let events = history(&store).await;
        assert_matches!(
            events.as_slice(),
            [
                EventPayload::Input(..),
                EventPayload::ModelResponse(_),
                EventPayload::TurnEnd(TurnEnd::Interrupted),
                EventPayload::Input(..),
                EventPayload::ModelResponse(_),
                EventPayload::TurnEnd(TurnEnd::Completed),
            ]
        );
    });
}

#[cfg(feature = "tool-access")]
#[test]
fn access_follows_the_driving_call_not_the_generation_or_turn() {
    use fleet_core::{ToolKey, ToolResult};
    use fleet_store::StoreError;

    futures_executor::block_on(async {
        let store = Store::memory().unwrap();
        create(&store).await;
        let scope = store.tool_access_scope(1.into(), "monitor".into());
        let error = scope.check_open().await.unwrap_err();
        assert_matches!(error, StoreError::ScopeClosed);

        run(&store, |token, input| async move {
            match token.as_deref() {
                None => {
                    let call = ToolCall {
                        id: "monitor".into(),
                        tool: ToolKey::Tool("monitor".into()),
                        is_async: true,
                        input: JsonObject::new(),
                    };
                    let mut step = response("watching", "Started");
                    step.output.push(ModelOutput::ToolCall(call));
                    Ok(Chunk::Yield(step))
                }
                Some("watching") => {
                    assert!(input.is_empty());
                    Ok(Chunk::ResponseEnd(response("done", "Done")))
                }
                _ => unreachable!(),
            }
        })
        .await;

        let events = history(&store).await;
        assert_matches!(events.as_slice(), [
            EventPayload::Input(..), EventPayload::ModelResponse(_),
            EventPayload::ModelResponse(answer), EventPayload::TurnEnd(TurnEnd::Completed),
        ] if *answer == response("done", "Done"));
        scope.check_open().await.unwrap();
        let output = ToolOutput {
            content: vec![],
            structured_content: None,
            is_error: false,
        };
        let result = ToolResult {
            call_id: "monitor".into(),
            output,
        };
        store.append_tool_result(1.into(), &result).await.unwrap();
        let error = scope.state().await.unwrap_err();
        assert_matches!(error, StoreError::ScopeClosed);
    });
}

// === Native provider ===

struct Native<F>(F);

#[derive(Debug)]
struct Failure(ModelsErrorKind);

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
}

impl<F, G> Models for Native<F>
where
    F: Fn(Option<String>, Vec<ModelInput>) -> G + Sync,
    G: Future<Output = Result<Chunk, Failure>> + Send,
{
    type Error = Failure;

    async fn get(&self, name: &ModelName) -> Result<Option<Model>, Failure> {
        Ok(Some(Model {
            name: name.clone(),
            context_window: 4096,
            compaction_threshold: 3000,
            extensions: JsonObject::new(),
        }))
    }

    fn generate(
        &self,
        _: &ModelContext,
        continuation: Option<&ModelContinuation>,
        input: &[ModelInput],
    ) -> impl Stream<Item = Result<Chunk, Failure>> + Send {
        let token = continuation.map(|c| {
            assert_eq!(c.provenance, provenance());
            c.token.clone()
        });
        stream::iter([
            Ok(Chunk::TextStart(0)),
            Ok(Chunk::TextDelta(0, "draft".into())),
        ])
        .chain(stream::once((self.0)(token, input.to_vec())))
    }

    async fn compact(
        &self,
        _: &ModelContext,
        continuation: Option<&ModelContinuation>,
        input: &[ModelInput],
        _: Option<&str>,
    ) -> Result<ModelCompactionResponse, Failure> {
        assert!(input.is_empty());
        let checkpoint = continuation.unwrap();
        let summary = ModelCompaction {
            content: Some("Search complete".into()),
            redacted_content: Some(checkpoint.token.clone()),
            attestation: None,
        };
        Ok(ModelCompactionResponse {
            input: vec![ModelInput::Compaction(
                checkpoint.provenance.clone(),
                summary,
            )],
            usage: search().usage,
        })
    }
}

// === Host ===

struct Host;

async fn run<G>(store: &Store, generate: impl Fn(Option<String>, Vec<ModelInput>) -> G + Sync)
where
    G: Future<Output = Result<Chunk, Failure>> + Send,
{
    fleet_core::run(Host, Host, store, Host, Native(generate), Host).await;
}

impl IdleHandler for Host {
    async fn on_idle(&self) {}
}

impl ErrorHandler for Host {
    fn handle_error<E: core::error::Error>(&self, error: E) -> impl Future<Output = ()> + Send {
        let message = format!("{error:?}");
        async move { panic!("{message}") }
    }

    fn handle_error_with_backoff<E: core::error::Error>(
        &self,
        error: E,
        retries: u32,
    ) -> impl Future<Output = ()> + Send {
        assert_eq!(retries, 0, "{error:?}");
        let source = error.source().unwrap().source().unwrap();
        assert_matches!(
            source.downcast_ref::<Failure>(),
            Some(Failure(ModelsErrorKind::Other))
        );
        core::future::ready(())
    }
}

impl Roles for Host {
    type Error = Infallible;

    async fn get(&self, name: &RoleName) -> Result<Option<Role>, Infallible> {
        let monitor = RoleTool {
            tool: Configured {
                name: "monitor".into(),
                config: JsonObject::new(),
            },
            is_hidden: false,
        };
        Ok(Some(Role {
            name: name.clone(),
            parameters: BTreeMap::new(),
            model: Configured {
                name: "native".into(),
                config: JsonObject::new(),
            },
            tools: BTreeMap::from([("monitor".into(), monitor)]),
            toolkits: BTreeMap::new(),
            system_prompt: String::new(),
            compaction: None,
            extensions: JsonObject::new(),
        }))
    }
}

impl Tools for Host {
    type Error = Infallible;

    async fn load(
        &self,
        _: &[ToolName],
        _: &[ToolkitName],
    ) -> Result<(Vec<Tool>, Vec<Toolkit>), Infallible> {
        let monitor = Tool {
            name: "monitor".into(),
            description: None,
            is_async: true,
            input_schema: JsonObject::new(),
            output_schema: None,
            extensions: JsonObject::new(),
        };
        Ok((vec![monitor], vec![]))
    }

    fn execute(
        &self,
        _: &ToolContext,
        _: bool,
        _: &JsonObject,
    ) -> impl Stream<Item = Result<ToolEvent, Infallible>> + Send {
        stream::iter([Ok(ToolEvent::Suspended(u64::MAX.into()))])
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
