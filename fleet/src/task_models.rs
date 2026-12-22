use core::{error::Error, fmt, pin::pin};
use fleet_core::{
    AgentId, ContentBlock, MessageOrigin, Model, ModelCompactionResponse, ModelContext,
    ModelContinuation, ModelInput, ModelName, ModelResponseChunk, Models, ModelsErrorKind,
    Recovery, ToolCallId,
};
use fleet_store::{Store, StoreError};
use futures_util::{Stream, StreamExt as _, future, stream};
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet, HashMap},
};
use tokio::sync::mpsc;

/// Models that are shown the task handles of the tool calls input came from.
///
/// A message from a tool call, and the result of a call whose detach comes earlier in the same
/// input, reach the model as user content from the call. The content is wrapped in
/// `<task_message task="...">` or `<task_result task="...">` and a closing element, naming the
/// task handles the call holds in order and separated by commas. A call without handles is not
/// named. Compactions that return wrapped input unchanged store it as it was given, except that
/// a late result without its detach stays a message from the call.
pub struct TaskModels<M> {
    models: M,
    store: Store,
}

/// An error returned by [`TaskModels`].
#[derive(Debug)]
pub enum TaskModelsError<E> {
    /// The model provider failed.
    Models(E),
    /// The task handles of the calls could not be read.
    Store(StoreError),
}

/// Content from a tool call that the model no longer waits for.
struct FromCall<'a> {
    element: &'static str,
    call_id: &'a ToolCallId,
    content: &'a [ContentBlock],
}

impl<M> TaskModels<M> {
    /// Wraps the models with the store that holds the task handles.
    pub const fn new(models: M, store: Store) -> Self {
        Self { models, store }
    }
}

impl FromCall<'_> {
    fn wrap(&self, handles: Option<&BTreeSet<String>>) -> ModelInput {
        let handles = handles
            .into_iter()
            .flatten()
            .map(|handle| {
                handle
                    .replace('&', "&amp;")
                    .replace('"', "&quot;")
                    .replace('<', "&lt;")
            })
            .collect::<Vec<_>>();
        let task = if handles.is_empty() {
            String::new()
        } else {
            format!(r#" task="{}""#, handles.join(", "))
        };
        let content = [
            vec![ContentBlock::Text(format!("<{}{task}>", self.element))],
            self.content.to_vec(),
            vec![ContentBlock::Text(format!("</{}>", self.element))],
        ]
        .concat();
        ModelInput::User(MessageOrigin::ToolCall(self.call_id.clone()), content)
    }
}

impl<M: Models<Error: Send> + Sync> Models for TaskModels<M> {
    type Error = TaskModelsError<M::Error>;

    async fn get(&self, name: &ModelName) -> Result<Option<Model>, Self::Error> {
        self.models.get(name).await.map_err(TaskModelsError::Models)
    }

    fn generate(
        &self,
        context: &ModelContext,
        continuation: Option<&ModelContinuation>,
        input: &[ModelInput],
    ) -> impl Stream<Item = Result<ModelResponseChunk, Self::Error>> + Send {
        let (sender, mut receiver) = mpsc::channel(1);
        let run = async move {
            let wrapped = match crate::task_models::wrap(&self.store, context.agent_id, input).await
            {
                Ok(wrapped) => wrapped,
                Err(error) => {
                    drop(sender.send(Err(TaskModelsError::Store(error))).await);
                    return;
                }
            };
            let input = crate::task_models::replace(input, &wrapped);
            let mut chunks = pin!(self.models.generate(context, continuation, &input));
            while let Some(chunk) = chunks.next().await {
                if sender
                    .send(chunk.map_err(TaskModelsError::Models))
                    .await
                    .is_err()
                {
                    return;
                }
            }
        };
        stream::select(
            stream::poll_fn(move |cx| receiver.poll_recv(cx)),
            stream::once(run).filter_map(|()| future::ready(None)),
        )
    }

    async fn compact(
        &self,
        context: &ModelContext,
        continuation: Option<&ModelContinuation>,
        input: &[ModelInput],
        instructions: Option<&str>,
    ) -> Result<ModelCompactionResponse, Self::Error> {
        let wrapped = crate::task_models::wrap(&self.store, context.agent_id, input)
            .await
            .map_err(TaskModelsError::Store)?;
        let mut response = self
            .models
            .compact(
                context,
                continuation,
                &crate::task_models::replace(input, &wrapped),
                instructions,
            )
            .await
            .map_err(TaskModelsError::Models)?;
        crate::task_models::unwrap(&mut response.input, input, &wrapped);
        Ok(response)
    }
}

impl<E: fmt::Display> fmt::Display for TaskModelsError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Models(error) => error.fmt(f),
            Self::Store(_) => f.write_str("could not read task handles"),
        }
    }
}

