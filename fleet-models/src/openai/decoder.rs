use super::{
    api,
    citations::{self, Citations},
};
use crate::{OpenAiError, ToolNames};
use fleet_core::{
    ModelOutput, ModelProvenance, ModelProviderToolCall, ModelReasoning, ModelRefusal,
    ModelResponse, ModelResponseChunk, ModelTool, ModelUsage, ModelsErrorKind, Recovery, ToolCall,
};
use serde::Deserialize as _;
use serde_json::Value;
use std::collections::BTreeMap;

pub enum Step {
    Chunk(ModelResponseChunk),
    Continue,
    Video,
    Skip,
}

enum Start {
    Text(Citations),
    Reasoning,
    ToolCall(String, String),
    WebSearch(String),
    Clock(String, String),
    Timing(String),
    Video(String),
}

pub struct Decoder<'a> {
    tools: &'a [ModelTool],
    names: ToolNames,
    provenance: ModelProvenance,
    store: bool,
    started: Vec<Start>,
    output: BTreeMap<u32, ModelOutput>,
    raw_output: BTreeMap<u32, (Value, Option<Value>)>,
    offset: u32,
    last_phase: Option<api::Phase>,
    has_tool_call: bool,
    usage: Option<ModelUsage>,
    videos: super::video::Videos,
    has_video: bool,
}

impl<'a> Decoder<'a> {
    pub const fn new(
        tools: &'a [ModelTool],
        names: ToolNames,
        provenance: ModelProvenance,
        store: bool,
    ) -> Self {
        Self {
            tools,
            names,
            provenance,
            store,
            started: Vec::new(),
            output: BTreeMap::new(),
            raw_output: BTreeMap::new(),
            offset: 0,
            last_phase: None,
            has_tool_call: false,
            videos: super::video::Videos::new(),
            has_video: false,
            usage: None,
        }
    }

    pub fn set_videos(&mut self, videos: super::video::Videos) {
        self.store &= videos.is_empty();
        self.videos = videos;
    }

    pub async fn decode(
        &mut self,
        event: api::Event,
        media: Option<&dyn super::video::Processor>,
    ) -> Result<Step, OpenAiError> {
        let chunk = match event {
            api::Event::OutputAdded { output_index, item } => {
                let item = api::Output::deserialize(item)
                    .map_err(|error| OpenAiError::source("failed to decode model output", error))?;
                return self.start(output_index, item);
            }
            api::Event::TextDelta {
                output_index,
                delta,
            } => {
                let index = self.index(output_index)?;
                let Start::Text(citations) = self.pending_mut(index)? else {
                    return Err(protocol("text delta does not belong to a text block"));
                };
                let delta = citations.push(&delta);
                if delta.is_empty() {
                    return Ok(Step::Skip);
                }
                ModelResponseChunk::TextDelta(index, delta)
            }
            api::Event::ReasoningDelta {
                output_index,
                delta,
            } => {
                let index = self.index(output_index)?;
                if !matches!(self.pending(index)?, Start::Reasoning) {
                    return Err(protocol(
                        "reasoning delta does not belong to a reasoning block",
                    ));
                }
                ModelResponseChunk::ReasoningDelta(index, delta)
            }
            api::Event::ToolInputDelta {
                output_index,
                delta,
            } => {
                let index = self.index(output_index)?;
                if !matches!(self.pending(index)?, Start::ToolCall(..)) {
                    return Err(protocol("tool input delta does not belong to a tool call"));
                }
                ModelResponseChunk::ToolInputDelta(index, delta)
            }
            api::Event::OutputDone { output_index, item } => {
                return self.finish_output(output_index, item, media).await;
            }
            api::Event::Completed { response } => return self.finish(response, false),
            api::Event::Incomplete { response } => return self.finish(response, true),
            api::Event::Failed { .. } | api::Event::Error { .. } => {
                return Err(protocol("model response failed"));
            }
            api::Event::Unknown => return Ok(Step::Skip),
        };

        Ok(Step::Chunk(chunk))
    }

    pub fn refusal(&mut self, error: OpenAiError) -> Result<ModelResponseChunk, OpenAiError> {
        let (message, usage) = error.refusal().ok_or(error)?;
        if let Some(usage) = usage {
            self.record_usage(usage);
        }
        Ok(ModelResponseChunk::Refused(ModelRefusal {
            message: message.into(),
            provenance: self.provenance.clone(),
            usage: self.usage,
        }))
    }

