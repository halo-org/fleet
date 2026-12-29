use crate::{
    ContentBlock, Event, EventLog, EventPayload, MessageOrigin, ModelContext, ModelContinuation,
    ModelInput, ModelOutput, ModelsErrorKind, ToolCallId, ToolResult,
};
use alloc::{
    boxed::Box,
    collections::{BTreeMap, BTreeSet},
    vec::Vec,
};
use core::pin::Pin;
use futures_util::TryStream;

pub struct ModelRequest<'log, S> {
    event_log: &'log mut EventLog<S>,
    context: ModelContext,
    context_window: u32,
    continuation: Option<ModelContinuation>,
    input: Vec<ModelInput>,
    compacted_len: usize,
    should_compact: bool,
    include_continuation: bool,
    include_compaction: bool,
}

enum Recovery {
    None,
    Compact,
    RebuildWithoutContinuation,
    RebuildWithoutCompaction,
    ReduceInput,
}

impl<S> ModelRequest<'_, S> {
    pub const fn context(&self) -> &ModelContext {
        &self.context
    }

    pub const fn continuation(&self) -> Option<&ModelContinuation> {
        self.continuation.as_ref()
    }

    pub fn input(&self) -> &[ModelInput] {
        &self.input
    }

    pub const fn should_compact(&self) -> bool {
        self.should_compact
    }

    const fn recovery(&self, error_kind: ModelsErrorKind) -> Recovery {
        match error_kind {
            ModelsErrorKind::InvalidContinuation if self.include_continuation => {
                Recovery::RebuildWithoutContinuation
            }
            ModelsErrorKind::InvalidCompaction if self.include_compaction => {
                Recovery::RebuildWithoutCompaction
            }
            ModelsErrorKind::ContextTooLong if self.should_compact => Recovery::ReduceInput,
            ModelsErrorKind::ContextTooLong => Recovery::Compact,
            _ => Recovery::None,
        }
    }

    /// Trims tool text first, then removes the oldest quarter of messages by last activity.
    /// Keeps the latest client request and turn ends after the previous compaction.
    /// Treats the compaction as one unit, including any turn ends it retained.
    fn reduce_input(&mut self) -> bool {
        if self.trim_tool_output() {
            return true;
        }

        let mut calls = BTreeMap::new();
        let mut messages = 0_usize;
        let mut latest_client = None;
        let mut groups = Vec::with_capacity(self.input.len());
        groups.resize(self.compacted_len, None);
        for (index, item) in self.input.iter().enumerate().skip(self.compacted_len) {
            match item {
                ModelInput::User(MessageOrigin::Client, _) => latest_client = Some(index),
                ModelInput::Assistant(_, output) => {
                    for block in output {
                        if let ModelOutput::ToolCall(call) = block {
                            calls.insert(&call.id, index);
                        }
                    }
                }
                ModelInput::ToolCallDetached(result) | ModelInput::ToolResult(result) => {
                    groups.push(calls.get(&result.call_id).copied());
                    continue;
                }
                ModelInput::TurnEnd(_) => {
                    groups.push(None);
                    continue;
                }
                ModelInput::User(MessageOrigin::ToolCall(_), _) | ModelInput::Compaction(..) => {}
            }
            groups.push(Some(index));
            messages = messages.saturating_add(1);
        }
        if messages == 0 || (messages == 1 && self.compacted_len == 0) {
            return false;
        }

        let to_remove = messages.saturating_sub(1).div_ceil(4);
        let target = messages.saturating_sub(to_remove);
        let mut keep = BTreeSet::from_iter(latest_client);
        for group in groups.iter().rev().flatten() {
            if keep.len() == target {
                break;
            }
            keep.insert(*group);
        }
        if messages == 1 {
            self.input.drain(..self.compacted_len);
            groups.drain(..self.compacted_len);
            self.compacted_len = 0;
        }
        let mut groups = groups.into_iter();
        self.input.retain(|item| match groups.next().flatten() {
            Some(group) => keep.contains(&group),
            None => self.compacted_len != 0 || matches!(item, ModelInput::TurnEnd(_)),
        });
        true
    }

    /// Budgets roughly half the window for tool text at four bytes per token, newest first.
    fn trim_tool_output(&mut self) -> bool {
        const OMITTED: &str = "[Earlier tool output omitted]\n";
        let mut budget = usize::try_from(self.context_window)
            .unwrap_or(usize::MAX)
            .saturating_mul(2);
        let mut trimmed = false;
        for item in self.input.iter_mut().rev() {
            let (ModelInput::ToolCallDetached(result) | ModelInput::ToolResult(result)) = item
            else {
                continue;
            };
            for block in result.output.content.iter_mut().rev() {
                let ContentBlock::Text(text) = block else {
                    continue;
                };
                if text.len() > budget.max(OMITTED.len()) {
                    let tail = budget.saturating_sub(OMITTED.len());
                    let start = text.ceil_char_boundary(text.len().saturating_sub(tail));
                    text.replace_range(..start, OMITTED);
                    trimmed = true;
                }
                budget = budget.saturating_sub(text.len());
            }
        }
        trimmed
    }
}

