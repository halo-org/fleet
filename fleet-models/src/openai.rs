mod api;
mod citations;
mod client;
mod compaction;
mod decoder;
mod inline;
mod input;
mod video;

use self::{
    client::{Client, Events, Operation, RequestScope},
    decoder::{Decoder, Step},
};
use crate::{Credentials, Http, OpenAiError, ToolNameRules, ToolNames};
use fleet_core::{
    Model, ModelCompactionResponse, ModelContext, ModelContinuation, ModelInput, ModelName,
    ModelProvenance, ModelResponseChunk, Models, ModelsErrorKind, Recovery, Timestamp,
};
use fleet_kit::{Blobs, NoBlobs};
use futures_util::{Stream, StreamExt as _, future::Either, stream};
use serde::Deserialize as _;

const MAX_CONTINUATIONS: u8 = 8;

/// The Responses API's rules for function names.
const FUNCTION_NAMES: ToolNameRules = ToolNameRules {
    allowed: |char| char.is_ascii_alphanumeric() || matches!(char, '_' | '-'),
    max_chars: 64,
};

/// Configuration for an [`OpenAiModels`] provider.
#[derive(Debug, Clone)]
pub struct OpenAiConfig {
    /// The API base URL, including its path prefix.
    pub base_url: String,
    /// The identity used to recognize this provider's saved state.
    ///
    /// Use a distinct ID for endpoints or accounts that cannot share saved state.
    pub provider_id: String,
    /// The models available through this provider.
    pub models: Vec<Model>,
    /// Whether to store responses and return continuation tokens.
    /// Native video and persistent reasoning requests use stateless replay.
    ///
    /// Stored responses retain input messages across turns. In this mode the role
    /// prompt uses request-scoped instructions so edits replace the previous prompt.
    pub store: bool,
}

impl Default for OpenAiConfig {
    fn default() -> Self {
        Self {
            base_url: "https://api.openai.com/v1".into(),
            provider_id: "openai".into(),
            models: Vec::new(),
            store: false,
        }
    }
}

/// A model provider backed by the [OpenAI Responses API](https://developers.openai.com/api/docs/guides/text).
///
/// Model config accepts optional `effort` and `speed` strings. These select the
/// reasoning effort and service tier. Missing or null values leave them unset.
/// [`Self::chatgpt`] rejects service tier overrides.
/// Reasoning summaries are always requested. On the API service, Astra accepts
/// `persistent` instead of a fixed effort for a 24-hour reasoning window.
/// The optional `tools` array accepts `web_search` tool definitions.
/// Missing, null or empty `tools` disables web search. With [`Self::with_media`],
/// Astra on the API service also receives `video_read` independently of this setting.
///
/// Fleet tools are offered as functions named by [`ToolNames`]. Function names may contain only
/// ASCII letters, digits, `_` and `-`, and at most 64 characters. A request whose tools would share
/// a function name is rejected.
///
/// Commentary and token limit continuations are handled within each response.
/// Compaction retains provider state for later requests. It uses the standalone
/// compaction endpoint for the API and a streamed checkpoint for [`Self::chatgpt`]
/// and [`Self::codex`].
pub struct OpenAiModels<H, C, B = NoBlobs> {
    blobs: B,
    media: Option<Box<dyn video::Processor>>,
    client: Client<H, C>,
    config: OpenAiConfig,
    service: Service,
}

#[derive(Clone, Copy)]
enum Service {
    Api,
    ChatGpt,
    Codex,
}

struct ResponseStream<'a> {
    request: api::Request,
    scope: RequestScope,
    decoder: Decoder<'a>,
    events: Option<Events>,
    video_rounds: u8,
    continuations: u8,
    done: bool,
    prepared: bool,
}

impl<H, C> OpenAiModels<H, C> {
    /// Creates a model provider.
    ///
    /// # Errors
    ///
    /// Returns an error when the base URL is invalid.
    pub fn new(http: H, credentials: C, config: OpenAiConfig) -> Result<Self, OpenAiError> {
        let client = Client::new(http, credentials, &config.base_url)?;
        Ok(Self {
            client,
            config,
            service: Service::Api,
            blobs: NoBlobs,
            media: None,
        })
    }

    /// Creates a stateless provider for [Sign in with ChatGPT](https://developers.openai.com/siwc/token-sharing-open-source/).
    ///
    /// Credentials supply the OAuth access token as a bearer token.
    /// Saved state uses `chatgpt:` followed by the provider ID.
    ///
    /// # Errors
    ///
    /// Returns an error when the Responses endpoint cannot be constructed.
    pub fn chatgpt(
        http: H,
        credentials: C,
        provider_id: &str,
        models: Vec<Model>,
    ) -> Result<Self, OpenAiError> {
        let config = OpenAiConfig {
            provider_id: format!("chatgpt:{provider_id}"),
            models,
            ..OpenAiConfig::default()
        };
        Ok(Self {
            service: Service::ChatGpt,
            ..Self::new(http, credentials, config)?
        })
    }

    /// Creates a stateless Codex provider with a stable session per agent.
    ///
    /// Credentials supply the bearer token and `ChatGPT-Account-Id` header.
    /// Saved state uses `codex:` followed by the provider ID.
    ///
    /// # Errors
    ///
    /// Returns an error when the Codex endpoint cannot be constructed.
    pub fn codex(
        http: H,
        credentials: C,
        provider_id: &str,
        models: Vec<Model>,
    ) -> Result<Self, OpenAiError> {
        let config = OpenAiConfig {
            base_url: "https://chatgpt.com/backend-api/codex".into(),
            provider_id: format!("codex:{provider_id}"),
            models,
            store: false,
        };
        Ok(Self {
            service: Service::Codex,
            ..Self::new(http, credentials, config)?
        })
    }
}

impl<H, C, B> OpenAiModels<H, C, B> {
    /// The HTTP endpoint prefix that receives the provider's credentials.
    #[must_use]
    pub fn base_url(&self) -> &str {
        &self.config.base_url
    }

    /// Supplies the current time, so that rate limited requests can report when to retry.
    ///
    /// Without a clock, `Retry-After` headers and usage limit reset times are ignored.
    #[must_use]
    pub fn with_clock(self, now: fn() -> Timestamp) -> Self {
        Self {
            client: self.client.with_clock(now),
            ..self
        }
    }

    /// Supplies a processor authorized for the same attachments as the blob provider.
    #[must_use]
    pub fn with_media(mut self, media: impl fleet_kit::Media + Send + Sync + 'static) -> Self {
        self.media = Some(Box::new(media));
        self
    }

    /// Supplies access to immutable attachments.
    #[must_use]
    pub fn with_blobs<N>(self, blobs: N) -> OpenAiModels<H, C, N> {
        OpenAiModels {
            client: self.client,
            config: self.config,
            service: self.service,
            blobs,
            media: self.media,
        }
    }

    fn provenance(&self, context: &ModelContext) -> ModelProvenance {
        ModelProvenance {
            provider_id: self.config.provider_id.clone(),
            model_id: context.model.name.to_string(),
        }
    }

    fn scope(
        &self,
        operation: Operation,
        context: &ModelContext,
        continuation: Option<&ModelContinuation>,
        input: &[ModelInput],
    ) -> RequestScope {
        RequestScope {
            operation,
            service: self.service,
            agent_id: context.agent_id,
            continuation: continuation.is_some(),
            compaction: input
                .iter()
                .any(|input| matches!(input, ModelInput::Compaction(_, _))),
        }
    }

    fn continuation(
        &self,
        context: &ModelContext,
        continuation: Option<&ModelContinuation>,
        store: bool,
    ) -> Result<Option<String>, OpenAiError> {
        continuation
            .map(|continuation| {
                if !store
                    || continuation.provenance != self.provenance(context)
                    || continuation.token.is_empty()
                {
                    return Err(OpenAiError::new(
                        ModelsErrorKind::InvalidContinuation,
                        "continuation is incompatible with this model",
                    ));
                }
                Ok(continuation.token.clone())
            })
            .transpose()
    }