    pub fn continuation(&mut self) -> Result<Vec<Value>, OpenAiError> {
        let offset = u32::try_from(self.started.len())
            .map_err(|error| OpenAiError::source("too many model output blocks", error))?;
        if offset == self.offset {
            return Err(protocol("model response made no progress"));
        }

        self.offset = offset;
        self.last_phase = None;
        self.has_tool_call = false;
        self.has_video = false;
        Ok(core::mem::take(&mut self.raw_output)
            .into_values()
            .flat_map(|(item, result)| core::iter::once(item).chain(result))
            .collect())
    }

    fn index(&self, output_index: u32) -> Result<u32, OpenAiError> {
        self.offset
            .checked_add(output_index)
            .ok_or_else(|| protocol("model output index is too large"))
    }

    fn pending(&self, index: u32) -> Result<&Start, OpenAiError> {
        if self.output.contains_key(&index) {
            return Err(protocol("model output block has already ended"));
        }
        self.started
            .get(index as usize)
            .ok_or_else(|| protocol("model output block has not started"))
    }

    fn pending_mut(&mut self, index: u32) -> Result<&mut Start, OpenAiError> {
        if self.output.contains_key(&index) {
            return Err(protocol("model output block has already ended"));
        }
        self.started
            .get_mut(index as usize)
            .ok_or_else(|| protocol("model output block has not started"))
    }

    fn start(&mut self, output_index: u32, item: api::Output) -> Result<Step, OpenAiError> {
        let index = self.index(output_index)?;
        if index as usize != self.started.len() {
            return Err(protocol("model output blocks are out of order"));
        }

        let (start, chunk) = match item {
            api::Output::Message { .. } => (
                Start::Text(Citations::default()),
                ModelResponseChunk::TextStart(index),
            ),
            api::Output::Reasoning { .. } => {
                (Start::Reasoning, ModelResponseChunk::ReasoningStart(index))
            }
            api::Output::FunctionCall { call_id, name, .. } => {
                let chunk = ModelResponseChunk::ToolCallStart(
                    index,
                    call_id.clone().into(),
                    self.names.key(&name),
                );
                (Start::ToolCall(call_id, name), chunk)
            }
            api::Output::Timing { id } => {
                self.started.push(Start::Timing(id));
                return Ok(Step::Skip);
            }
            api::Output::ClockCall { id, call_id } => {
                let chunk = ModelResponseChunk::ProviderToolCallStart(
                    index,
                    call_id.clone().into(),
                    "clock".into(),
                );
                (Start::Clock(id, call_id), chunk)
            }
            api::Output::Video { id } => {
                let chunk = ModelResponseChunk::ProviderToolCallStart(
                    index,
                    id.clone().into(),
                    "video_read".into(),
                );
                (Start::Video(id), chunk)
            }
            api::Output::WebSearchCall { id, .. } => {
                let chunk = ModelResponseChunk::ProviderToolCallStart(
                    index,
                    id.clone().into(),
                    "web_search".into(),
                );
                (Start::WebSearch(id), chunk)
            }
        };
        self.started.push(start);
        Ok(Step::Chunk(chunk))
    }

    async fn finish_output(
        &mut self,
        output_index: u32,
        mut item: Value,
        media: Option<&dyn super::video::Processor>,
    ) -> Result<Step, OpenAiError> {
        let mut result = None;
        let index = self.index(output_index)?;
        let output = api::Output::deserialize(&item)
            .map_err(|error| OpenAiError::source("failed to decode model output", error))?;
        let output = match (self.pending(index)?, output) {
            (Start::Text(_), api::Output::Message { phase, content }) => {
                self.last_phase = phase;
                let text = content
                    .into_iter()
                    .map(|content| match content {
                        api::Content::OutputText { text } => text,
                        api::Content::Refusal { refusal } => refusal,
                    })
                    .collect::<String>();
                ModelOutput::Text(citations::strip(&text))
            }
            (
                Start::Reasoning,
                api::Output::Reasoning {
                    id,
                    summary,
                    encrypted_content,
                },
            ) => ModelOutput::Reasoning(ModelReasoning {
                content: (!summary.is_empty()).then(|| {
                    summary
                        .into_iter()
                        .map(|api::Summary::SummaryText { text }| text)
                        .collect::<Vec<_>>()
                        .join("\n")
                }),
                redacted_content: encrypted_content,
                attestation: Some(id),
            }),
            (
                Start::ToolCall(id, tool),
                api::Output::FunctionCall {
                    call_id,
                    name,
                    arguments,
                    status,
                },
            ) if *id == call_id && *tool == name => {
                if status.is_some_and(|status| status != "completed") {
                    return Ok(Step::Skip);
                }
                self.has_tool_call = true;
                self.tool_call(call_id, &name, &arguments)?
            }
            (Start::WebSearch(start_id), api::Output::WebSearchCall { id, status, action })
                if *start_id == id =>
            {
                let content = match status.as_str() {
                    "completed" => action.as_ref().and_then(web_search_content),
                    "failed" => Some("Web search failed.".into()),
                    _ => return Ok(Step::Skip),
                };
                ModelOutput::ProviderToolCall(ModelProviderToolCall {
                    call_id: id.into(),
                    name: "web_search".into(),
                    content,
                    payload: item.to_string(),
                })
            }
            (Start::Timing(start), api::Output::Timing { id }) if *start == id => {
                ModelOutput::Opaque(item.to_string())
            }
            (Start::Clock(start, call), api::Output::ClockCall { id, call_id })
                if *start == id && *call == call_id =>
            {
                ModelOutput::ProviderToolCall(ModelProviderToolCall {
                    call_id: call_id.into(),
                    name: "clock".into(),
                    content: None,
                    payload: item.to_string(),
                })
            }
            (Start::Video(start), api::Output::Video { id }) if *start == id => {
                let (call, output) = self.videos.record(id, &mut item, media).await?;
                self.has_video = true;
                result = Some(output);
                ModelOutput::ProviderToolCall(call)
            }
            _ => return Err(protocol("model output does not match its start")),
        };

        self.raw_output.insert(index, (item, result));
        let step = if matches!(output, ModelOutput::Opaque(_)) {
            Step::Skip
        } else {
            Step::Chunk(ModelResponseChunk::OutputEnd(index, output.clone()))
        };
        self.output.insert(index, output);
        Ok(step)
    }