impl<E: Error + 'static> Error for TaskModelsError<E> {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Models(error) => error.source(),
            Self::Store(source) => Some(source),
        }
    }
}

impl<E: fleet_core::Error<ModelsErrorKind> + 'static> fleet_core::Error<ModelsErrorKind>
    for TaskModelsError<E>
{
    fn kind(&self) -> ModelsErrorKind {
        match self {
            Self::Models(error) => error.kind(),
            Self::Store(_) => ModelsErrorKind::Other,
        }
    }

    fn recovery(&self) -> Recovery {
        match self {
            Self::Models(error) => error.recovery(),
            Self::Store(_) => Recovery::Unknown,
        }
    }
}

/// Returns the wrapped form of each input from a tool call, by position.
async fn wrap(
    store: &Store,
    agent: AgentId,
    input: &[ModelInput],
) -> Result<Vec<Option<ModelInput>>, StoreError> {
    let mut detached = BTreeSet::new();
    let from_calls = input
        .iter()
        .map(|input| crate::task_models::from_call(input, &mut detached))
        .collect::<Vec<_>>();
    let calls = from_calls
        .iter()
        .flatten()
        .map(|from_call| from_call.call_id.clone())
        .collect::<BTreeSet<_>>();
    let handles = if calls.is_empty() {
        BTreeMap::new()
    } else {
        store.task_handles(agent, calls).await?
    };
    Ok(from_calls
        .into_iter()
        .map(|from_call| from_call.map(|from_call| from_call.wrap(handles.get(from_call.call_id))))
        .collect())
}

/// Returns the content of a message from a tool call, or of a late result.
///
/// A result is late when the call's detach comes earlier in the input.
fn from_call<'a>(
    input: &'a ModelInput,
    detached: &mut BTreeSet<&'a ToolCallId>,
) -> Option<FromCall<'a>> {
    match input {
        ModelInput::User(MessageOrigin::ToolCall(call_id), content) => Some(FromCall {
            element: "task_message",
            call_id,
            content,
        }),
        ModelInput::ToolCallDetached(result) => {
            detached.insert(&result.call_id);
            None
        }
        ModelInput::ToolResult(result) if detached.contains(&result.call_id) => Some(FromCall {
            element: "task_result",
            call_id: &result.call_id,
            content: &result.output.content,
        }),
        ModelInput::User(MessageOrigin::Client, _)
        | ModelInput::Assistant(..)
        | ModelInput::ToolResult(_)
        | ModelInput::Compaction(..)
        | ModelInput::TurnEnd(_) => None,
    }
}

/// Restores compacted input that is unchanged from its wrapped form.
///
/// A late result whose detach the compacted input leaves out stays a message from the call.
fn unwrap(compacted: &mut [ModelInput], input: &[ModelInput], wrapped: &[Option<ModelInput>]) {
    let originals = wrapped
        .iter()
        .zip(input)
        .filter_map(|(wrapped, original)| Some((wrapped.as_ref()?, original)))
        .collect::<HashMap<_, _>>();
    let mut detached = BTreeSet::new();
    for input in compacted {
        if let ModelInput::ToolCallDetached(result) = input {
            detached.insert(result.call_id.clone());
        } else if let Some(original) = originals.get(&*input) {
            *input = match original {
                ModelInput::ToolResult(result) if !detached.contains(&result.call_id) => {
                    ModelInput::User(
                        MessageOrigin::ToolCall(result.call_id.clone()),
                        result.output.content.clone(),
                    )
                }
                original => (*original).clone(),
            };
        }
    }
}

