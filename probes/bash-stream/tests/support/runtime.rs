//! A scripted model with one agent. Run real Fleet scheduling against real store records.

use super::{Background, LIMIT, Loss, Probe, text};
use fleet_core::*;
use futures_util::{Stream, StreamExt, TryStreamExt, stream};
use std::convert::Infallible;

fn configured<N: From<&'static str>>(name: &'static str) -> Configured<N> {
    Configured {
        name: name.into(),
        config: JsonObject::new(),
    }
}

impl Probe {
    pub async fn run(&self) -> Vec<EventPayload> {
        let agent = Agent {
            id: 1.into(),
            role: configured("runner"),
            extensions: JsonObject::new(),
        };
        let request = Message {
            id: 1.into(),
            mode: MessageMode::Queue,
            origin: MessageOrigin::Client,
            content: vec![ContentBlock::Text("test".into())],
        };
        self.store
            .create_agent("start", &agent, Some(&request))
            .await
            .unwrap();
        tokio::time::timeout(
            LIMIT * 2,
            fleet_core::run(self, self, &self.store, self, self, self),
        )
        .await
        .unwrap();
        self.history().await
    }

    pub async fn history(&self) -> Vec<EventPayload> {
        let mut events: Vec<_> = self
            .store
            .events(1.into(), u128::MAX.into(), None)
            .map_ok(|event| event.payload)
            .try_collect()
            .await
            .unwrap();
        events.reverse();
        events
    }

    fn step(&self, input: &[ModelInput]) -> ModelOutput {
        let mut call = ToolCall {
            id: "build".into(),
            tool: ToolKey::Tool("bash".into()),
            is_async: self.declared_async,
            input: JsonObject::new(),
        };
        if input.len() == 1 {
            return ModelOutput::ToolCall(call);
        }
        if let Some(ModelInput::ToolCallDetached(result)) = input.last()
            && matches!(self.loss, Loss::None)
            && !matches!(self.background, Background::After(_))
        {
            call.id = "follow".into();
            call.tool = ToolKey::Tool("follow".into());
            if matches!(self.background, Background::Prompt) {
                let ContentBlock::Text(snapshot) = &result.output.content[0] else {
                    unreachable!()
                };
                let (_, challenge) = snapshot.split_once("repeat ").unwrap();
                let token = challenge.strip_suffix("? ").unwrap();
                call.input
                    .insert("reply".into(), format!("{token}\n").into());
            } else if !self.cancel {
                // Only release the build once the model actually sees the preview.
                std::fs::write(self.workspace.path().join("go"), []).unwrap();
            }
            return ModelOutput::ToolCall(call);
        }
        ModelOutput::Text("ok".into())
    }
}

impl Tools for Probe {
    type Error = Infallible;
    async fn load(
        &self,
        names: &[ToolName],
        _: &[ToolkitName],
    ) -> Result<(Vec<Tool>, Vec<Toolkit>), Infallible> {
        Ok((
            names
                .iter()
                .map(|name| Tool {
                    name: name.clone(),
                    is_async: self.declared_async && name.as_ref() == "bash",
                    description: None,
                    input_schema: JsonObject::new(),
                    output_schema: None,
                    extensions: JsonObject::new(),
                })
                .collect(),
            vec![],
        ))
    }
    fn execute(
        &self,
        ctx: &ToolContext,
        retry: bool,
        input: &JsonObject,
    ) -> impl Stream<Item = Result<ToolEvent, Infallible>> + Send {
        stream::once(async move {
            match ctx.call_id.as_ref() {
                "build" => self.bash(ctx, retry).await,
                "follow" => {
                    self.follow_up(ctx, input.get("reply").and_then(JsonValue::as_str), retry)
                        .await
                }
                _ => unreachable!(),
            }
        })
        .flatten()
    }
    async fn interrupt(&self, ctx: &ToolContext, _: &JsonObject) -> Result<ToolOutput, Infallible> {
        let scope = self
            .store
            .tool_access_scope(ctx.agent_id, ctx.call_id.clone());
        if let Some(state) = scope.state().await.unwrap() {
            let id = std::str::from_utf8(&state).unwrap().lines().next().unwrap();
            self.workspace.cancel(id).await;
        }
        self.writer.lock().unwrap().take();
        Ok(text("interrupted", true))
    }
    async fn unknown_tool_output(
        &self,
        _: AgentId,
        _: &ToolCall,
    ) -> Result<ToolOutput, Infallible> {
        unreachable!()
    }
}

impl Models for Probe {
    type Error = Infallible;
    async fn get(&self, name: &ModelName) -> Result<Option<Model>, Infallible> {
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
        input: &[ModelInput],
    ) -> impl Stream<Item = Result<ModelResponseChunk, Infallible>> + Send {
        stream::iter([Ok(ModelResponseChunk::ResponseEnd(ModelResponse {
            output: vec![self.step(input)],
            usage: ModelUsage {
                input: 1,
                output: 1,
                context: 2,
                cache_read: 0,
                cache_write: 0,
            },
            provenance: ModelProvenance {
                provider_id: "test".into(),
                model_id: "script".into(),
            },
            continuation_token: None,
        }))])
    }
    async fn compact(
        &self,
        _: &ModelContext,
        _: Option<&ModelContinuation>,
        _: &[ModelInput],
        _: Option<&str>,
    ) -> Result<ModelCompactionResponse, Infallible> {
        unreachable!()
    }
}

impl Roles for Probe {
    type Error = Infallible;
    async fn get(&self, name: &RoleName) -> Result<Option<Role>, Infallible> {
        Ok(Some(Role {
            name: name.clone(),
            parameters: Default::default(),
            model: configured("script"),
            tools: ["bash", "follow"]
                .into_iter()
                .map(|name| {
                    (
                        name.into(),
                        RoleTool {
                            tool: configured(name),
                            is_hidden: false,
                        },
                    )
                })
                .collect(),
            toolkits: Default::default(),
            system_prompt: String::new(),
            compaction: None,
            extensions: JsonObject::new(),
        }))
    }
}

impl IdleHandler for Probe {
    async fn on_idle(&self) {}
}

impl ErrorHandler for Probe {
    fn handle_error<E: std::error::Error>(&self, error: E) -> impl Future<Output = ()> + Send {
        let message = format!("{error:?}");
        async move { panic!("{message}") }
    }
    fn handle_error_with_backoff<E: std::error::Error>(
        &self,
        error: E,
        retries: u32,
    ) -> impl Future<Output = ()> + Send {
        assert!(
            !matches!(self.loss, Loss::None) && retries <= 1,
            "{error:?}"
        );
        std::future::ready(())
    }
}