    fn request(
        &self,
        context: &ModelContext,
        continuation: Option<&ModelContinuation>,
        input: &[ModelInput],
    ) -> Result<(api::Request, ToolNames), OpenAiError> {
        let config = api::Config::deserialize(&context.model.config)
            .map_err(|error| OpenAiError::source("invalid OpenAI model config", error))?;
        let model = context.model.name.as_ref();
        let astra = model == "gpt-6.3-astra" || model.starts_with("gpt-6.3-astra-");
        let reasoning = api::Reasoning::new(config.effort);
        let persistent = reasoning.is_persistent();
        if persistent && !(astra && matches!(self.service, Service::Api)) {
            return Err(OpenAiError::new(
                ModelsErrorKind::Other,
                "persistent reasoning requires GPT-6.3 Astra on the OpenAI API service",
            )
            .with_recovery(Recovery::Never));
        }
        if matches!(self.service, Service::ChatGpt) && config.speed.is_some() {
            return Err(OpenAiError::new(
                ModelsErrorKind::Other,
                "ChatGPT does not support a speed override. Omit speed",
            )
            .with_recovery(Recovery::Never));
        }
        let store = self.config.store && !persistent;
        let previous_response_id = self.continuation(context, continuation, store)?;
        let names = ToolNames::new(FUNCTION_NAMES, context.tools.iter().map(|tool| &tool.key))
            .map_err(|error| OpenAiError::rejected("conflicting tool names", error))?;
        let prompt = (!context.system_prompt.is_empty()).then_some(context.system_prompt.as_str());
        let (developer, instructions) = if store {
            (None, prompt.map(str::to_owned))
        } else {
            (prompt, None)
        };
        let prompt_cache_key = match self.service {
            Service::Api | Service::ChatGpt => None,
            Service::Codex => Some(context.agent_id.to_string()),
        };
        let recordings = match self.service {
            Service::Api if astra && self.media.is_some() => input::Recordings::AudioAndVideo,
            Service::Api | Service::Codex if astra => input::Recordings::Audio,
            _ => input::Recordings::ByReference,
        };
        let input = input::encode(
            input::Format {
                service: self.service,
                recordings,
                persistent,
            },
            developer,
            continuation,
            input,
            &self.provenance(context),
            &names,
        )?;
        let mut tools: Vec<_> = context
            .tools
            .iter()
            .map(|tool| api::FunctionTool {
                r#type: "function",
                name: names.name(&tool.key),
                description: tool.description.clone(),
                parameters: tool.input_schema.clone().into(),
                strict: false,
                r#async: tool.is_async,
            })
            .map(api::Tool::Function)
            .chain(config.tools.into_iter().flatten().map(api::Tool::Provider))
            .collect();
        if matches!(recordings, input::Recordings::AudioAndVideo) {
            tools.push(api::Tool::VideoRead {
                r#type: "video_read",
                execution: "client",
            });
        }
        if persistent {
            tools.push(api::Tool::Clock { r#type: "clock" });
        }

        let request = api::Request {
            model: context.model.name.to_string(),
            instructions,
            prompt_cache_key,
            input,
            tools,
            reasoning,
            service_tier: config.speed,
            previous_response_id,
            store,
            stream: true,
            include: ["reasoning.encrypted_content"],
        };
        Ok((request, names))
    }
}

impl<H, C, B> Models for OpenAiModels<H, C, B>
where
    B: Blobs + Sync,
    B::Error: Send + Sync,
    H: Http + Sync,
    C: Credentials + Sync,
{
    type Error = OpenAiError;

    fn get(
        &self,
        name: &ModelName,
    ) -> impl Future<Output = Result<Option<Model>, Self::Error>> + Send {
        core::future::ready(Ok(self
            .config
            .models
            .iter()
            .find(|model| model.name == *name)
            .cloned()))
    }

    fn generate(
        &self,
        context: &ModelContext,
        continuation: Option<&ModelContinuation>,
        input: &[ModelInput],
    ) -> impl Stream<Item = Result<ModelResponseChunk, Self::Error>> + Send {
        let (request, names) = match self.request(context, continuation, input) {
            Ok(request) => request,
            Err(error) => return Either::Right(stream::iter([Err(error)])),
        };
        let state = ResponseStream {
            scope: self.scope(Operation::Generate, context, continuation, input),
            decoder: Decoder::new(
                &context.tools,
                names,
                self.provenance(context),
                request.store,
            ),
            events: None,
            video_rounds: 0,
            request,
            continuations: 0,
            done: false,
            prepared: false,
        };

        Either::Left(stream::unfold(state, move |mut state| async move {
            if state.done {
                return None;
            }
            if !state.prepared {
                match video::resolve(&mut state.request, &self.blobs, self.media.as_deref()).await {
                    Ok(prepared) => state.decoder.set_videos(prepared.videos),
                    Err(error) => {
                        state.done = true;
                        return Some((Err(error), state));
                    }
                }
                state.prepared = true;
            }
            let result = state
                .next(&self.client, self.media.as_deref())
                .await
                .or_else(|error| state.decoder.refusal(error));
            state.done = matches!(
                result,
                Err(_) | Ok(ModelResponseChunk::ResponseEnd(_) | ModelResponseChunk::Refused(_))
            );
            Some((result, state))
        }))
    }

    async fn compact(
        &self,
        context: &ModelContext,
        continuation: Option<&ModelContinuation>,
        input: &[ModelInput],
        instructions: Option<&str>,
    ) -> Result<ModelCompactionResponse, Self::Error> {
        let (request, _) = self.request(context, continuation, input)?;
        compaction::compact(
            self,
            context,
            request,
            instructions,
            self.scope(Operation::Compact, context, continuation, input),
        )
        .await
    }
}

impl ResponseStream<'_> {
    async fn next<H: Http + Sync, C: Credentials + Sync>(
        &mut self,
        client: &Client<H, C>,
        media: Option<&dyn video::Processor>,
    ) -> Result<ModelResponseChunk, OpenAiError> {
        loop {
            let events = match &mut self.events {
                Some(events) => events,
                slot @ None => slot.insert(client.events(&self.request, self.scope).await?),
            };
            let event = events.next().await.ok_or_else(|| {
                OpenAiError::new(
                    ModelsErrorKind::Other,
                    "model response ended before completion",
                )
            })??;
            match self.decoder.decode(event, media).await? {
                Step::Chunk(chunk) => return Ok(chunk),
                Step::Skip => {}
                step @ (Step::Continue | Step::Video) => {
                    let (count, limit) = if matches!(step, Step::Video) {
                        (&mut self.video_rounds, 32)
                    } else {
                        (&mut self.continuations, MAX_CONTINUATIONS)
                    };
                    if *count == limit {
                        return Err(OpenAiError::new(
                            ModelsErrorKind::Other,
                            "model response exceeded its continuation limit",
                        ));
                    }
                    *count = count.saturating_add(1);
                    self.request.input.extend(self.decoder.continuation()?);
                    self.events = None;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    mod chatgpt;
    mod media;
    mod persistent;
    use super::{OpenAiConfig, OpenAiModels};
    use crate::{ApiKey, Credentials, Http};
    use bytes::Bytes;
    use core::{assert_matches, convert::Infallible, fmt::Write as _, future::Future};
    use fleet_core::{
        Configured, ContentBlock, Error as _, JsonObject, MessageOrigin, Model, ModelCompaction,
        ModelContext, ModelContinuation, ModelInput, ModelOutput, ModelProvenance,
        ModelProviderToolCall, ModelReasoning, ModelResponse, ModelResponseChunk, ModelTool,
        ModelUsage, Models as _, ModelsErrorKind, Recovery, Timestamp, ToolCall, ToolKey,
        ToolOutput, ToolResult,
    };
    use futures_util::{StreamExt as _, TryStreamExt as _, stream};
    use http::{HeaderMap, HeaderValue, Request, Response, StatusCode, header};
    use serde_json::{Value, json};
    use std::{
        collections::VecDeque,
        io,
        sync::{Arc, Mutex},
    };

    type Body = stream::Iter<std::vec::IntoIter<Result<Bytes, io::Error>>>;

    #[derive(Clone, Default)]
    struct TestHttp(Arc<Mutex<HttpState>>);

    #[derive(Default)]
    struct HttpState {
        responses: VecDeque<Response<Body>>,
        requests: Vec<Request<Bytes>>,
    }

    impl TestHttp {
        fn new(responses: impl IntoIterator<Item = Response<Body>>) -> Self {
            Self(Arc::new(Mutex::new(HttpState {
                responses: responses.into_iter().collect(),
                requests: Vec::new(),
            })))
        }

        fn requests(&self) -> Vec<Request<Bytes>> {
            self.0.lock().unwrap().requests.clone()
        }
    }

    impl Http for TestHttp {
        type Error = io::Error;
        type Body = Body;

        fn send(
            &self,
            request: Request<Bytes>,
        ) -> impl Future<Output = Result<Response<Self::Body>, Self::Error>> + Send {
            let mut state = self.0.lock().unwrap();
            state.requests.push(request);
            core::future::ready(Ok(state.responses.pop_front().unwrap()))
        }
    }

    fn context() -> ModelContext {
        ModelContext {
            model: Configured {
                name: "test-model".into(),
                config: JsonObject::new(),
            },
            agent_id: 1.into(),
            system_prompt: String::new(),
            tools: Vec::new(),
            role_extensions: JsonObject::new(),
        }
    }

    fn context_with_prompt() -> ModelContext {
        ModelContext {
            system_prompt: "Be helpful.".into(),
            ..context()
        }
    }

    fn models(http: TestHttp) -> OpenAiModels<TestHttp, ApiKey> {
        OpenAiModels::new(
            http,
            ApiKey::new("test-key").unwrap(),
            OpenAiConfig::default(),
        )
        .unwrap()
    }

    fn chatgpt(http: TestHttp) -> OpenAiModels<TestHttp, ApiKey> {
        OpenAiModels::chatgpt(
            http,
            ApiKey::new("test-token").unwrap(),
            "openai",
            Vec::new(),
        )
        .unwrap()
    }

    fn codex(http: TestHttp) -> OpenAiModels<TestHttp, ApiKey> {
        OpenAiModels::codex(
            http,
            ApiKey::new("test-token").unwrap(),
            "openai",
            Vec::new(),
        )
        .unwrap()
    }

    fn message(text: &str, phase: Option<&str>) -> Value {
        json!({
            "type": "message",
            "role": "assistant",
            "status": "completed",
            "phase": phase,
            "content": [{
                "type": "output_text",
                "text": text,
            }],
        })
    }

    fn response(output: &[Value], incomplete: bool) -> Response<Body> {
        let mut events = Vec::new();
        for (index, item) in output.iter().enumerate() {
            events.push(json!({
                "type": "response.output_item.added",
                "output_index": index,
                "item": item,
            }));
            if item["type"] == "message" {
                events.push(json!({
                    "type": "response.output_text.delta",
                    "output_index": index,
                    "delta": item["content"][0]["text"],
                }));
            }
            events.push(json!({
                "type": "response.output_item.done",
                "output_index": index,
                "item": item,
            }));
        }
        events.push(json!({
            "type": if incomplete { "response.incomplete" } else { "response.completed" },
            "response": {
                "id": "resp_test",
                "output": output,
                "incomplete_details": {
                    "reason": "max_output_tokens",
                },
                "usage": {
                    "input_tokens": 8,
                    "output_tokens": 3,
                    "input_tokens_details": {
                        "cached_tokens": 4,
                        "cache_write_tokens": 2,
                    },
                },
            },
        }));
        sse(&events)
    }

    fn sse(events: &[Value]) -> Response<Body> {
        let mut text = String::from(": keepalive\r\n\r\n");
        for event in events {
            write!(text, "data: {event}\r\n\r\n").unwrap();
        }
        let chunks = text
            .as_bytes()
            .chunks(7)
            .map(|chunk| Ok(Bytes::copy_from_slice(chunk)))
            .collect::<Vec<_>>();
        Response::builder()
            .header(header::CONTENT_TYPE, "text/event-stream")
            .body(stream::iter(chunks))
            .unwrap()
    }

    fn json_response(status: StatusCode, body: &Value) -> Response<Body> {
        Response::builder()
            .status(status)
            .header(header::CONTENT_TYPE, "application/json")
            .header("x-request-id", "request-test")
            .body(stream::iter(vec![Ok(Bytes::from(body.to_string()))]))
            .unwrap()
    }

    #[test]
    fn get_returns_configured_metadata() {
        let model = Model {
            name: "test-model".into(),
            context_window: 100_000,
            compaction_threshold: Some(80_000),
            extensions: JsonObject::new(),
        };
        let config = OpenAiConfig {
            models: vec![model.clone()],
            ..Default::default()
        };
        let models = OpenAiModels::new(TestHttp::default(), HeaderMap::new(), config).unwrap();

        let loaded = futures_executor::block_on(models.get(&model.name))
            .unwrap()
            .unwrap();
        assert_eq!(loaded, model);

        let missing = futures_executor::block_on(models.get(&"missing".into())).unwrap();
        assert_eq!(missing, None);
    }

    #[test]
    fn request_leaves_missing_and_null_options_unset() {
        let models = models(TestHttp::default());
        let mut context = context();

        for config in [
            json!({}),
            json!({
                "effort": null,
                "speed": null,
                "tools": null,
            }),
            json!({
                "tools": [],
            }),
        ] {
            context.model.config = serde_json::from_value(config).unwrap();
            let (request, _) = models.request(&context, None, &[]).unwrap();
            let request = serde_json::to_value(request).unwrap();
            assert_eq!(
                request["reasoning"],
                json!({
                    "summary": "auto",
                })
            );
            assert_eq!(request.get("service_tier"), None);
            assert_eq!(request.get("tools"), None);
        }

        context.model.config = serde_json::from_value(json!({
            "effort": "high",
            "speed": "priority",
        }))
        .unwrap();
        let (request, _) = models.request(&context, None, &[]).unwrap();
        let request = serde_json::to_value(request).unwrap();
        assert_eq!(
            request["reasoning"],
            json!({
                "effort": "high",
                "summary": "auto",
            })
        );
        assert_eq!(request["service_tier"], "priority");
    }

    #[test]
    fn request_marks_only_the_shared_api_prefix_on_supported_models() {
        let api = models(TestHttp::default());
        let codex = codex(TestHttp::default());
        let mut context = context_with_prompt();
        let input = [
            ModelInput::TurnEnd(fleet_core::TurnEnd::Interrupted),
            ModelInput::User(
                MessageOrigin::Client,
                vec![ContentBlock::Text("Help.".into())],
            ),
        ];
        for model in ["gpt-5.6", "gpt-6.1-sol"] {
            context.model.name = model.into();
            let (request, _) = api.request(&context, None, &input).unwrap();
            let request = serde_json::to_value(request).unwrap();
            assert_eq!(
                request["input"],
                json!([
                    {
                        "type": "message",
                        "role": "developer",
                        "content": [{
                            "type": "input_text",
                            "text": "Be helpful.",
                            "prompt_cache_breakpoint": { "mode": "explicit" },
                        }],
                    },
                    {
                        "type": "message",
                        "role": "user",
                        "content": [{ "type": "input_text", "text": "Help." }],
                    },
                ])
            );
            assert!(request.get("instructions").is_none());
            assert!(request.get("prompt_cache_key").is_none());
        }

        let (request, _) = codex.request(&context, None, &input).unwrap();
        assert_eq!(request.input.len(), 2);
        assert_eq!(request.input[0]["content"], "Be helpful.");
        context.model.name = "gpt-5.5".into();
        let (request, _) = api.request(&context, None, &input).unwrap();
        assert_eq!(request.input[0]["content"], "Be helpful.");
    }

    #[test]
    fn request_combines_function_and_provider_tools() {
        let models = models(TestHttp::default());
        let mut context = context();
        context.tools.push(ModelTool {
            key: ToolKey::Tool("read".into()),
            description: None,
            is_async: false,
            input_schema: JsonObject::new(),
        });
        let tools = json!([{
            "type": "web_search",
            "search_context_size": "low",
            "filters": {
                "allowed_domains": ["example.com"],
            },
        }]);
        context.model.config.insert("tools".into(), tools.clone());

        let (request, _) = models.request(&context, None, &[]).unwrap();
        let request = serde_json::to_value(request).unwrap();
        assert_eq!(request["tools"].as_array().unwrap().len(), 2);
        assert_eq!(request["tools"][0]["type"], "function");
        assert_eq!(request["tools"][0]["name"], "read");
        assert_eq!(request["tools"][1], tools[0]);
    }

    #[test]
    fn request_marks_async_function_tools() {
        let models = models(TestHttp::default());
        let mut context = context();
        for (name, is_async) in [("read", false), ("build", true)] {
            context.tools.push(ModelTool {
                key: ToolKey::Tool(name.into()),
                description: None,
                is_async,
                input_schema: JsonObject::new(),
            });
        }

        let (request, _) = models.request(&context, None, &[]).unwrap();
        let request = serde_json::to_value(request).unwrap();
        assert_eq!(
            request["tools"],
            json!([
                {
                    "type": "function",
                    "name": "read",
                    "parameters": {},
                    "strict": false,
                },
                {
                    "type": "function",
                    "name": "build",
                    "parameters": {},
                    "strict": false,
                    "async": true,
                },
            ])
        );
    }

    #[test]
    fn tool_end_preserves_the_result_before_the_next_request() {
        let context = context();
        for provider in [models(TestHttp::default()), codex(TestHttp::default())] {
            let input = [
                ModelInput::Assistant(
                    provider.provenance(&context),
                    vec![ModelOutput::ToolCall(ToolCall {
                        id: "call-run".into(),
                        tool: ToolKey::Tool("run".into()),
                        is_async: false,
                        input: JsonObject::new(),
                    })],
                ),
                ModelInput::ToolResult(ToolResult {
                    call_id: "call-run".into(),
                    output: ToolOutput {
                        content: vec![ContentBlock::Text("Done".into())],
                        structured_content: None,
                        is_error: false,
                    },
                }),
                ModelInput::TurnEnd(fleet_core::TurnEnd::ToolRequested),
                ModelInput::User(
                    MessageOrigin::Client,
                    vec![ContentBlock::Text("Next".into())],
                ),
            ];
            let (request, _) = provider.request(&context, None, &input).unwrap();
            let items = Value::from(request.input);
            assert_eq!(items[1]["type"], "function_call_output");
            assert_eq!(items[2]["role"], "user");
        }
    }

    #[test]
    fn request_replays_late_async_results_after_user_messages() {
        let models = models(TestHttp::default());
        let context = context();
        let input = [
            ModelInput::Assistant(
                models.provenance(&context),
                vec![ModelOutput::ToolCall(ToolCall {
                    id: "call-build".into(),
                    tool: ToolKey::Tool("build".into()),
                    is_async: true,
                    input: JsonObject::new(),
                })],
            ),
            ModelInput::TurnEnd(fleet_core::TurnEnd::Completed),
            ModelInput::User(
                MessageOrigin::Client,
                vec![ContentBlock::Text("Any news?".into())],
            ),
            ModelInput::ToolResult(ToolResult {
                call_id: "call-build".into(),
                output: ToolOutput {
                    content: vec![ContentBlock::Text("Built.".into())],
                    structured_content: None,
                    is_error: false,
                },
            }),
        ];

        let (request, _) = models.request(&context, None, &input).unwrap();
        assert_eq!(
            Value::from(request.input),
            json!([
                {
                    "type": "function_call",
                    "call_id": "call-build",
                    "name": "build",
                    "arguments": "{}",
                    "status": "completed",
                    "async": true,
                },
                {
                    "type": "message",
                    "role": "user",
                    "content": [{
                        "type": "input_text",
                        "text": "Any news?",
                    }],
                },
                {
                    "type": "function_call_output",
                    "call_id": "call-build",
                    "output": [{
                        "type": "input_text",
                        "text": "Built.",
                    }],
                },
            ])
        );
    }

    #[test]
    fn request_replays_results_of_detached_calls_as_messages() {
        let models = models(TestHttp::default());
        let context = context();
        let output = |text: &str| ToolOutput {
            content: vec![ContentBlock::Text(text.into())],
            structured_content: None,
            is_error: false,
        };
        let input = [
            ModelInput::Assistant(
                models.provenance(&context),
                vec![ModelOutput::ToolCall(ToolCall {
                    id: "call-build".into(),
                    tool: ToolKey::Tool("build".into()),
                    is_async: false,
                    input: JsonObject::new(),
                })],
            ),
            ModelInput::ToolCallDetached(ToolResult {
                call_id: "call-build".into(),
                output: output("Building as task 786f."),
            }),
            ModelInput::Assistant(
                models.provenance(&context),
                vec![ModelOutput::Text("Waiting.".into())],
            ),
            ModelInput::ToolResult(ToolResult {
                call_id: "call-build".into(),
                output: output("Built."),
            }),
        ];

        let (request, _) = models.request(&context, None, &input).unwrap();
        assert_eq!(
            Value::from(request.input),
            json!([
                {
                    "type": "function_call",
                    "call_id": "call-build",
                    "name": "build",
                    "arguments": "{}",
                    "status": "completed",
                },
                {
                    "type": "function_call_output",
                    "call_id": "call-build",
                    "output": [{
                        "type": "input_text",
                        "text": "Building as task 786f.",
                    }],
                },
                {
                    "type": "message",
                    "role": "assistant",
                    "status": "completed",
                    "phase": "final_answer",
                    "content": [{
                        "type": "output_text",
                        "text": "Waiting.",
                    }],
                },
                {
                    "type": "message",
                    "role": "user",
                    "content": [{
                        "type": "input_text",
                        "text": "Built.",
                    }],
                },
            ])
        );
    }

    #[test]
    fn request_sends_messages_from_tool_calls_as_user_messages() {
        let models = models(TestHttp::default());
        let context = context();
        let input = [ModelInput::User(
            MessageOrigin::ToolCall("call-monitor".into()),
            vec![ContentBlock::Text("The build failed.".into())],
        )];

        let (request, _) = models.request(&context, None, &input).unwrap();
        assert_eq!(
            Value::from(request.input),
            json!([{
                "type": "message",
                "role": "user",
                "content": [{
                    "type": "input_text",
                    "text": "The build failed.",
                }],
            }])
        );
    }

    #[test]
    fn generate_rejects_unsupported_provider_tools() {
        let models = models(TestHttp::default());
        let mut context = context();
        context.model.config.insert(
            "tools".into(),
            json!([{
                "type": "computer",
            }]),
        );

        let error = futures_executor::block_on(
            models.generate(&context, None, &[]).try_collect::<Vec<_>>(),
        )
        .unwrap_err();
        assert_eq!(error.kind(), ModelsErrorKind::Other);
    }

    #[test]
    fn generate_continues_commentary_and_preserves_output_order() {
        let commentary = message("Looking…", Some("commentary"));
        let answer = message("Done.", None);
        let http = TestHttp::new([
            response(core::slice::from_ref(&commentary), false),
            response(&[answer], false),
        ]);
        let models = models(http.clone());
        let context = context_with_prompt();
        let input = [ModelInput::User(
            MessageOrigin::Client,
            vec![ContentBlock::Text("Help.".into())],
        )];

        let chunks = futures_executor::block_on(
            models
                .generate(&context, None, &input)
                .try_collect::<Vec<_>>(),
        )
        .unwrap();
        assert_eq!(
            chunks,
            vec![
                ModelResponseChunk::TextStart(0),
                ModelResponseChunk::TextDelta(0, "Looking…".into()),
                ModelResponseChunk::OutputEnd(0, ModelOutput::Text("Looking…".into())),
                ModelResponseChunk::TextStart(1),
                ModelResponseChunk::TextDelta(1, "Done.".into()),
                ModelResponseChunk::OutputEnd(1, ModelOutput::Text("Done.".into())),
                ModelResponseChunk::ResponseEnd(ModelResponse {
                    output: vec![
                        ModelOutput::Text("Looking…".into()),
                        ModelOutput::Text("Done.".into())
                    ],
                    usage: ModelUsage {
                        input: 16,
                        output: 6,
                        cache_read: 8,
                        cache_write: 4,
                        context: 11,
                    },
                    provenance: models.provenance(&context),
                    continuation_token: None,
                }),
            ]
        );

        let requests = http.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].uri(), "https://api.openai.com/v1/responses");
        assert_eq!(
            requests[0].headers()[header::AUTHORIZATION],
            "Bearer test-key"
        );
        let first: Value = serde_json::from_slice(requests[0].body()).unwrap();
        let second: Value = serde_json::from_slice(requests[1].body()).unwrap();
        assert_eq!(
            first["input"],
            json!([
                { "type": "message", "role": "developer", "content": "Be helpful." },
                {
                    "type": "message",
                    "role": "user",
                    "content": [{ "type": "input_text", "text": "Help." }],
                },
            ])
        );
        assert!(first.get("instructions").is_none());
        assert!(second.get("instructions").is_none());
        let mut expected = first["input"].as_array().unwrap().clone();
        expected.push(commentary);
        assert_eq!(second["input"], Value::Array(expected));
        assert_eq!(first["store"], false);
    }

    #[test]
    fn generate_removes_citation_markers() {
        let text = "MIT will host it. \u{e200}cite\u{e202}turn0news12\u{e201}";
        let http = TestHttp::new([response(&[message(text, None)], false)]);
        let models = models(http);

        let chunks = futures_executor::block_on(
            models
                .generate(&context(), None, &[])
                .try_collect::<Vec<_>>(),
        )
        .unwrap();
        assert_eq!(
            chunks[1..3],
            [
                ModelResponseChunk::TextDelta(0, "MIT will host it.".into()),
                ModelResponseChunk::OutputEnd(0, ModelOutput::Text("MIT will host it.".into())),
            ]
        );
    }

    #[test]
    fn generate_continues_token_limited_responses() {
        let http = TestHttp::new([
            response(&[message("First", None)], true),
            response(&[message("Second", None)], false),
        ]);
        let models = models(http.clone());
        let context = context();

        let chunks = futures_executor::block_on(
            models.generate(&context, None, &[]).try_collect::<Vec<_>>(),
        )
        .unwrap();
        let ModelResponseChunk::ResponseEnd(response) = chunks.last().unwrap() else {
            panic!("expected response end");
        };
        assert_eq!(
            response.output,
            vec![
                ModelOutput::Text("First".into()),
                ModelOutput::Text("Second".into())
            ]
        );
        assert_eq!(http.requests().len(), 2);
    }

    #[test]
    fn generate_returns_tool_calls_without_continuing() {
        let tool_call = json!({
            "type": "function_call",
            "call_id": "call-test",
            "name": "search",
            "arguments": "{}",
            "status": "completed",
        });
        let http = TestHttp::new([response(
            &[message("Searching.", Some("commentary")), tool_call],
            true,
        )]);
        let models = models(http.clone());
        let mut context = context();
        context.tools.push(ModelTool {
            key: ToolKey::Tool("search".into()),
            description: None,
            is_async: true,
            input_schema: JsonObject::new(),
        });

        let chunks = futures_executor::block_on(
            models.generate(&context, None, &[]).try_collect::<Vec<_>>(),
        )
        .unwrap();
        let ModelResponseChunk::ResponseEnd(response) = chunks.last().unwrap() else {
            panic!("expected response end");
        };
        assert_eq!(
            response.output[1],
            ModelOutput::ToolCall(ToolCall {
                id: "call-test".into(),
                tool: ToolKey::Tool("search".into()),
                is_async: true,
                input: JsonObject::new(),
            })
        );
        assert_eq!(http.requests().len(), 1);
    }

    #[test]
    fn generate_calls_toolkit_tools_by_function_name() {
        let tool_call = json!({
            "type": "function_call",
            "call_id": "call-create",
            "name": "linear__create_issue",
            "arguments": "{}",
            "status": "completed",
        });
        let http = TestHttp::new([response(&[tool_call], false)]);
        let models = models(http.clone());
        let mut context = context();
        let create = ToolKey::Toolkit("linear".into(), "create_issue".into());
        context.tools.push(ModelTool {
            key: create.clone(),
            description: None,
            is_async: true,
            input_schema: JsonObject::new(),
        });
        let earlier = ModelInput::Assistant(
            models.provenance(&context),
            vec![ModelOutput::ToolCall(ToolCall {
                id: "call-open".into(),
                tool: ToolKey::Toolkit("github".into(), "open pull request".into()),
                is_async: false,
                input: JsonObject::new(),
            })],
        );

        let chunks = futures_executor::block_on(
            models
                .generate(&context, None, &[earlier])
                .try_collect::<Vec<_>>(),
        )
        .unwrap();

        let call = ModelOutput::ToolCall(ToolCall {
            id: "call-create".into(),
            tool: create.clone(),
            is_async: true,
            input: JsonObject::new(),
        });
        assert_eq!(
            chunks[0],
            ModelResponseChunk::ToolCallStart(0, "call-create".into(), create)
        );
        assert_eq!(chunks[1], ModelResponseChunk::OutputEnd(0, call.clone()));
        assert_matches!(
            chunks.last().unwrap(),
            ModelResponseChunk::ResponseEnd(response) if response.output == [call]
        );
        let request: Value = serde_json::from_slice(http.requests()[0].body()).unwrap();
        assert_eq!(request["tools"][0]["name"], "linear__create_issue");
        assert_eq!(request["input"][0]["name"], "github__open_pull_request");
    }

    #[test]
    fn generate_rejects_tools_with_the_same_function_name() {
        let http = TestHttp::default();
        let models = models(http.clone());
        let mut context = context();
        for key in [
            ToolKey::Tool("linear__create".into()),
            ToolKey::Toolkit("linear".into(), "create".into()),
        ] {
            context.tools.push(ModelTool {
                key,
                description: None,
                is_async: false,
                input_schema: JsonObject::new(),
            });
        }

        let error = futures_executor::block_on(
            models.generate(&context, None, &[]).try_collect::<Vec<_>>(),
        )
        .unwrap_err();

        assert_eq!(error.recovery(), Recovery::Never);
        assert_eq!(
            core::error::Error::source(&error).unwrap().to_string(),
            r#"tool "linear__create" and tool "create" of toolkit "linear" are both presented as "linear__create""#,
        );
        assert!(http.requests().is_empty());
    }

    #[test]
    fn rate_limits_report_when_to_retry() {
        let limited = |status, body: Result<Bytes, io::Error>| {
            Response::builder()
                .status(status)
                .header(header::RETRY_AFTER, "30")
                .body(stream::iter(vec![body]))
                .unwrap()
        };
        let body = || {
            Ok(Bytes::from_static(
                br#"{"error":{"code":"rate_limit_exceeded"}}"#,
            ))
        };
        let at = Recovery::At(1_030_000.into());
        let cases = [
            (limited(StatusCode::TOO_MANY_REQUESTS, body()), true, at),
            (limited(StatusCode::SERVICE_UNAVAILABLE, body()), true, at),
            (
                limited(
                    StatusCode::SERVICE_UNAVAILABLE,
                    Ok(Bytes::from_static(br#"{"error":{"code":"slow_down"}}"#)),
                ),
                true,
                at,
            ),
            (
                limited(
                    StatusCode::TOO_MANY_REQUESTS,
                    Err(io::Error::other("reset")),
                ),
                true,
                at,
            ),
            (
                limited(StatusCode::INTERNAL_SERVER_ERROR, body()),
                true,
                Recovery::Unknown,
            ),
            (
                limited(StatusCode::TOO_MANY_REQUESTS, body()),
                false,
                Recovery::Unknown,
            ),
        ];

        for (response, clock, expected) in cases {
            let mut models = models(TestHttp::new([response]));
            if clock {
                models = models.with_clock(|| Timestamp::from(1_000_000));
            }

            let error = futures_executor::block_on(
                models
                    .generate(&context(), None, &[])
                    .try_collect::<Vec<_>>(),
            )
            .unwrap_err();

            assert_eq!(error.recovery(), expected);
        }
    }

    #[test]
    fn usage_limits_report_when_they_reset() {
        let limited = |status, reached: Option<&str>, error: Value| {
            let mut response = Response::builder()
                .status(status)
                .header(header::RETRY_AFTER, "30");
            if let Some(reached) = reached {
                response = response.header("x-codex-rate-limit-reached-type", reached);
            }
            let body = json!({
                "error": error,
            });
            response
                .body(stream::iter(vec![Ok(Bytes::from(body.to_string()))]))
                .unwrap()
        };
        let usage = |resets_at: Value| {
            json!({
                "type": "usage_limit_reached",
                "message": "The usage limit has been reached",
                "plan_type": "plus",
                "resets_at": resets_at,
                "resets_in_seconds": 60,
            })
        };
        let limit = StatusCode::TOO_MANY_REQUESTS;
        let at = Recovery::At(2_000_000.into());
        let retry_after = Recovery::At(1_030_000.into());
        let mut cases = vec![
            (limited(limit, None, usage(json!(2_000))), at),
            (
                limited(limit, Some("rate_limit_reached"), usage(json!(2_000))),
                at,
            ),
            (limited(limit, None, usage(json!(500))), retry_after),
            (limited(limit, None, usage(json!(0))), retry_after),
            (limited(limit, None, usage(Value::Null)), retry_after),
            (limited(limit, None, usage(json!("2000"))), retry_after),
            (limited(limit, None, usage(json!(2_000.5))), retry_after),
            (
                limited(StatusCode::SERVICE_UNAVAILABLE, None, usage(json!(2_000))),
                retry_after,
            ),
            (
                limited(
                    limit,
                    None,
                    json!({
                        "code": "usage_limit_reached",
                    }),
                ),
                retry_after,
            ),
        ];
        for reached in [
            "workspace_owner_credits_depleted",
            "workspace_member_credits_depleted",
            "workspace_owner_usage_limit_reached",
            "workspace_member_usage_limit_reached",
        ] {
            cases.push((
                limited(limit, Some(reached), usage(json!(2_000))),
                Recovery::Never,
            ));
        }
        let mut response = limited(limit, None, usage(json!(500)));
        response.headers_mut().remove(header::RETRY_AFTER);
        cases.push((response, Recovery::Unknown));

        for (response, expected) in cases {
            let models =
                models(TestHttp::new([response])).with_clock(|| Timestamp::from(1_000_000));

            let error = futures_executor::block_on(
                models
                    .generate(&context(), None, &[])
                    .try_collect::<Vec<_>>(),
            )
            .unwrap_err();

            assert_eq!(error.recovery(), expected, "{error}");
        }
    }

    #[test]
    fn stream_limits_report_only_given_reset_times() {
        let usage = json!({
            "type": "usage_limit_reached",
            "message": "The usage limit has been reached",
        });
        let cases = [
            (
                json!({
                    "type": "response.failed",
                    "response": {
                        "error": {
                            "type": "usage_limit_reached",
                            "resets_at": 2_000,
                        },
                    },
                }),
                Recovery::At(2_000_000.into()),
            ),
            (
                json!({
                    "type": "error",
                    "error": usage,
                }),
                Recovery::Unknown,
            ),
            (
                json!({
                    "type": "response.failed",
                    "response": {
                        "error": {
                            "code": "rate_limit_exceeded",
                            "message": "Rate limit reached. Please try again in 20s.",
                        },
                    },
                }),
                Recovery::Unknown,
            ),
        ];

        for (event, expected) in cases {
            let models =
                models(TestHttp::new([sse(&[event])])).with_clock(|| Timestamp::from(1_000_000));

            let error = futures_executor::block_on(
                models
                    .generate(&context(), None, &[])
                    .try_collect::<Vec<_>>(),
            )
            .unwrap_err();

            assert_eq!(error.recovery(), expected, "{error}");
        }
    }

    #[test]
    fn billing_limits_need_a_change() {
        let mut details = vec![
            json!({
                "type": "insufficient_quota",
                "code": null,
            }),
            json!({
                "type": "usage_not_included",
            }),
            json!({
                "type": 42,
                "code": "insufficient_quota",
            }),
        ];
        for code in [
            "insufficient_quota",
            "credit_balance_exhausted",
            "billing_hard_limit_reached",
            "organization_spend_limit_exceeded",
            "project_spend_limit_exceeded",
            "api_key_spend_limit_exceeded",
            "organization_usage_limit_exceeded",
        ] {
            details.push(json!({
                "type": "requests",
                "code": code,
            }));
        }
        let mut responses = vec![sse(&[json!({
            "type": "error",
            "code": "insufficient_quota",
            "message": "You exceeded your current quota.",
        })])];
        for detail in details {
            let body = json!({
                "error": detail,
            });
            responses.extend([
                Response::builder()
                    .status(StatusCode::TOO_MANY_REQUESTS)
                    .header(header::RETRY_AFTER, "30")
                    .body(stream::iter(vec![Ok(Bytes::from(body.to_string()))]))
                    .unwrap(),
                sse(&[json!({
                    "type": "response.failed",
                    "response": body,
                })]),
                sse(&[json!({
                    "type": "error",
                    "error": detail,
                })]),
            ]);
        }
        let count = responses.len();
        let models = models(TestHttp::new(responses)).with_clock(|| Timestamp::from(1_000_000));

        for _ in 0..count {
            let error = futures_executor::block_on(
                models
                    .generate(&context(), None, &[])
                    .try_collect::<Vec<_>>(),
            )
            .unwrap_err();

            assert_eq!(error.recovery(), Recovery::Never, "{error}");
        }
    }

    #[test]
    fn generate_preserves_reasoning_on_replay() {
        let reasoning = json!({
            "type": "reasoning",
            "id": "rs_test",
            "encrypted_content": "opaque-reasoning",
            "summary": [{
                "type": "summary_text",
                "text": "Thinking.",
            }],
        });
        let http = TestHttp::new([response(
            &[reasoning.clone(), message("Done.", None)],
            false,
        )]);
        let models = models(http);
        let context = context();

        let chunks = futures_executor::block_on(
            models.generate(&context, None, &[]).try_collect::<Vec<_>>(),
        )
        .unwrap();
        let ModelResponseChunk::ResponseEnd(response) = chunks.into_iter().last().unwrap() else {
            panic!("expected response end");
        };
        assert_eq!(
            response.output[0],
            ModelOutput::Reasoning(ModelReasoning {
                content: Some("Thinking.".into()),
                redacted_content: Some("opaque-reasoning".into()),
                attestation: Some("rs_test".into()),
            })
        );

        let input = [ModelInput::Assistant(response.provenance, response.output)];
        let (request, _) = models.request(&context, None, &input).unwrap();
        assert_eq!(request.input[0], reasoning);
        assert_eq!(request.input[1]["phase"], "final_answer");
    }

    #[test]
    fn generate_preserves_web_search_on_replay() {
        let tool_call = json!({
            "type": "web_search_call",
            "id": "ws_test",
            "status": "completed",
            "action": {
                "type": "search",
                "queries": ["Fleet documentation"],
                "sources": [{
                    "type": "url",
                    "url": "https://example.com",
                }],
            },
        });
        let http = TestHttp::new([response(
            &[tool_call.clone(), message("Found it.", None)],
            false,
        )]);
        let models = models(http.clone());
        let context = context();

        let chunks = futures_executor::block_on(
            models.generate(&context, None, &[]).try_collect::<Vec<_>>(),
        )
        .unwrap();
        assert_eq!(
            chunks[0],
            ModelResponseChunk::ProviderToolCallStart(0, "ws_test".into(), "web_search".into(),)
        );
        assert_eq!(
            chunks[1],
            ModelResponseChunk::OutputEnd(
                0,
                ModelOutput::ProviderToolCall(ModelProviderToolCall {
                    call_id: "ws_test".into(),
                    name: "web_search".into(),
                    content: Some("Search: Fleet documentation".into()),
                    payload: tool_call.to_string(),
                }),
            )
        );
        let ModelResponseChunk::ResponseEnd(response) = chunks.into_iter().last().unwrap() else {
            panic!("expected response end");
        };
        assert_eq!(http.requests().len(), 1);

        let input = [ModelInput::Assistant(response.provenance, response.output)];
        let (request, _) = models.request(&context, None, &input).unwrap();
        assert_eq!(request.input[0], tool_call);
        assert_eq!(request.input[1]["phase"], "final_answer");

        let mut context = context;
        context.model.name = "another-model".into();
        let (request, _) = models.request(&context, None, &input).unwrap();
        assert_eq!(request.input.len(), 1);
        assert_eq!(request.input[0]["content"][0]["text"], "Found it.");

        context.model.name = "test-model".into();
        let models = OpenAiModels::new(
            TestHttp::default(),
            HeaderMap::new(),
            OpenAiConfig {
                provider_id: "another-provider".into(),
                ..Default::default()
            },
        )
        .unwrap();
        let (request, _) = models.request(&context, None, &input).unwrap();
        assert_eq!(request.input.len(), 1);
        assert_eq!(request.input[0]["content"][0]["text"], "Found it.");
    }

    #[test]
    fn generate_continues_after_web_search_commentary() {
        let tool_call = json!({
            "type": "web_search_call",
            "id": "ws_test",
            "status": "completed",
            "action": {
                "type": "open_page",
                "url": "https://example.com",
            },
        });
        let http = TestHttp::new([
            response(
                &[tool_call.clone(), message("Reading…", Some("commentary"))],
                false,
            ),
            response(&[message("Done.", Some("final_answer"))], false),
        ]);
        let models = models(http.clone());
        let context = context();

        let chunks = futures_executor::block_on(
            models.generate(&context, None, &[]).try_collect::<Vec<_>>(),
        )
        .unwrap();
        let ModelResponseChunk::ResponseEnd(response) = chunks.last().unwrap() else {
            panic!("expected response end");
        };
        assert_eq!(response.output.len(), 3);
        assert_eq!(response.output[2], ModelOutput::Text("Done.".into()));

        let requests = http.requests();
        assert_eq!(requests.len(), 2);
        let request: Value = serde_json::from_slice(requests[1].body()).unwrap();
        assert_eq!(request["input"][0], tool_call);
    }

    #[test]
    fn generate_rejects_unfinished_web_search() {
        let tool_call = json!({
            "type": "web_search_call",
            "id": "ws_test",
            "status": "searching",
        });
        let http = TestHttp::new([response(&[tool_call], true)]);
        let models = models(http.clone());
        let context = context();

        let chunks =
            futures_executor::block_on(models.generate(&context, None, &[]).collect::<Vec<_>>());
        assert_eq!(chunks.len(), 2);
        let mut chunks = chunks.into_iter();
        let start = chunks.next().unwrap().unwrap();
        assert_eq!(
            start,
            ModelResponseChunk::ProviderToolCallStart(0, "ws_test".into(), "web_search".into(),)
        );
        let error = chunks.next().unwrap().unwrap_err();
        assert_eq!(error.kind(), ModelsErrorKind::Other);
        assert_eq!(http.requests().len(), 1);
    }

    #[test]
    fn generate_rejects_unfinished_tool_calls() {
        let tool_call = json!({
            "type": "function_call",
            "call_id": "call-test",
            "name": "search",
            "arguments": "{}",
            "status": "incomplete",
        });
        let http = TestHttp::new([response(&[tool_call], true)]);
        let models = models(http.clone());
        let context = context();

        let chunks =
            futures_executor::block_on(models.generate(&context, None, &[]).collect::<Vec<_>>());
        assert_eq!(chunks.len(), 2);
        assert_matches!(chunks[0], Ok(ModelResponseChunk::ToolCallStart(..)));
        let error = chunks.into_iter().last().unwrap().unwrap_err();
        assert_eq!(error.kind(), ModelsErrorKind::Other);
        assert_eq!(http.requests().len(), 1);
    }

    #[test]
    fn generate_rejects_truncated_streams() {
        let http = TestHttp::new([sse(&[json!({
            "type": "response.output_item.added",
            "output_index": 0,
            "item": message("Hello", None),
        })])]);
        let models = models(http);
        let context = context();

        let chunks =
            futures_executor::block_on(models.generate(&context, None, &[]).collect::<Vec<_>>());
        assert_eq!(chunks.len(), 2);
        assert_matches!(chunks[0], Ok(ModelResponseChunk::TextStart(0)));
        let error = chunks.into_iter().last().unwrap().unwrap_err();
        assert_eq!(error.kind(), ModelsErrorKind::Other);
    }

    #[test]
    fn generate_accepts_completion_without_repeated_output() {
        let output = message("Done.", None);
        let http = TestHttp::new([sse(&[
            json!({
                "type": "response.output_item.added",
                "output_index": 0,
                "item": output,
            }),
            json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": output,
            }),
            json!({
                "type": "response.completed",
                "response": {
                    "output": [],
                    "usage": {
                        "input_tokens": 8,
                        "output_tokens": 3,
                    },
                },
            }),
        ])]);
        let models = models(http);
        let context = context();

        let chunks = futures_executor::block_on(
            models.generate(&context, None, &[]).try_collect::<Vec<_>>(),
        )
        .unwrap();
        let ModelResponseChunk::ResponseEnd(response) = chunks.into_iter().last().unwrap() else {
            panic!("expected response end");
        };
        assert_eq!(response.output, vec![ModelOutput::Text("Done.".into())]);
        assert_eq!(response.usage.input, 8);
        assert_eq!(response.usage.output, 3);
        assert_eq!(response.usage.context, 11);
    }

    #[test]
    fn generate_rejects_completion_with_unfinished_output() {
        let output = message("Done.", None);
        let http = TestHttp::new([sse(&[
            json!({
                "type": "response.output_item.added",
                "output_index": 0,
                "item": output,
            }),
            json!({
                "type": "response.completed",
                "response": {
                    "output": [output],
                    "usage": {
                        "input_tokens": 8,
                        "output_tokens": 3,
                    },
                },
            }),
        ])]);
        let models = models(http);
        let context = context();

        let error = futures_executor::block_on(
            models.generate(&context, None, &[]).try_collect::<Vec<_>>(),
        )
        .unwrap_err();
        assert_eq!(error.kind(), ModelsErrorKind::Other);
    }

    #[test]
    fn generate_bounds_internal_continuations() {
        let http = TestHttp::new(
            (0..=8).map(|_| response(&[message("Still working.", Some("commentary"))], false)),
        );
        let models = models(http.clone());
        let context = context();

        let error = futures_executor::block_on(
            models.generate(&context, None, &[]).try_collect::<Vec<_>>(),
        )
        .unwrap_err();
        assert_eq!(error.kind(), ModelsErrorKind::Other);
        assert_eq!(http.requests().len(), 9);
    }

    #[test]
    fn generate_returns_and_reuses_stored_continuations() {
        let http = TestHttp::new([
            response(&[message("Hello.", None)], false),
            response(&[message("Again.", None)], false),
        ]);
        let config = OpenAiConfig {
            store: true,
            ..Default::default()
        };
        let models = OpenAiModels::new(http.clone(), HeaderMap::new(), config).unwrap();
        let context = context_with_prompt();

        let chunks = futures_executor::block_on(
            models.generate(&context, None, &[]).try_collect::<Vec<_>>(),
        )
        .unwrap();
        let ModelResponseChunk::ResponseEnd(response) = chunks.last().unwrap() else {
            panic!("expected response end");
        };
        let continuation = ModelContinuation {
            token: response.continuation_token.clone().unwrap(),
            provenance: response.provenance.clone(),
        };
        assert_eq!(continuation.token, "resp_test");

        futures_executor::block_on(
            models
                .generate(&context, Some(&continuation), &[])
                .try_collect::<Vec<_>>(),
        )
        .unwrap();
        let requests = http.requests();
        let request: Value = serde_json::from_slice(requests[1].body()).unwrap();
        assert_eq!(request["previous_response_id"], "resp_test");
        assert_eq!(request["instructions"], "Be helpful.");
    }

    #[test]
    fn generate_reports_cyber_policy_refusals() {
        let detail = json!({
            "code": "cyber_policy",
            "message": "This content was flagged for possible cybersecurity risk.",
        });
        let mut challenged = json_response(StatusCode::FORBIDDEN, &json!({ "error": detail }));
        challenged
            .headers_mut()
            .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        for response in [
            challenged,
            json_response(StatusCode::BAD_REQUEST, &json!({ "error": detail })),
            sse(&[json!({ "type": "error", "error": detail })]),
            sse(&[json!({ "type": "error", "code": "cyber_policy" })]),
        ] {
            let credentials = RefreshingCredentials::new(true);
            let models = OpenAiModels::new(
                TestHttp::new([response]),
                &credentials,
                OpenAiConfig::default(),
            )
            .unwrap();
            let chunks = futures_executor::block_on(
                models
                    .generate(&context(), None, &[])
                    .try_collect::<Vec<_>>(),
            )
            .unwrap();

            assert_eq!(credentials.challenges(), []);
            let [ModelResponseChunk::Refused(refusal)] = chunks.as_slice() else {
                panic!("expected a single refusal");
            };
            assert!(refusal.message.contains("cyber_policy"));
            assert_eq!(refusal.provenance, models.provenance(&context()));
            assert_eq!(refusal.usage, None);
        }
    }

    #[test]
    fn cyber_policy_refusal_discards_partial_output_but_keeps_usage() {
        let call = json!({
            "type": "function_call",
            "call_id": "call_1",
            "name": "run",
            "arguments": "{",
            "status": "incomplete",
        });
        let models = models(TestHttp::new([
            response(&[message("Checking.", Some("commentary"))], false),
            sse(&[
                json!({
                    "type": "response.output_item.added",
                    "output_index": 0,
                    "item": call,
                }),
                json!({
                    "type": "response.output_item.done",
                    "output_index": 0,
                    "item": call,
                }),
                json!({
                    "type": "response.failed",
                    "response": {
                        "error": { "code": "cyber_policy" },
                        "usage": { "input_tokens": 12, "output_tokens": 2 },
                    },
                }),
            ]),
        ]));
        let chunks = futures_executor::block_on(
            models
                .generate(&context(), None, &[])
                .try_collect::<Vec<_>>(),
        )
        .unwrap();

        let ModelResponseChunk::Refused(refusal) = chunks.last().unwrap() else {
            panic!("expected refusal");
        };
        let usage = refusal.usage.unwrap();
        assert_eq!(usage.input, 20);
        assert_eq!(usage.output, 5);
        assert_eq!(usage.context, 14);
    }

    #[test]
    fn generate_classifies_http_and_stream_errors() {
        let detail = json!({
            "code": "context_length_exceeded",
            "message": "Too many tokens.",
        });
        let http = TestHttp::new([
            json_response(
                StatusCode::BAD_REQUEST,
                &json!({
                    "error": detail,
                }),
            ),
            sse(&[json!({
                "type": "error",
                "error": detail,
            })]),
            sse(&[json!({
                "type": "response.failed",
                "response": {
                    "error": detail,
                },
            })]),
        ]);
        let models = models(http);
        let context = context();

        for _ in 0..3 {
            let error = futures_executor::block_on(
                models.generate(&context, None, &[]).try_collect::<Vec<_>>(),
            )
            .unwrap_err();
            assert_eq!(error.kind(), ModelsErrorKind::ContextTooLong);
            assert!(error.to_string().contains("Too many tokens."));
        }
    }

    #[test]
    fn generate_reports_a_stream_body_error_once() {
        use core::error::Error as _;

        let response = Response::new(stream::iter(vec![Err(io::Error::other("stream reset"))]));
        let models = models(TestHttp::new([response]));

        let error = futures_executor::block_on(
            models
                .generate(&context(), None, &[])
                .try_collect::<Vec<_>>(),
        )
        .unwrap_err();
        let source = error.source().unwrap();

        assert_eq!(error.recovery(), Recovery::Unknown);
        assert_eq!(error.to_string(), "failed to read model response body");
        assert_eq!(source.to_string(), "stream reset");
    }

    #[test]
    fn generate_preserves_http_error_details() {
        for body in [
            json!({
                "detail": "Unsupported service_tier: fast",
            })
            .to_string(),
            "Unsupported service_tier: fast".into(),
        ] {
            let response = Response::builder()
                .status(StatusCode::BAD_REQUEST)
                .body(stream::iter(vec![Ok(Bytes::from(body))]))
                .unwrap();
            let models = models(TestHttp::new([response]));
            let context = context();

            let error = futures_executor::block_on(
                models.generate(&context, None, &[]).try_collect::<Vec<_>>(),
            )
            .unwrap_err();
            assert_eq!(error.kind(), ModelsErrorKind::Other);
            assert_eq!(
                error.to_string(),
                "OpenAI request failed with HTTP 400 Bad Request: Unsupported service_tier: fast",
            );
        }
    }

    #[test]
    fn generate_rejects_incompatible_saved_state_before_sending() {
        let http = TestHttp::default();
        let models = models(http.clone());
        let context = context();
        let provenance = ModelProvenance {
            provider_id: "another-provider".into(),
            model_id: "test-model".into(),
        };
        let continuation = ModelContinuation {
            token: "resp_test".into(),
            provenance: provenance.clone(),
        };
        let compaction = ModelInput::Compaction(
            provenance,
            ModelCompaction {
                content: None,
                redacted_content: Some("opaque-state".into()),
                attestation: None,
            },
        );

        let error = futures_executor::block_on(
            models
                .generate(&context, Some(&continuation), &[])
                .try_collect::<Vec<_>>(),
        )
        .unwrap_err();
        assert_eq!(error.kind(), ModelsErrorKind::InvalidContinuation);

        let error = futures_executor::block_on(
            models
                .generate(&context, None, &[compaction])
                .try_collect::<Vec<_>>(),
        )
        .unwrap_err();
        assert_eq!(error.kind(), ModelsErrorKind::InvalidCompaction);
        assert!(http.requests().is_empty());
    }

    #[test]
    fn switching_services_replays_tools_but_not_opaque_state() {
        let api = models(TestHttp::default());
        let codex = codex(TestHttp::default());
        let chatgpt = chatgpt(TestHttp::default());
        let context = context();
        for (source, target) in [
            (&api, &codex),
            (&codex, &api),
            (&api, &chatgpt),
            (&chatgpt, &api),
            (&codex, &chatgpt),
            (&chatgpt, &codex),
        ] {
            let provenance = source.provenance(&context);
            let history = [
                ModelInput::Assistant(
                    provenance.clone(),
                    vec![
                        ModelOutput::Reasoning(ModelReasoning {
                            content: None,
                            redacted_content: Some("opaque".into()),
                            attestation: Some("rs_1".into()),
                        }),
                        ModelOutput::ToolCall(ToolCall {
                            id: "call_1".into(),
                            tool: ToolKey::Tool("read".into()),
                            is_async: false,
                            input: JsonObject::new(),
                        }),
                    ],
                ),
                ModelInput::ToolResult(result("call_1", "Read it.")),
            ];
            let checkpoint = ModelInput::Compaction(
                provenance,
                ModelCompaction {
                    content: None,
                    redacted_content: Some(
                        json!({
                            "version": 1,
                            "output": [{ "type": "compaction", "encrypted_content": "saved" }],
                        })
                        .to_string(),
                    ),
                    attestation: None,
                },
            );

            let error =
                futures_executor::block_on(target.compact(&context, None, &[checkpoint], None))
                    .unwrap_err();
            let (request, _) = target.request(&context, None, &history).unwrap();

            assert_eq!(error.kind(), ModelsErrorKind::InvalidCompaction);
            let [call, output] = request.input.as_slice() else {
                panic!()
            };
            assert_eq!(call["type"], "function_call");
            assert_eq!(output["type"], "function_call_output");
            assert_eq!(output["call_id"], call["call_id"]);
        }
    }

    #[test]
    fn compact_preserves_the_complete_returned_window() {
        let output = json!([
            {
                "type": "message",
                "id": "msg_retained",
                "role": "user",
                "content": [{
                    "type": "input_text",
                    "text": "Remember this.",
                }],
            },
            {
                "type": "compaction",
                "id": "cmp_test",
                "encrypted_content": "opaque-context",
            },
        ]);
        let http = TestHttp::new([
            json_response(
                StatusCode::OK,
                &json!({
                    "output": output,
                    "usage": {
                        "input_tokens": 100,
                        "output_tokens": 20,
                    },
                }),
            ),
            response(&[message("Remembered.", None)], false),
        ]);
        let models = models(http.clone());
        let mut context = context_with_prompt();
        context.model.config = serde_json::from_value(json!({
            "effort": "high",
            "speed": "priority",
            "tools": [{ "type": "web_search" }],
        }))
        .unwrap();
        let input = [ModelInput::User(
            MessageOrigin::Client,
            vec![ContentBlock::Text("Remember this.".into())],
        )];

        let compaction = futures_executor::block_on(models.compact(
            &context,
            None,
            &input,
            Some("Keep the important facts."),
        ))
        .unwrap();
        assert_eq!(compaction.usage.output, 20);
        futures_executor::block_on(
            models
                .generate(&context, None, &compaction.input)
                .try_collect::<Vec<_>>(),
        )
        .unwrap();

        let requests = http.requests();
        assert_eq!(
            requests[0].uri(),
            "https://api.openai.com/v1/responses/compact"
        );
        let compact: Value = serde_json::from_slice(requests[0].body()).unwrap();
        let generate: Value = serde_json::from_slice(requests[1].body()).unwrap();
        for request in &requests {
            assert!(!request.headers().contains_key("session-id"));
        }
        let developer = json!({
            "type": "message",
            "role": "developer",
            "content": "Be helpful.",
        });
        assert_eq!(compact["input"][0], developer);
        assert_eq!(compact["instructions"], "Keep the important facts.");
        assert_eq!(compact["tools"], generate["tools"]);
        assert_eq!(compact["reasoning"], generate["reasoning"]);
        assert_eq!(compact["service_tier"], "priority");
        assert!(generate.get("instructions").is_none());
        assert_eq!(generate["input"], json!([output[0], output[1], developer]));
    }

    fn result(id: &str, text: &str) -> ToolResult {
        ToolResult {
            call_id: id.into(),
            output: ToolOutput {
                content: vec![ContentBlock::Text(text.into())],
                structured_content: None,
                is_error: false,
            },
        }
    }

    #[test]
    fn codex_replays_results_of_calls_replaced_by_a_checkpoint() {
        let checkpoint = json!({
            "type": "compaction",
            "encrypted_content": "saved context",
        });
        let http = TestHttp::new([
            response(core::slice::from_ref(&checkpoint), false),
            response(&[message("Done.", None)], false),
            response(core::slice::from_ref(&checkpoint), false),
        ]);
        let models = codex(http.clone());
        let context = context_with_prompt();
        let call = |id: &str, is_async| {
            ModelOutput::ToolCall(ToolCall {
                id: id.into(),
                tool: ToolKey::Tool("build".into()),
                is_async,
                input: JsonObject::new(),
            })
        };
        let input = [
            ModelInput::Assistant(
                models.provenance(&context),
                vec![call("detached", false), call("async", true)],
            ),
            ModelInput::ToolCallDetached(result("detached", "Building.")),
        ];

        futures_executor::block_on(async {
            let mut compacted = models
                .compact(&context, None, &input, None)
                .await
                .unwrap()
                .input;
            compacted.extend([
                ModelInput::User(
                    MessageOrigin::ToolCall("detached".into()),
                    vec![ContentBlock::Text("Progress.".into())],
                ),
                ModelInput::ToolResult(result("detached", "Built.")),
                ModelInput::Assistant(models.provenance(&context), vec![call("new", false)]),
                ModelInput::ToolResult(result("async", "Also built.")),
                ModelInput::ToolResult(result("new", "New build.")),
            ]);
            models
                .generate(&context, None, &compacted)
                .try_collect::<Vec<_>>()
                .await
                .unwrap();
            models
                .compact(&context, None, &compacted, None)
                .await
                .unwrap();
        });

        let requests = http.requests();
        let compact: Value = serde_json::from_slice(requests[0].body()).unwrap();
        assert_eq!(compact["input"][3]["type"], "function_call_output");
        assert_eq!(compact["input"][3]["call_id"], "detached");
        for request in &requests[1..] {
            let request: Value = serde_json::from_slice(request.body()).unwrap();
            let input = &request["input"];
            assert_eq!(input[0], checkpoint);
            assert_eq!(input[1]["role"], "developer");
            assert_eq!(input[2]["content"][0]["text"], "Progress.");
            for (index, text) in [(3, "Built."), (5, "Also built.")] {
                assert_eq!(input[index]["type"], "message");
                assert_eq!(input[index]["role"], "user");
                assert_eq!(
                    input[index]["content"],
                    json!([
                        { "type": "input_text", "text": "[Result of a tool call made before compaction]" },
                        { "type": "input_text", "text": text },
                    ])
                );
            }
            assert_eq!(input[4]["type"], "function_call");
            assert_eq!(input[6]["type"], "function_call_output");
            assert_eq!(input[6]["call_id"], "new");
        }
    }

    #[test]
    fn request_reuses_a_retained_developer_message_until_the_prompt_changes() {
        let output = json!([
            {
                "type": "message",
                "id": "msg_retained",
                "role": "developer",
                "content": [{ "type": "input_text", "text": "Be helpful." }],
            },
            { "type": "compaction", "encrypted_content": "saved context" },
        ]);
        let models = models(TestHttp::new([json_response(
            StatusCode::OK,
            &json!({
                "output": output,
                "usage": { "input_tokens": 100, "output_tokens": 20 },
            }),
        )]));
        let mut context = context();
        context.model.name = "gpt-6.1-sol".into();
        context.system_prompt = "Be helpful.\n".into();

        let compacted =
            futures_executor::block_on(models.compact(&context, None, &[], None)).unwrap();
        let (request, _) = models.request(&context, None, &compacted.input).unwrap();
        assert_eq!(Value::Array(request.input), output);

        context.system_prompt.clear();
        let error =
            futures_executor::block_on(models.compact(&context, None, &compacted.input, None))
                .unwrap_err();
        assert_eq!(error.kind(), ModelsErrorKind::InvalidCompaction);
    }

    #[test]
    fn request_matches_calls_in_a_saved_compaction_window() {
        let models = models(TestHttp::default());
        let context = context();
        let output = json!([
            { "type": "function_call", "call_id": "first" },
            { "type": "function_call", "call_id": "second" },
            { "type": "function_call_output", "call_id": "first", "output": "Working." },
            { "type": "compaction", "encrypted_content": "saved context" },
        ]);
        let mut first = result("first", "Done.");
        first
            .output
            .content
            .push(ContentBlock::Attachment(fleet_core::Attachment {
                blob_id: 1.into(),
                media_type: "image/png".into(),
                name: None,
            }));
        let input = [
            ModelInput::Compaction(
                models.provenance(&context),
                ModelCompaction {
                    content: None,
                    redacted_content: Some(json!({ "version": 1, "output": output }).to_string()),
                    attestation: None,
                },
            ),
            ModelInput::ToolResult(first),
            ModelInput::User(
                MessageOrigin::ToolCall("second".into()),
                vec![ContentBlock::Text("Progress.".into())],
            ),
            ModelInput::ToolResult(result("second", "Ready.")),
        ];

        let (request, _) = models.request(&context, None, &input).unwrap();

        assert_eq!(&request.input[..4], output.as_array().unwrap());
        assert_eq!(request.input[4]["role"], "user");
        assert_eq!(
            request.input[4]["content"][3]["image_url"],
            "fleet://blob/1"
        );
        assert_eq!(request.input[5]["role"], "user");
        assert_eq!(request.input[6]["type"], "function_call_output");
        assert_eq!(request.input[6]["call_id"], "second");
    }

    #[test]
    fn missing_tool_calls_only_invalidate_a_stored_continuation() {
        let missing = "No tool call found for function call output with call_id call_build.";
        let invalid = ModelsErrorKind::InvalidContinuation;
        let other = ModelsErrorKind::Other;
        let validation = Some("validation_error");
        let context = context();
        let input = [ModelInput::ToolResult(result("call_build", "Built."))];
        for (code, message, previous, kind) in [
            (None, missing, Some("resp_previous"), invalid),
            (validation, missing, Some("resp_previous"), invalid),
            (validation, "Invalid input.", Some("resp_previous"), other),
            (validation, missing, None, other),
        ] {
            let error = json!({
                "error": {
                    "type": "invalid_request_error",
                    "param": "input",
                    "code": code,
                    "message": message,
                },
            });
            let http = TestHttp::new([json_response(StatusCode::BAD_REQUEST, &error)]);
            let config = OpenAiConfig {
                store: true,
                ..Default::default()
            };
            let models = OpenAiModels::new(http.clone(), HeaderMap::new(), config).unwrap();
            let continuation = previous.map(|token| ModelContinuation {
                token: token.into(),
                provenance: models.provenance(&context),
            });

            let error = futures_executor::block_on(
                models
                    .generate(&context, continuation.as_ref(), &input)
                    .try_collect::<Vec<_>>(),
            )
            .unwrap_err();

            assert_eq!(error.kind(), kind);
            let request: Value = serde_json::from_slice(http.requests()[0].body()).unwrap();
            assert_eq!(request["previous_response_id"].as_str(), previous);
            assert_eq!(request["input"][0]["type"], "function_call_output");
        }
    }

    #[test]
    fn codex_compacts_on_the_generation_route_and_replays_the_checkpoint() {
        let checkpoint = json!({
            "type": "compaction",
            "id": "cmp_first",
            "encrypted_content": "original-context",
        });
        let reasoning = json!({ "type": "reasoning", "id": "rs_1" });
        let http = TestHttp::new([
            response(&[reasoning, checkpoint.clone()], false),
            response(&[message("Running the tests.", None)], false),
        ]);
        let models = codex(http.clone());
        let mut context = context_with_prompt();
        context.model.config = serde_json::from_value(json!({
            "effort": "high",
            "tools": [{ "type": "web_search" }],
        }))
        .unwrap();
        context.tools.push(ModelTool {
            key: ToolKey::Tool("test-tool".into()),
            description: Some("A test tool.".into()),
            input_schema: JsonObject::new(),
            is_async: false,
        });
        let input = [ModelInput::User(
            MessageOrigin::Client,
            vec![ContentBlock::Text("Run the tests.".into())],
        )];

        let compacted = futures_executor::block_on(models.compact(
            &context,
            None,
            &input,
            Some("Keep the test commands."),
        ))
        .unwrap();
        futures_executor::block_on(
            models
                .generate(&context, None, &compacted.input)
                .try_collect::<Vec<_>>(),
        )
        .unwrap();

        assert_eq!(
            compacted.usage,
            ModelUsage {
                input: 8,
                output: 3,
                cache_read: 4,
                cache_write: 2,
                context: 11,
            }
        );
        let requests = http.requests();
        assert_eq!(requests.len(), 2);
        for request in &requests {
            assert_eq!(
                request.uri(),
                "https://chatgpt.com/backend-api/codex/responses"
            );
            assert_eq!(request.headers()["session-id"], "1");
            assert_eq!(
                request.headers()["x-codex-beta-features"],
                "remote_compaction_v2"
            );
            assert_eq!(request.headers()["originator"], "fleet");
        }
        let compact: Value = serde_json::from_slice(requests[0].body()).unwrap();
        let generate: Value = serde_json::from_slice(requests[1].body()).unwrap();
        let developer = json!({
            "type": "message",
            "role": "developer",
            "content": "Be helpful.",
        });
        assert!(compact.get("instructions").is_none());
        assert_eq!(compact["tools"], generate["tools"]);
        assert_eq!(compact["reasoning"], generate["reasoning"]);
        assert_eq!(
            compact["input"],
            json!([
                developer,
                {
                    "type": "message",
                    "role": "user",
                    "content": [{ "type": "input_text", "text": "Run the tests." }],
                },
                {
                    "type": "message",
                    "role": "developer",
                    "content": "Keep the test commands.",
                },
                { "type": "compaction_trigger" },
            ])
        );
        assert!(compact.get("context_management").is_none());
        assert_eq!(compact["store"], false);
        assert_eq!(compact["stream"], true);
        assert!(generate.get("instructions").is_none());
        assert_eq!(generate["input"], json!([checkpoint, developer]));
    }

    #[test]
    fn compact_preserves_http_error_kinds() {
        for (status, code, kind) in [
            (
                StatusCode::UNAUTHORIZED,
                "invalid_api_key",
                ModelsErrorKind::Other,
            ),
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "server_error",
                ModelsErrorKind::Other,
            ),
            (
                StatusCode::BAD_REQUEST,
                "context_length_exceeded",
                ModelsErrorKind::ContextTooLong,
            ),
        ] {
            let body = json!({
                "error": {
                    "code": code,
                },
            });
            let http = TestHttp::new([json_response(status, &body), json_response(status, &body)]);
            let context = context();
            for models in [models(http.clone()), codex(http.clone())] {
                let error = futures_executor::block_on(models.compact(&context, None, &[], None))
                    .unwrap_err();
                assert_eq!(error.kind(), kind);
            }
            assert_eq!(http.requests().len(), 2);
        }
    }

    #[test]
    fn compact_rejects_incomplete_and_unsafe_streamed_output() {
        let checkpoint = json!({
            "type": "compaction",
            "encrypted_content": "opaque",
        });
        let done = json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": checkpoint,
        });
        for response in [
            sse(core::slice::from_ref(&done)),
            sse(&[
                done,
                json!({
                    "type": "response.completed",
                    "response": {},
                }),
            ]),
            response(core::slice::from_ref(&checkpoint), true),
            response(&[checkpoint.clone(), checkpoint.clone()], false),
            response(&[checkpoint, message("Unexpected", None)], false),
            sse(&[]),
            sse(&[json!({
                "type": "response.output_item.added",
                "output_index": 0,
                "item": {
                    "type": "compaction",
                    "encrypted_content": "partial-context",
                },
            })]),
            response(
                &[
                    message("The task is finished.", None),
                    json!({
                        "type": "compaction",
                        "encrypted_content": "later-context",
                    }),
                ],
                false,
            ),
            response(
                &[json!({
                    "type": "function_call",
                    "call_id": "call_test",
                    "name": "test-tool",
                    "arguments": "{}",
                    "status": "completed",
                })],
                false,
            ),
            response(
                &[json!({
                    "type": "compaction",
                    "encrypted_content": "",
                })],
                false,
            ),
            response(
                &[json!({
                    "type": "compaction",
                    "encrypted_content": "partial-context",
                    "status": "incomplete",
                })],
                false,
            ),
            sse(&[json!({
                "type": "response.output_item.done",
                "output_index": 1,
                "item": {
                    "type": "compaction",
                    "encrypted_content": "later-context",
                },
            })]),
            sse(&[json!({
                "type": "response.completed",
                "response": {
                    "output": [],
                },
            })]),
        ] {
            let models = codex(TestHttp::new([response]));
            let context = context();

            let error =
                futures_executor::block_on(models.compact(&context, None, &[], None)).unwrap_err();

            assert_eq!(error.kind(), ModelsErrorKind::Other);
        }
    }