/// Replaces input with its wrapped form.
fn replace<'a>(input: &'a [ModelInput], wrapped: &[Option<ModelInput>]) -> Cow<'a, [ModelInput]> {
    if wrapped.iter().all(Option::is_none) {
        return Cow::Borrowed(input);
    }
    input
        .iter()
        .zip(wrapped)
        .map(|(input, wrapped)| wrapped.as_ref().unwrap_or(input).clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::convert::Infallible;
    use fleet_core::{
        Agent, ClientStore as _, Configured, JsonObject, Message, MessageMode, ModelCompaction,
        ModelOutput, ModelProvenance, ModelResponse, ModelUsage, RuntimeStore as _, ToolCall,
        ToolKey, ToolOutput, ToolResult,
    };
    use std::sync::Mutex;

    const USAGE: ModelUsage = ModelUsage {
        input: 1,
        output: 1,
        cache_read: 0,
        cache_write: 0,
        context: 2,
    };

    /// Records the input of each request and compacts input to all but its oldest item.
    #[derive(Default)]
    struct Recorder(Mutex<Vec<Vec<ModelInput>>>);

    impl Models for Recorder {
        type Error = Infallible;

        fn get(
            &self,
            _: &ModelName,
        ) -> impl Future<Output = Result<Option<Model>, Infallible>> + Send {
            future::ready(Ok(None))
        }

        fn generate(
            &self,
            _: &ModelContext,
            _: Option<&ModelContinuation>,
            input: &[ModelInput],
        ) -> impl Stream<Item = Result<ModelResponseChunk, Infallible>> + Send {
            self.0.lock().unwrap().push(input.to_vec());
            stream::empty()
        }

        fn compact(
            &self,
            _: &ModelContext,
            _: Option<&ModelContinuation>,
            input: &[ModelInput],
            _: Option<&str>,
        ) -> impl Future<Output = Result<ModelCompactionResponse, Infallible>> + Send {
            self.0.lock().unwrap().push(input.to_vec());
            future::ready(Ok(ModelCompactionResponse {
                input: input[1..].to_vec(),
                usage: USAGE,
            }))
        }
    }

    fn context() -> ModelContext {
        ModelContext {
            model: Configured {
                name: "model".into(),
                config: JsonObject::new(),
            },
            agent_id: 1.into(),
            system_prompt: String::new(),
            tools: Vec::new(),
            role_extensions: JsonObject::new(),
        }
    }

    fn text(text: &str) -> ContentBlock {
        ContentBlock::Text(text.into())
    }

    fn message(call_id: &str, content: &[&str]) -> ModelInput {
        let content = content.iter().map(|content| text(content)).collect();
        ModelInput::User(MessageOrigin::ToolCall(call_id.into()), content)
    }

    fn result(call_id: &str, content: &str) -> ToolResult {
        ToolResult {
            call_id: call_id.into(),
            output: ToolOutput {
                content: vec![text(content)],
                structured_content: None,
                is_error: false,
            },
        }
    }

    /// Creates agent 1 with a response that makes the calls, and binds their handles.
    async fn agent(store: &Store, calls: &[(&str, &[&str])]) {
        let agent = Agent {
            id: 1.into(),
            role: Configured {
                name: "assistant".into(),
                config: JsonObject::new(),
            },
            extensions: JsonObject::new(),
        };
        let message = Message {
            id: 1.into(),
            origin: MessageOrigin::Client,
            mode: MessageMode::Queue,
            content: vec![text("Hello")],
        };
        let response = ModelResponse {
            output: calls
                .iter()
                .map(|(id, _)| {
                    ModelOutput::ToolCall(ToolCall {
                        id: (*id).into(),
                        tool: ToolKey::Tool("run".into()),
                        is_async: false,
                        input: JsonObject::new(),
                    })
                })
                .collect(),
            usage: USAGE,
            provenance: ModelProvenance {
                provider_id: "provider".into(),
                model_id: "model".into(),
            },
            continuation_token: None,
        };
        store
            .create_agent("create", &agent, Some(&message))
            .await
            .unwrap();
        store.consume_messages(agent.id, None, true).await.unwrap();
        store
            .append_model_response(agent.id, 0.into(), false, &response)
            .await
            .unwrap();
        for (id, handles) in calls {
            for handle in *handles {
                let access = store.tool_call_access(agent.id, (*id).into());
                access.bind(handle).await.unwrap();
            }
        }
    }

    async fn generate(models: &TaskModels<&Recorder>, input: &[ModelInput]) -> Vec<ModelInput> {
        let context = context();
        let chunks = models.generate(&context, None, input);
        assert_eq!(chunks.collect::<Vec<_>>().await.len(), 0);
        models.models.0.lock().unwrap().pop().unwrap()
    }

    fn run(test: impl AsyncFnOnce(&Store, &TaskModels<&Recorder>)) {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(async {
                let store = Store::memory().unwrap();
                let recorder = Recorder::default();
                test(&store, &TaskModels::new(&recorder, store.clone())).await;
            });
    }

    #[test]
    fn messages_from_calls_name_their_tasks() {
        run(async |store, models| {
            agent(
                store,
                &[
                    ("monitor", &["slack-prs"]),
                    ("build", &["lint", "build"]),
                    ("probe", &[]),
                    ("quote", &[r#"say "a<b" & c"#]),
                ],
            )
            .await;
            let client = ModelInput::User(MessageOrigin::Client, vec![text("Hi")]);
            let input = [
                client.clone(),
                message("monitor", &["New pull request."]),
                message("build", &["Failed."]),
                message("probe", &["Up."]),
                message("quote", &["Said."]),
            ];

            let input = generate(models, &input).await;

            assert_eq!(
                input,
                [
                    client,
                    message(
                        "monitor",
                        &[
                            r#"<task_message task="slack-prs">"#,
                            "New pull request.",
                            "</task_message>",
                        ],
                    ),
                    message(
                        "build",
                        &[
                            r#"<task_message task="build, lint">"#,
                            "Failed.",
                            "</task_message>",
                        ],
                    ),
                    message("probe", &["<task_message>", "Up.", "</task_message>"]),
                    message(
                        "quote",
                        &[
                            r#"<task_message task="say &quot;a&lt;b&quot; &amp; c">"#,
                            "Said.",
                            "</task_message>",
                        ],
                    ),
                ]
            );
        });
    }

    #[test]
    fn input_from_unknown_calls_is_not_named() {
        run(async |store, models| {
            agent(store, &[]).await;
            let input = [message("unknown", &["Up."])];

            let input = generate(models, &input).await;

            assert_eq!(
                input,
                [message(
                    "unknown",
                    &["<task_message>", "Up.", "</task_message>"]
                )]
            );
        });
    }

    #[test]
    fn late_results_name_their_tasks() {
        run(async |store, models| {
            agent(store, &[("build", &["build"]), ("index", &["index"])]).await;
            for result in [result("index", "Indexed."), result("build", "Built.")] {
                store.append_tool_result(1.into(), &result).await.unwrap();
            }
            let input = [
                ModelInput::ToolCallDetached(result("build", "Building.")),
                ModelInput::ToolResult(result("index", "Indexed.")),
                ModelInput::ToolResult(result("build", "Built.")),
            ];

            let wrapped = generate(models, &input).await;

            assert_eq!(
                wrapped,
                [
                    ModelInput::ToolCallDetached(result("build", "Building.")),
                    ModelInput::ToolResult(result("index", "Indexed.")),
                    message(
                        "build",
                        &[r#"<task_result task="build">"#, "Built.", "</task_result>"],
                    ),
                ]
            );
        });
    }

    #[test]
    fn messages_are_shown_the_same_once_their_call_resolves() {
        run(async |store, models| {
            agent(store, &[("monitor", &["slack-prs"])]).await;
            let input = [message("monitor", &["New pull request."])];

            let before = generate(models, &input).await;
            store
                .append_tool_result(1.into(), &result("monitor", "Stopped."))
                .await
                .unwrap();
            let after = generate(models, &input).await;

            assert_eq!(before, after);
        });
    }

    #[test]
    fn compactions_keep_input_from_calls_as_sent() {
        run(async |store, models| {
            agent(store, &[("monitor", &["slack-prs"]), ("build", &["build"])]).await;
            let input = [
                ModelInput::User(MessageOrigin::Client, vec![text("Hi")]),
                message("monitor", &["New pull request."]),
                ModelInput::ToolCallDetached(result("build", "Building.")),
                ModelInput::ToolResult(result("build", "Built.")),
            ];
            let compaction = ModelInput::Compaction(
                ModelProvenance {
                    provider_id: "provider".into(),
                    model_id: "model".into(),
                },
                ModelCompaction {
                    content: Some("Summary.".into()),
                    redacted_content: None,
                    attestation: None,
                },
            );

            let compacted = models
                .compact(&context(), None, &input, None)
                .await
                .unwrap();
            let seen = models.models.0.lock().unwrap().pop().unwrap();
            let later = [[compaction.clone()].as_slice(), &compacted.input].concat();
            let later = generate(models, &later).await;

            assert_eq!(compacted.input, input[1..]);
            assert_eq!(
                seen[1..],
                [
                    message(
                        "monitor",
                        &[
                            r#"<task_message task="slack-prs">"#,
                            "New pull request.",
                            "</task_message>",
                        ],
                    ),
                    ModelInput::ToolCallDetached(result("build", "Building.")),
                    message(
                        "build",
                        &[r#"<task_result task="build">"#, "Built.", "</task_result>"],
                    ),
                ]
            );
            assert_eq!(later, [[compaction].as_slice(), &seen[1..]].concat());
        });
    }

    #[test]
    fn compacted_late_results_without_their_detach_become_messages() {
        run(async |store, models| {
            agent(store, &[("build", &["build"])]).await;
            let input = [
                ModelInput::ToolCallDetached(result("build", "Building.")),
                ModelInput::ToolResult(result("build", "Built.")),
            ];

            let compacted = models
                .compact(&context(), None, &input, None)
                .await
                .unwrap();
            let later = generate(models, &compacted.input).await;

            assert_eq!(compacted.input, [message("build", &["Built."])]);
            assert_eq!(
                later,
                [message(
                    "build",
                    &[
                        r#"<task_message task="build">"#,
                        "Built.",
                        "</task_message>"
                    ],
                )]
            );
        });
    }
}