    fn tool_call(
        &self,
        id: String,
        name: &str,
        arguments: &str,
    ) -> Result<ModelOutput, OpenAiError> {
        let key = self.names.key(name);
        Ok(ModelOutput::ToolCall(ToolCall {
            id: id.into(),
            is_async: self
                .tools
                .iter()
                .find(|tool| tool.key == key)
                .is_some_and(|tool| tool.is_async),
            tool: key,
            input: serde_json::from_str(arguments)
                .map_err(|error| OpenAiError::source("failed to decode tool input", error))?,
        }))
    }

    const fn record_usage(&mut self, mut usage: ModelUsage) -> ModelUsage {
        if let Some(previous) = self.usage {
            usage.input = previous.input.saturating_add(usage.input);
            usage.output = previous.output.saturating_add(usage.output);
            usage.cache_read = previous.cache_read.saturating_add(usage.cache_read);
            usage.cache_write = previous.cache_write.saturating_add(usage.cache_write);
        }
        self.usage = Some(usage);
        usage
    }

    fn finish(&mut self, response: api::Response, incomplete: bool) -> Result<Step, OpenAiError> {
        if incomplete {
            match response
                .incomplete_details
                .as_ref()
                .map(|detail| detail.reason.as_str())
            {
                Some("max_output_tokens") => {}
                Some("reasoning_deadline_exceeded") => {
                    return Err(protocol("persistent reasoning deadline exceeded")
                        .with_recovery(Recovery::Never));
                }
                _ => return Err(protocol("model response stopped before completion")),
            }
        }
        if response.error.is_some() || self.output.len() != self.started.len() {
            return Err(protocol("model response did not finish all output blocks"));
        }

        let usage = response
            .usage
            .ok_or_else(|| protocol("model response has no token usage"))?;
        let usage = self.record_usage(usage.into());

        if !self.has_tool_call && self.has_video {
            return Ok(Step::Video);
        }
        if !self.has_tool_call && (incomplete || self.last_phase == Some(api::Phase::Commentary)) {
            return Ok(Step::Continue);
        }

        let continuation_token = if self.store {
            Some(
                response
                    .id
                    .filter(|id| !id.is_empty())
                    .ok_or_else(|| protocol("stored model response has no ID"))?,
            )
        } else {
            None
        };
        Ok(Step::Chunk(ModelResponseChunk::ResponseEnd(
            ModelResponse {
                output: core::mem::take(&mut self.output).into_values().collect(),
                usage,
                provenance: self.provenance.clone(),
                continuation_token,
            },
        )))
    }
}

fn web_search_content(action: &Value) -> Option<String> {
    match action.get("type")?.as_str()? {
        "search" => {
            let queries = action
                .get("queries")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>();
            let query = if queries.is_empty() {
                action.get("query")?.as_str()?.to_owned()
            } else {
                queries.join("; ")
            };
            Some(format!("Search: {query}"))
        }
        "open_page" => Some(format!("Open: {}", action.get("url")?.as_str()?)),
        "find_in_page" => Some(format!(
            "Find {} in {}",
            action.get("pattern")?.as_str()?,
            action.get("url")?.as_str()?,
        )),
        _ => None,
    }
}

const fn protocol(message: &'static str) -> OpenAiError {
    OpenAiError::new(ModelsErrorKind::Other, message)
}