    #[test]
    fn compact_preserves_stream_error_kinds() {
        let models = codex(TestHttp::new([sse(&[
            json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": {
                    "type": "compaction",
                    "encrypted_content": "opaque",
                },
            }),
            json!({
                "type": "response.failed",
                "response": {
                    "error": {
                        "code": "context_length_exceeded",
                    },
                },
            }),
        ])]));
        let context = context();

        let error =
            futures_executor::block_on(models.compact(&context, None, &[], None)).unwrap_err();

        assert_eq!(error.kind(), ModelsErrorKind::ContextTooLong);
    }

    #[test]
    fn codex_keeps_session_affinity_across_retries_and_continuations() {
        let http = TestHttp::new([
            rejection(StatusCode::UNAUTHORIZED, &[]),
            response(&[message("Looking…", Some("commentary"))], false),
            response(&[message("Done.", None)], false),
            response(&[message("Hi.", None)], false),
        ]);
        let credentials = RefreshingCredentials::new(true);
        let models = OpenAiModels::codex(http.clone(), &credentials, "openai", Vec::new()).unwrap();
        let mut context = context();
        for id in [1, 2] {
            context.agent_id = id.into();
            futures_executor::block_on(
                models.generate(&context, None, &[]).try_collect::<Vec<_>>(),
            )
            .unwrap();
        }

        let requests = http.requests();
        assert_eq!(requests.len(), 4);
        for (request, session) in requests.iter().zip(["1", "1", "1", "2"]) {
            assert_eq!(request.headers()["session-id"], session);
            assert_eq!(request.headers()["thread-id"], session);
            assert_eq!(request.headers()["x-client-request-id"], session);
            let body: Value = serde_json::from_slice(request.body()).unwrap();
            assert_eq!(body["prompt_cache_key"], session);
        }
        let first: Value = serde_json::from_slice(requests[0].body()).unwrap();
        assert_eq!(first["input"], json!([]));
        assert!(first.get("instructions").is_none());
    }

    #[test]
    fn codex_rejects_stored_continuations_before_sending() {
        let http = TestHttp::default();
        let models = codex(http.clone());
        let context = context();
        let continuation = ModelContinuation {
            provenance: models.provenance(&context),
            token: "resp_previous".into(),
        };

        let error =
            futures_executor::block_on(models.compact(&context, Some(&continuation), &[], None))
                .unwrap_err();

        assert_eq!(error.kind(), ModelsErrorKind::InvalidContinuation);
        assert!(http.requests().is_empty());
    }

    #[test]
    fn compact_preserves_image_references_for_replay() {
        use base64::Engine as _;

        let image = include_bytes!("../../fleet-store/tests/fixtures/image.png");
        let data_url = format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(image)
        );
        let blobs = fleet_store::Store::memory().unwrap();
        let id = super::inline::tests::upload(&blobs, image);
        let uri = fleet_kit::blob_uri(id);
        let retained = Value::Array(vec![
            json!({
                "type": "message",
                "role": "user",
                "content": [{
                    "type": "input_text",
                    "text": format!("Image reference: {uri} (Markdown: ![alt](URI) or [link](URI))"),
                }, {
                    "type": "input_image",
                    "image_url": data_url,
                }],
            });
            21
        ]);
        let http = TestHttp::new([
            json_response(
                StatusCode::OK,
                &json!({
                    "output": retained,
                    "usage": {
                        "input_tokens": 20,
                        "output_tokens": 5,
                    },
                }),
            ),
            response(&[message("Red and green.", None)], false),
        ]);
        let models = models(http.clone()).with_blobs(blobs);
        let context = context();
        let message = ModelInput::User(
            MessageOrigin::Client,
            vec![ContentBlock::Attachment(fleet_core::Attachment {
                blob_id: id,
                media_type: "image/png".into(),
                name: None,
            })],
        );
        let input = vec![message; 21];

        futures_executor::block_on(async {
            let compacted = models.compact(&context, None, &input, None).await.unwrap();
            let ModelInput::Compaction(_, state) = &compacted.input[0] else {
                panic!("expected compaction");
            };
            assert!(!state.redacted_content.as_ref().unwrap().contains("base64"));
            models
                .generate(&context, None, &compacted.input)
                .try_collect::<Vec<_>>()
                .await
                .unwrap();
        });

        let requests = http.requests();
        let compact: Value = serde_json::from_slice(requests[0].body()).unwrap();
        let generate: Value = serde_json::from_slice(requests[1].body()).unwrap();
        assert_eq!(compact["input"], retained);
        assert_eq!(generate["input"], retained);
    }

    #[test]
    fn missing_images_do_not_block_inference() {
        let http = TestHttp::new([response(&[message("OK", None)], false)]);
        let models = models(http.clone()).with_blobs(fleet_store::Store::memory().unwrap());
        let context = context();
        let input = [ModelInput::User(
            MessageOrigin::Client,
            vec![ContentBlock::Attachment(fleet_core::Attachment {
                blob_id: 1.into(),
                media_type: "image/png".into(),
                name: None,
            })],
        )];

        futures_executor::block_on(
            models
                .generate(&context, None, &input)
                .try_collect::<Vec<_>>(),
        )
        .unwrap();
        let request: Value = serde_json::from_slice(http.requests()[0].body()).unwrap();
        assert_eq!(
            request["input"][0]["content"][1]["text"],
            "[Image no longer available.]"
        );
    }

    #[test]
    fn request_sends_tool_output_content_as_is() {
        let models = models(TestHttp::default());
        let context = context();
        let input = [ModelInput::ToolResult(ToolResult {
            call_id: "read-image".into(),
            output: ToolOutput {
                content: vec![
                    ContentBlock::Text("Screenshot".into()),
                    ContentBlock::Attachment(fleet_core::Attachment {
                        blob_id: 1.into(),
                        media_type: "image/png".into(),
                        name: None,
                    }),
                ],
                structured_content: Some(json!({
                    "ok": false,
                })),
                is_error: true,
            },
        })];

        let (request, _) = models.request(&context, None, &input).unwrap();
        assert_eq!(
            Value::from(request.input),
            json!([{
                "type": "function_call_output",
                "call_id": "read-image",
                "output": [
                    {
                        "type": "input_text",
                        "text": "Screenshot",
                    },
                    {
                        "type": "input_text",
                        "text": "Image reference: fleet://blob/1 (Markdown: ![alt](URI) or [link](URI))",
                    },
                    {
                        "type": "input_image",
                        "image_url": "fleet://blob/1",
                    },
                ],
            }])
        );
    }

    #[test]
    fn request_sends_tool_output_content_without_structured_values() {
        let models = models(TestHttp::default());
        let context = context();
        let input = [ModelInput::ToolResult(ToolResult {
            call_id: "list".into(),
            output: ToolOutput {
                content: vec![ContentBlock::Text("Two files".into())],
                structured_content: Some(json!(["a", "b"])),
                is_error: false,
            },
        })];

        let (request, _) = models.request(&context, None, &input).unwrap();
        assert_eq!(
            Value::from(request.input),
            json!([{
                "type": "function_call_output",
                "call_id": "list",
                "output": [{
                    "type": "input_text",
                    "text": "Two files",
                }],
            }])
        );
    }

    struct RefreshingCredentials {
        retry: bool,
        challenges: Mutex<Vec<Option<String>>>,
    }

    impl RefreshingCredentials {
        const fn new(retry: bool) -> Self {
            Self {
                retry,
                challenges: Mutex::new(Vec::new()),
            }
        }

        fn challenges(&self) -> Vec<Option<String>> {
            self.challenges.lock().unwrap().clone()
        }
    }

    impl Credentials for &RefreshingCredentials {
        type Error = Infallible;

        fn get(&self) -> impl Future<Output = Result<HeaderMap, Self::Error>> + Send {
            let key = if self.retry && !self.challenges().is_empty() {
                "new"
            } else {
                "old"
            };
            let mut headers = HeaderMap::new();
            headers.insert(
                header::AUTHORIZATION,
                format!("Bearer {key}").parse().unwrap(),
            );
            core::future::ready(Ok(headers))
        }

        fn refresh(
            &self,
            rejected: &HeaderMap,
            challenge: Option<&str>,
        ) -> impl Future<Output = Result<bool, Self::Error>> + Send {
            assert_eq!(rejected[header::AUTHORIZATION], "Bearer old");
            self.challenges
                .lock()
                .unwrap()
                .push(challenge.map(Into::into));
            core::future::ready(Ok(self.retry))
        }
    }

    fn rejection(status: StatusCode, challenges: &[&[u8]]) -> Response<Body> {
        let mut response = json_response(status, &json!({ "error": { "message": "denied" } }));
        for challenge in challenges {
            response.headers_mut().append(
                header::WWW_AUTHENTICATE,
                HeaderValue::from_bytes(challenge).unwrap(),
            );
        }
        response
    }

    #[test]
    fn generate_refreshes_rejected_credentials_once() {
        let insufficient = "Bearer error=\"insufficient_scope\", scope=\"files\"";
        let cases = [
            (StatusCode::UNAUTHORIZED, None),
            (StatusCode::FORBIDDEN, Some(insufficient)),
        ];

        for (status, challenge) in cases {
            let challenges = Vec::from_iter(challenge.map(str::as_bytes));
            let http = TestHttp::new([
                rejection(status, &challenges),
                rejection(status, &challenges),
            ]);
            let credentials = RefreshingCredentials::new(true);
            let models =
                OpenAiModels::new(http.clone(), &credentials, OpenAiConfig::default()).unwrap();

            let error = futures_executor::block_on(
                models
                    .generate(&context(), None, &[])
                    .try_collect::<Vec<_>>(),
            )
            .unwrap_err();

            assert_eq!(error.kind(), ModelsErrorKind::Other);
            let requests = http.requests();
            assert_eq!(requests.len(), 2);
            assert_eq!(requests[0].headers()[header::AUTHORIZATION], "Bearer old");
            assert_eq!(requests[1].headers()[header::AUTHORIZATION], "Bearer new");
            assert_eq!(requests[0].body(), requests[1].body());
            assert_eq!(credentials.challenges(), [challenge.map(str::to_owned)]);
        }
    }

    #[test]
    fn rejections_report_their_challenges() {
        let insufficient = "Bearer error=\"insufficient_scope\", scope=\"files\"";
        let cases: [(_, &[&[u8]], &[_]); 10] = [
            (StatusCode::UNAUTHORIZED, &[], &[None]),
            (
                StatusCode::UNAUTHORIZED,
                &[b"Bearer realm=\"\xff\""],
                &[None],
            ),
            (
                StatusCode::UNAUTHORIZED,
                &[insufficient.as_bytes()],
                &[Some(insufficient)],
            ),
            (
                StatusCode::UNAUTHORIZED,
                &[b"Basic realm=\"files\"", b"Bearer"],
                &[Some("Basic realm=\"files\", Bearer")],
            ),
            (
                StatusCode::FORBIDDEN,
                &[insufficient.as_bytes()],
                &[Some(insufficient)],
            ),
            (
                StatusCode::FORBIDDEN,
                &[b"Basic realm=\"files\", bearer scope=\"files\""],
                &[Some("Basic realm=\"files\", bearer scope=\"files\"")],
            ),
            (
                StatusCode::FORBIDDEN,
                &[b"Basic realm=\"a, b\", Bearer scope=\"files\""],
                &[Some("Basic realm=\"a, b\", Bearer scope=\"files\"")],
            ),
            (StatusCode::FORBIDDEN, &[b"Basic realm=\"bearer\""], &[]),
            (
                StatusCode::FORBIDDEN,
                &[b"Basic realm=\"files, bearer x\""],
                &[],
            ),
            (StatusCode::FORBIDDEN, &[], &[]),
        ];

        for (status, challenges, reported) in cases {
            let http = TestHttp::new([rejection(status, challenges)]);
            let credentials = RefreshingCredentials::new(false);
            let models =
                OpenAiModels::new(http.clone(), &credentials, OpenAiConfig::default()).unwrap();

            let error = futures_executor::block_on(
                models
                    .generate(&context(), None, &[])
                    .try_collect::<Vec<_>>(),
            )
            .unwrap_err();

            assert_eq!(
                error.to_string(),
                format!(
                    "OpenAI request failed with HTTP {status} for request request-test: denied"
                ),
            );
            assert_eq!(http.requests().len(), 1);
            assert_eq!(
                credentials.challenges(),
                Vec::from_iter(
                    reported
                        .iter()
                        .map(|challenge| challenge.map(str::to_owned))
                ),
            );
        }
    }

    #[test]
    fn rejections_are_reported_when_their_body_cannot_be_read() {
        let challenge = "Bearer error=\"insufficient_scope\", scope=\"files\"";
        let response = Response::builder()
            .status(StatusCode::FORBIDDEN)
            .header(header::WWW_AUTHENTICATE, challenge)
            .body(stream::iter(vec![Err(io::ErrorKind::UnexpectedEof.into())]))
            .unwrap();
        let credentials = RefreshingCredentials::new(false);
        let models = OpenAiModels::new(
            TestHttp::new([response]),
            &credentials,
            OpenAiConfig::default(),
        )
        .unwrap();

        let error = futures_executor::block_on(
            models
                .generate(&context(), None, &[])
                .try_collect::<Vec<_>>(),
        )
        .unwrap_err();

        assert_eq!(error.to_string(), "failed to read model response body");
        assert_eq!(credentials.challenges(), [Some(challenge.into())]);
    }
}