impl<'log, S> ModelRequest<'log, S>
where
    S: TryStream<Ok = Event>,
    Pin<Box<S>>: TryStream<Ok = Event, Error = S::Error>,
{
    pub async fn prepare(
        event_log: &'log mut EventLog<S>,
        context: ModelContext,
        context_window: u32,
        should_compact: bool,
    ) -> Result<Self, S::Error> {
        let mut request = Self {
            event_log,
            context,
            context_window,
            continuation: None,
            input: Vec::new(),
            compacted_len: 0,
            should_compact,
            include_continuation: true,
            include_compaction: true,
        };

        request.rebuild_input().await?;

        Ok(request)
    }

    pub async fn recover(&mut self, error_kind: ModelsErrorKind) -> Result<bool, S::Error> {
        match self.recovery(error_kind) {
            Recovery::None => Ok(false),
            Recovery::Compact => {
                self.should_compact = true;
                Ok(true)
            }
            Recovery::RebuildWithoutContinuation => {
                self.include_continuation = false;
                self.rebuild_input().await?;
                Ok(true)
            }
            Recovery::RebuildWithoutCompaction => {
                self.include_continuation = false;
                self.include_compaction = false;
                self.should_compact = true;
                self.rebuild_input().await?;
                Ok(true)
            }
            Recovery::ReduceInput => {
                if self.continuation.is_some() {
                    self.include_continuation = false;
                    self.rebuild_input().await?;
                }

                Ok(self.reduce_input())
            }
        }
    }

    async fn rebuild_input(&mut self) -> Result<(), S::Error> {
        let mut input = Vec::new();
        let mut input_buffer = Vec::new();
        let mut continuation = None;
        let mut last_compacted_event = None;
        let mut unmatched_results = BTreeSet::new();
        let mut hidden_detach = None;

        for index in 0.. {
            let Some(event) = self.event_log.get(index).await? else {
                break;
            };

            if last_compacted_event.is_some_and(|cursor| cursor >= event.cursor) {
                break;
            }

            match &event.payload {
                EventPayload::Input(_, origin, content) => {
                    input_buffer.push(ModelInput::User(origin.clone(), content.clone()));
                }
                EventPayload::ModelResponse(response) => {
                    for output in &response.output {
                        if let ModelOutput::ToolCall(call) = output {
                            unmatched_results.remove(&call.id);
                        }
                    }

                    let can_use_continuation =
                        self.include_continuation && last_compacted_event.is_none();
                    let response_continuation = response
                        .continuation_token
                        .as_ref()
                        .filter(|_| can_use_continuation)
                        .map(|token| ModelContinuation {
                            token: token.clone(),
                            provenance: response.provenance.clone(),
                        });
                    let response_input =
                        ModelInput::Assistant(response.provenance.clone(), response.output.clone());

                    if let Some(response_continuation) = response_continuation {
                        if hidden_detach.is_none_or(|detach| detach < index) {
                            hidden_detach = self.hidden_detach(index, &unmatched_results).await?;
                        }

                        if hidden_detach.is_none() {
                            continuation = Some(response_continuation);
                            break;
                        }
                    }

                    input_buffer.push(response_input);
                }
                EventPayload::ToolCallDetached(call_id, output) => {
                    unmatched_results.remove(call_id);
                    input_buffer.push(ModelInput::ToolCallDetached(ToolResult {
                        call_id: call_id.clone(),
                        output: output.clone(),
                    }));
                }
                EventPayload::ToolResult(result) => {
                    unmatched_results.insert(result.call_id.clone());
                    input_buffer.push(ModelInput::ToolResult(result.clone()));
                }
                EventPayload::Compaction(compaction) => {
                    let can_use_compaction =
                        self.include_compaction && last_compacted_event.is_none();

                    if can_use_compaction {
                        last_compacted_event = Some(compaction.last_event);
                        input.clone_from(&compaction.input);
                    }
                }
                EventPayload::TurnEnd(end) => input_buffer.push(ModelInput::TurnEnd(end.clone())),
            }
        }

        self.compacted_len = input.len();
        input_buffer.reverse();
        input.extend(input_buffer);

        self.input = input;
        self.continuation = continuation;

        Ok(())
    }

    /// Returns the position of the detach of one of the given calls that precedes `index`.
    ///
    /// A continuation from the event at `index` would hide the detach that tells the model
    /// provider the calls' results come late. Calls replaced by a compaction count as async calls,
    /// unless the compaction retains their detaches.
    async fn hidden_detach(
        &mut self,
        index: usize,
        calls: &BTreeSet<ToolCallId>,
    ) -> Result<Option<usize>, S::Error> {
        let mut calls = calls.clone();
        let mut last_compacted_event = None;

        for index in index.saturating_add(1).. {
            if calls.is_empty() {
                break;
            }

            let Some(event) = self.event_log.get(index).await? else {
                break;
            };

            if last_compacted_event.is_some_and(|cursor| cursor >= event.cursor) {
                break;
            }

            match &event.payload {
                EventPayload::ModelResponse(response) => {
                    for output in &response.output {
                        if let ModelOutput::ToolCall(call) = output {
                            calls.remove(&call.id);
                        }
                    }
                }
                EventPayload::ToolCallDetached(call_id, _) if calls.contains(call_id) => {
                    return Ok(Some(index));
                }
                EventPayload::Compaction(compaction) => {
                    let retains_detach = compaction.input.iter().any(|input| {
                        matches!(input, ModelInput::ToolCallDetached(result) if calls.contains(&result.call_id))
                    });

                    if retains_detach {
                        return Ok(Some(index));
                    }

                    last_compacted_event.get_or_insert(compaction.last_event);
                }
                EventPayload::Input(..)
                | EventPayload::ToolCallDetached(..)
                | EventPayload::ToolResult(_)
                | EventPayload::TurnEnd(_) => {}
            }
        }

        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Compaction, Configured, JsonObject, ModelCompaction, ModelProvenance,
        ModelProviderToolCall, ModelRefusal, ModelResponse, ModelUsage, ToolCall, ToolKey,
        ToolOutput, TurnEnd,
    };
    use alloc::vec;
    use core::fmt;
    use futures_util::stream;

    const USAGE: ModelUsage = ModelUsage {
        input: 100,
        output: 20,
        cache_read: 0,
        cache_write: 0,
        context: 120,
    };

    fn context() -> ModelContext {
        ModelContext {
            model: Configured {
                name: "current-model".into(),
                config: JsonObject::new(),
            },
            agent_id: 1.into(),
            system_prompt: "system prompt".into(),
            tools: Vec::new(),
            role_extensions: JsonObject::new(),
        }
    }

    fn provenance() -> ModelProvenance {
        ModelProvenance {
            provider_id: "provider".into(),
            model_id: "previous-model".into(),
        }
    }

    fn input(cursor: u128, text: &str) -> Event {
        Event {
            cursor: cursor.into(),
            payload: EventPayload::Input(
                cursor.into(),
                MessageOrigin::Client,
                vec![ContentBlock::Text(text.into())],
            ),
        }
    }

    fn model_response(cursor: u128, continuation_token: &str) -> Event {
        Event {
            cursor: cursor.into(),
            payload: EventPayload::ModelResponse(ModelResponse {
                output: Vec::new(),
                usage: USAGE,
                provenance: provenance(),
                continuation_token: Some(continuation_token.into()),
            }),
        }
    }

    fn build(is_async: bool) -> ModelOutput {
        ModelOutput::ToolCall(ToolCall {
            id: "call".into(),
            tool: ToolKey::Tool("build".into()),
            is_async,
            input: JsonObject::new(),
        })
    }

    fn tool_call(cursor: u128, is_async: bool, continuation_token: &str) -> Event {
        Event {
            cursor: cursor.into(),
            payload: EventPayload::ModelResponse(ModelResponse {
                output: vec![build(is_async)],
                usage: USAGE,
                provenance: provenance(),
                continuation_token: Some(continuation_token.into()),
            }),
        }
    }

    fn tool_result(output: &str) -> ToolResult {
        ToolResult {
            call_id: "call".into(),
            output: ToolOutput {
                content: vec![ContentBlock::Text(output.into())],
                structured_content: None,
                is_error: false,
            },
        }
    }

    fn compacted_input(summary: &str) -> ModelInput {
        ModelInput::Compaction(
            provenance(),
            ModelCompaction {
                content: Some(summary.into()),
                redacted_content: None,
                attestation: None,
            },
        )
    }

    fn compaction(cursor: u128, last_event: u128, summary: &str) -> Event {
        Event {
            cursor: cursor.into(),
            payload: EventPayload::Compaction(Compaction {
                last_event: last_event.into(),
                input: vec![compacted_input(summary)],
                pending_tool_calls: Vec::new(),
                usage: USAGE,
            }),
        }
    }

    #[test]
    fn prepare_orders_input_chronologically() {
        let event_a = input(1, "first");
        let event_b = Event {
            cursor: 2.into(),
            payload: EventPayload::TurnEnd(TurnEnd::Completed),
        };
        let event_c = Event {
            cursor: 3.into(),
            payload: EventPayload::Input(
                3.into(),
                MessageOrigin::ToolCall("call".into()),
                vec![ContentBlock::Text("second".into())],
            ),
        };
        let expected = [
            ModelInput::User(
                MessageOrigin::Client,
                vec![ContentBlock::Text("first".into())],
            ),
            ModelInput::TurnEnd(TurnEnd::Completed),
            ModelInput::User(
                MessageOrigin::ToolCall("call".into()),
                vec![ContentBlock::Text("second".into())],
            ),
        ];

        let events = [event_c, event_b, event_a].map(Ok::<_, fmt::Error>);
        let stream = stream::iter(events);

        let mut event_log = EventLog::new(stream);

        futures_executor::block_on(async {
            let request = ModelRequest::prepare(&mut event_log, context(), 4096, false)
                .await
                .unwrap();
            assert_eq!(request.input(), &expected);
        });
    }

    #[test]
    fn turn_ends_distinguish_new_input_from_steering() {
        let refused = TurnEnd::Refused(ModelRefusal {
            message: "Request declined.".into(),
            provenance: provenance(),
            usage: None,
        });
        for end in [
            None,
            Some(TurnEnd::Completed),
            Some(TurnEnd::ToolRequested),
            Some(TurnEnd::Interrupted),
            Some(refused),
        ] {
            let events = [
                Some(input(4, "next")),
                end.clone().map(|end| Event {
                    cursor: 3.into(),
                    payload: EventPayload::TurnEnd(end),
                }),
                Some(Event {
                    cursor: 2.into(),
                    payload: EventPayload::ToolResult(tool_result("done")),
                }),
                Some(tool_call(1, true, "token")),
            ];
            let stream = stream::iter(events.into_iter().flatten().map(Ok::<_, fmt::Error>));
            let mut log = EventLog::new(stream);
            let mut expected = vec![ModelInput::ToolResult(tool_result("done"))];
            expected.extend(end.map(ModelInput::TurnEnd));
            expected.push(ModelInput::User(
                MessageOrigin::Client,
                vec![ContentBlock::Text("next".into())],
            ));

            futures_executor::block_on(async {
                let mut request = ModelRequest::prepare(&mut log, context(), 4096, false)
                    .await
                    .unwrap();
                assert_eq!(request.continuation().unwrap().token, "token");
                assert_eq!(request.input(), expected);

                request
                    .recover(ModelsErrorKind::InvalidContinuation)
                    .await
                    .unwrap();
                expected.insert(0, ModelInput::Assistant(provenance(), vec![build(true)]));
                assert_eq!(request.input(), expected);
            });
        }
    }

    #[test]
    fn prepare_preserves_provider_output_in_order() {
        let output = vec![
            ModelOutput::Opaque("first".into()),
            ModelOutput::ProviderToolCall(ModelProviderToolCall {
                call_id: "search-1".into(),
                name: "search".into(),
                content: Some("Found results".into()),
                payload: "opaque call".into(),
            }),
        ];
        let event = Event {
            cursor: 1.into(),
            payload: EventPayload::ModelResponse(ModelResponse {
                output: output.clone(),
                usage: USAGE,
                provenance: provenance(),
                continuation_token: None,
            }),
        };
        let expected = [ModelInput::Assistant(provenance(), output)];

        let events = [Ok::<_, fmt::Error>(event)];
        let stream = stream::iter(events);

        let mut event_log = EventLog::new(stream);

        futures_executor::block_on(async {
            let request = ModelRequest::prepare(&mut event_log, context(), 4096, false)
                .await
                .unwrap();
            assert_eq!(request.input(), &expected);
        });
    }

    #[test]
    fn prepare_uses_latest_continuation() {
        let event_a = model_response(1, "older");
        let event_b = model_response(2, "latest");
        let event_c = input(3, "follow-up");
        let continuation = ModelContinuation {
            token: "latest".into(),
            provenance: provenance(),
        };
        let expected = [ModelInput::User(
            MessageOrigin::Client,
            vec![ContentBlock::Text("follow-up".into())],
        )];

        let events = [event_c, event_b, event_a].map(Ok::<_, fmt::Error>);
        let stream = stream::iter(events);

        let mut event_log = EventLog::new(stream);

        futures_executor::block_on(async {
            let request = ModelRequest::prepare(&mut event_log, context(), 4096, false)
                .await
                .unwrap();
            assert_eq!(request.input(), &expected);
            assert_eq!(request.continuation(), Some(&continuation));
        });
    }

    #[test]
    fn prepare_replaces_compacted_input() {
        let event_a = input(1, "original input");
        let event_b = compaction(2, 1, "summary");
        let event_c = input(3, "follow-up");
        let expected = [
            compacted_input("summary"),
            ModelInput::User(
                MessageOrigin::Client,
                vec![ContentBlock::Text("follow-up".into())],
            ),
        ];

        let events = [event_c, event_b, event_a].map(Ok::<_, fmt::Error>);
        let stream = stream::iter(events);

        let mut event_log = EventLog::new(stream);

        futures_executor::block_on(async {
            let request = ModelRequest::prepare(&mut event_log, context(), 4096, false)
                .await
                .unwrap();
            assert_eq!(request.input(), &expected);
        });
    }

    #[test]
    fn prepare_keeps_detaches_before_their_late_results() {
        let detached = Event {
            cursor: 3.into(),
            payload: EventPayload::ToolCallDetached("call".into(), tool_result("Building").output),
        };
        let retained = Event {
            cursor: 2.into(),
            payload: EventPayload::Compaction(Compaction {
                last_event: 1.into(),
                input: vec![ModelInput::ToolCallDetached(tool_result("Building"))],
                pending_tool_calls: Vec::new(),
                usage: USAGE,
            }),
        };
        let cases = [
            (
                vec![
                    tool_call(2, false, "call"),
                    detached,
                    model_response(4, "detached"),
                ],
                Some("call"),
                vec![
                    ModelInput::ToolCallDetached(tool_result("Building")),
                    ModelInput::Assistant(provenance(), vec![]),
                ],
            ),
            (
                vec![tool_call(2, true, "call"), model_response(4, "later")],
                Some("later"),
                vec![],
            ),
            (
                vec![retained, model_response(4, "compacted")],
                None,
                vec![
                    ModelInput::ToolCallDetached(tool_result("Building")),
                    ModelInput::Assistant(provenance(), vec![]),
                ],
            ),
        ];

        for (mut events, token, mut expected) in cases {
            events.insert(0, input(1, "request"));
            events.push(Event {
                cursor: 5.into(),
                payload: EventPayload::ToolResult(tool_result("Built")),
            });
            events.reverse();
            expected.push(ModelInput::ToolResult(tool_result("Built")));

            let stream = stream::iter(events.into_iter().map(Ok::<_, fmt::Error>));

            let mut event_log = EventLog::new(stream);

            futures_executor::block_on(async {
                let request = ModelRequest::prepare(&mut event_log, context(), 4096, false)
                    .await
                    .unwrap();
                assert_eq!(request.input(), &expected);
                assert_eq!(
                    request
                        .continuation()
                        .map(|continuation| continuation.token.as_str()),
                    token
                );
            });
        }
    }

    #[test]
    fn prepare_propagates_stream_errors() {
        let events = [Err::<Event, _>(fmt::Error)];
        let stream = stream::iter(events);

        let mut event_log = EventLog::new(stream);

        futures_executor::block_on(async {
            let error = ModelRequest::prepare(&mut event_log, context(), 4096, false)
                .await
                .map(|_| ())
                .unwrap_err();
            assert_eq!(error, fmt::Error);
        });
    }

    #[test]
    fn recover_rebuilds_without_continuation() {
        let event_a = input(1, "request");
        let event_b = model_response(2, "continuation");
        let expected = [
            ModelInput::User(
                MessageOrigin::Client,
                vec![ContentBlock::Text("request".into())],
            ),
            ModelInput::Assistant(provenance(), vec![]),
        ];

        let events = [event_b, event_a].map(Ok::<_, fmt::Error>);
        let stream = stream::iter(events);

        let mut event_log = EventLog::new(stream);

        futures_executor::block_on(async {
            let mut request = ModelRequest::prepare(&mut event_log, context(), 4096, false)
                .await
                .unwrap();

            let recovered = request
                .recover(ModelsErrorKind::InvalidContinuation)
                .await
                .unwrap();
            assert!(recovered);
            assert_eq!(request.input(), &expected);
            assert_eq!(request.continuation(), None);
        });
    }

    #[test]
    fn recover_replays_a_result_whose_detach_was_compacted() {
        let compacted = Event {
            cursor: 3.into(),
            payload: EventPayload::Compaction(Compaction {
                last_event: 2.into(),
                input: vec![compacted_input("summary")],
                pending_tool_calls: vec![ToolCall {
                    id: "call".into(),
                    tool: ToolKey::Tool("build".into()),
                    is_async: true,
                    input: JsonObject::new(),
                }],
                usage: USAGE,
            }),
        };
        let events = [
            Event {
                cursor: 5.into(),
                payload: EventPayload::ToolResult(tool_result("Built")),
            },
            model_response(4, "after compaction"),
            compacted,
            Event {
                cursor: 2.into(),
                payload: EventPayload::ToolCallDetached(
                    "call".into(),
                    tool_result("Building").output,
                ),
            },
            tool_call(1, false, "before compaction"),
        ];
        let mut log = EventLog::new(stream::iter(events.map(Ok::<_, fmt::Error>)));

        futures_executor::block_on(async {
            let mut request = ModelRequest::prepare(&mut log, context(), 4096, false)
                .await
                .unwrap();
            let result = ModelInput::ToolResult(tool_result("Built"));
            assert_eq!(request.continuation().unwrap().token, "after compaction");
            assert_eq!(request.input(), core::slice::from_ref(&result));

            let recovered = request
                .recover(ModelsErrorKind::InvalidContinuation)
                .await
                .unwrap();
            assert!(recovered);
            assert_eq!(request.continuation(), None);
            assert_eq!(
                request.input(),
                [
                    compacted_input("summary"),
                    ModelInput::Assistant(provenance(), vec![]),
                    result,
                ]
            );
            assert!(!request.should_compact());
            let repeated = request
                .recover(ModelsErrorKind::InvalidContinuation)
                .await
                .unwrap();
            assert!(!repeated);
        });
    }

    #[test]
    fn recover_rebuilds_without_compaction() {
        let event_a = input(1, "original input");
        let event_b = model_response(2, "continuation");
        let event_c = compaction(3, 2, "summary");
        let expected = [
            ModelInput::User(
                MessageOrigin::Client,
                vec![ContentBlock::Text("original input".into())],
            ),
            ModelInput::Assistant(provenance(), vec![]),
        ];

        let events = [event_c, event_b, event_a].map(Ok::<_, fmt::Error>);
        let stream = stream::iter(events);

        let mut event_log = EventLog::new(stream);

        futures_executor::block_on(async {
            let mut request = ModelRequest::prepare(&mut event_log, context(), 4096, false)
                .await
                .unwrap();

            let recovered = request
                .recover(ModelsErrorKind::InvalidCompaction)
                .await
                .unwrap();
            assert!(recovered);
            assert_eq!(request.input(), &expected);
            assert_eq!(request.continuation(), None);
            assert!(request.should_compact());
        });
    }

    #[test]
    fn recover_requests_compaction_when_context_is_too_long() {
        let event = input(1, "request");

        let events = [Ok::<_, fmt::Error>(event)];
        let stream = stream::iter(events);

        let mut event_log = EventLog::new(stream);

        futures_executor::block_on(async {
            let mut request = ModelRequest::prepare(&mut event_log, context(), 4096, false)
                .await
                .unwrap();
            assert!(!request.should_compact());

            let recovered = request
                .recover(ModelsErrorKind::ContextTooLong)
                .await
                .unwrap();
            assert!(recovered);
            assert!(request.should_compact());
        });
    }

    #[test]
    fn recover_reduces_old_history_before_the_checkpoint() {
        let events = [
            input(7, "latest"),
            input(6, "fifth"),
            input(5, "fourth"),
            input(4, "third"),
            input(3, "second"),
            input(2, "first"),
            compaction(1, 0, "summary"),
        ];
        let mut log = EventLog::new(stream::iter(events.map(Ok::<_, fmt::Error>)));

        futures_executor::block_on(async {
            let mut request = ModelRequest::prepare(&mut log, context(), 4096, true)
                .await
                .unwrap();
            let original = request.input().to_vec();
            let too_long = ModelsErrorKind::ContextTooLong;

            for first in [3, 4, 5, 6] {
                let recovered = request.recover(too_long).await.unwrap();
                assert!(recovered);
                assert!(request.should_compact());
                assert_eq!(request.input()[0], compacted_input("summary"));
                assert_eq!(request.input()[1..], original[first..]);
            }
            let recovered = request.recover(too_long).await.unwrap();
            assert!(recovered);
            assert_eq!(request.input(), &original[6..]);
            let exhausted = request.recover(too_long).await.unwrap();
            assert!(!exhausted);
            assert_eq!(request.input(), &original[6..]);

            let rebuilt = ModelRequest::prepare(&mut log, context(), 4096, true)
                .await
                .unwrap();
            assert_eq!(rebuilt.input(), original);
        });
    }

    #[test]
    fn reduction_does_not_count_turn_ends_as_messages() {
        let events = [
            input(5, "latest"),
            Event {
                cursor: 4.into(),
                payload: EventPayload::TurnEnd(TurnEnd::Interrupted),
            },
            input(3, "older"),
            Event {
                cursor: 2.into(),
                payload: EventPayload::Compaction(Compaction {
                    last_event: 1.into(),
                    input: vec![
                        compacted_input("summary"),
                        ModelInput::TurnEnd(TurnEnd::Completed),
                    ],
                    pending_tool_calls: vec![],
                    usage: USAGE,
                }),
            },
            Event {
                cursor: 1.into(),
                payload: EventPayload::TurnEnd(TurnEnd::Completed),
            },
        ];
        let mut log = EventLog::new(stream::iter(events.map(Ok::<_, fmt::Error>)));
        futures_executor::block_on(async {
            let mut request = ModelRequest::prepare(&mut log, context(), 4096, true)
                .await
                .unwrap();
            let latest = ModelInput::User(
                MessageOrigin::Client,
                vec![ContentBlock::Text("latest".into())],
            );
            let end = ModelInput::TurnEnd(TurnEnd::Interrupted);
            let too_long = ModelsErrorKind::ContextTooLong;
            request.recover(too_long).await.unwrap();
            assert_eq!(
                request.input(),
                [
                    compacted_input("summary"),
                    ModelInput::TurnEnd(TurnEnd::Completed),
                    end.clone(),
                    latest.clone()
                ]
            );
            request.recover(too_long).await.unwrap();
            assert_eq!(request.input(), [end, latest]);
            let recovered = request.recover(too_long).await.unwrap();
            assert!(!recovered);
        });
    }

    #[test]
    fn recover_removes_a_call_with_its_detach_and_late_result() {
        let events = [
            Event {
                cursor: 6.into(),
                payload: EventPayload::ToolResult(tool_result("Built")),
            },
            input(5, "latest"),
            input(4, "middle"),
            Event {
                cursor: 3.into(),
                payload: EventPayload::ToolCallDetached(
                    "call".into(),
                    tool_result("Building").output,
                ),
            },
            tool_call(2, false, "continuation"),
            input(1, "original"),
        ];
        let mut log = EventLog::new(stream::iter(events.map(Ok::<_, fmt::Error>)));

        futures_executor::block_on(async {
            let mut request = ModelRequest::prepare(&mut log, context(), 4096, true)
                .await
                .unwrap();
            let too_long = ModelsErrorKind::ContextTooLong;
            assert!(request.continuation().is_some());
            let recovered = request.recover(too_long).await.unwrap();
            assert!(recovered);
            assert_eq!(request.continuation(), None);
            let recovered = request.recover(too_long).await.unwrap();
            assert!(recovered);
            let latest = ModelInput::User(
                MessageOrigin::Client,
                vec![ContentBlock::Text("latest".into())],
            );
            assert_eq!(
                request.input(),
                [
                    ModelInput::Assistant(provenance(), vec![build(false)]),
                    ModelInput::ToolCallDetached(tool_result("Building")),
                    latest.clone(),
                    ModelInput::ToolResult(tool_result("Built")),
                ]
            );

            let recovered = request.recover(too_long).await.unwrap();
            assert!(recovered);
            assert_eq!(request.input(), [latest]);
        });
    }

    #[test]
    fn recover_keeps_compacted_calls_with_their_results() {
        let result = Event {
            cursor: 5.into(),
            payload: EventPayload::ToolResult(tool_result("Built")),
        };
        let checkpoint = Event {
            cursor: 2.into(),
            payload: EventPayload::Compaction(Compaction {
                last_event: 1.into(),
                input: vec![
                    compacted_input("summary"),
                    ModelInput::Assistant(provenance(), vec![build(true)]),
                ],
                pending_tool_calls: Vec::new(),
                usage: USAGE,
            }),
        };
        let events = [result, input(4, "latest"), input(3, "older"), checkpoint];
        let mut log = EventLog::new(stream::iter(events.map(Ok::<_, fmt::Error>)));

        futures_executor::block_on(async {
            let mut request = ModelRequest::prepare(&mut log, context(), 4096, true)
                .await
                .unwrap();
            let mut expected = request.input().to_vec();
            expected.remove(2);
            let too_long = ModelsErrorKind::ContextTooLong;

            let recovered = request.recover(too_long).await.unwrap();
            assert!(recovered);
            assert_eq!(request.input(), expected);
            let recovered = request.recover(too_long).await.unwrap();
            assert!(recovered);
            assert_eq!(request.input(), &expected[2..3]);
        });
    }

    #[test]
    fn recover_keeps_the_end_of_large_tool_output_and_the_client_request() {
        let events = [
            Event {
                cursor: 4.into(),
                payload: EventPayload::ToolResult(tool_result("done")),
            },
            Event {
                cursor: 3.into(),
                payload: EventPayload::ToolCallDetached(
                    "call".into(),
                    tool_result(&"🦀".repeat(40)).output,
                ),
            },
            tool_call(2, false, "continuation"),
            input(1, "build"),
        ];
        let mut log = EventLog::new(stream::iter(events.map(Ok::<_, fmt::Error>)));

        futures_executor::block_on(async {
            let mut request = ModelRequest::prepare(&mut log, context(), 21, true)
                .await
                .unwrap();
            request
                .recover(ModelsErrorKind::InvalidContinuation)
                .await
                .unwrap();
            let history = request.input().to_vec();
            let too_long = ModelsErrorKind::ContextTooLong;

            let recovered = request.recover(too_long).await.unwrap();
            assert!(recovered);
            assert_eq!(request.input()[..2], history[..2]);
            assert_eq!(
                request.input()[2],
                ModelInput::ToolCallDetached(tool_result("[Earlier tool output omitted]\n🦀🦀"))
            );
            assert_eq!(request.input()[3], history[3]);

            let recovered = request.recover(too_long).await.unwrap();
            assert!(recovered);
            assert_eq!(request.input(), &history[..1]);
        });
    }

    #[test]
    fn recover_returns_false_for_other_errors() {
        let stream = stream::empty::<Result<Event, fmt::Error>>();

        let mut event_log = EventLog::new(stream);

        futures_executor::block_on(async {
            let mut request = ModelRequest::prepare(&mut event_log, context(), 4096, false)
                .await
                .unwrap();

            let recovered = request.recover(ModelsErrorKind::Other).await.unwrap();
            assert!(!recovered);
        });
    }

    #[test]
    fn recover_propagates_stream_errors() {
        let event = model_response(1, "continuation");

        let events = [Ok(event), Err(fmt::Error)];
        let stream = stream::iter(events);

        let mut event_log = EventLog::new(stream);

        futures_executor::block_on(async {
            let mut request = ModelRequest::prepare(&mut event_log, context(), 4096, false)
                .await
                .unwrap();

            let error = request
                .recover(ModelsErrorKind::InvalidContinuation)
                .await
                .unwrap_err();
            assert_eq!(error, fmt::Error);
        });
    }
}
