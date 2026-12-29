use crate::{
    ModelCompaction, ModelContinuation, ModelInput, ModelsError, ModelsErrorKind,
    bindings::fleet::providers::types::{
        ContentBlock, MessageOrigin, ModelOutput, ModelProvenance, ToolCall, ToolKey, ToolResult,
        TurnEnd,
    },
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

const LIMIT: usize = 32 * 1024;
const BLOCK_LIMIT: usize = 4 * 1024;

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Line {
    User(String),
    Assistant(String),
    Summary(String),
    Interrupted,
    ToolActivity,
}

pub fn invalid_compaction() -> ModelsError {
    ModelsError {
        kind: ModelsErrorKind::InvalidCompaction,
        ..crate::error("agy needs Fleet history before this checkpoint")
    }
}

/// The last response anchors the native session. Its entire delta stays live.
pub fn split(input: &[ModelInput]) -> (&[ModelInput], &[ModelInput]) {
    let end = input
        .iter()
        .rposition(|item| matches!(item, ModelInput::Assistant(_) | ModelInput::Compaction(_)));
    input.split_at(end.map_or(0, |i| i.saturating_add(1)))
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Checkpoint {
    Native(String),
    Ready(String),
    Earlier(String),
    ToolRequested {
        anchor: String,
        call: String,
    },
    Interrupted {
        anchor: String,
        completed: bool,
        call: Option<String>,
        interrupts: usize,
    },
    Rebuild,
    Summary,
    EarlierSummary,
    Imported,
}

impl Checkpoint {
    pub const fn accepts_callback(&self) -> bool {
        matches!(self, Self::Native(_) | Self::Rebuild)
    }
}

pub fn interrupts(input: &[ModelInput]) -> usize {
    input
        .iter()
        .filter(|item| matches!(item, ModelInput::TurnEnd(TurnEnd::Interrupted)))
        .count()
}

pub fn checkpoint(prefix: &[ModelInput], provider: &str) -> Result<Checkpoint, ModelsError> {
    for (index, item) in prefix.iter().enumerate().rev() {
        let checkpoint = match item {
            ModelInput::Assistant((source, output)) if source.provider_id == provider => output
                .iter()
                .find_map(|block| match block {
                    ModelOutput::Opaque(value) if value.starts_with("agy:") => {
                        Some(Checkpoint::Native(value.clone()))
                    }
                    _ => None,
                })
                .unwrap_or(Checkpoint::Rebuild),
            ModelInput::Compaction((source, checkpoint)) if source.provider_id != provider => {
                if checkpoint.content.is_none() {
                    return Err(invalid_compaction());
                }
                Checkpoint::Summary
            }
            ModelInput::Compaction((_, checkpoint)) => {
                let data = checkpoint
                    .redacted_content
                    .as_ref()
                    .ok_or_else(invalid_compaction)?;
                if checkpoint.content.is_none() {
                    Checkpoint::Native(data.clone())
                } else {
                    serde_json::from_str(data).map_err(|_| invalid_compaction())?
                }
            }
            _ => continue,
        };
        let (before, later) = prefix.split_at(index.saturating_add(1));
        if let Checkpoint::Interrupted { call: Some(id), .. }
        | Checkpoint::ToolRequested { call: id, .. } = &checkpoint
            && held_call(before) != Some(id.as_str())
        {
            return Err(invalid_compaction());
        }
        return earlier(checkpoint, before, later);
    }
    Ok(Checkpoint::Imported)
}

pub fn ready_session(prefix: &[ModelInput]) -> Option<&str> {
    let ModelInput::Assistant((_, output)) = prefix.last()? else {
        return None;
    };
    match output.as_slice() {
        [ModelOutput::Opaque(session)] if !session.starts_with("agy:") => Some(session),
        _ => None,
    }
}

fn background(prefix: &[ModelInput]) -> BTreeSet<&str> {
    let mut calls = BTreeSet::new();
    for item in prefix {
        match item {
            ModelInput::ToolCallDetached(result) => {
                calls.insert(result.call_id.as_str());
            }
            ModelInput::Assistant((_, output)) => {
                for block in output {
                    if let ModelOutput::ToolCall(call) = block
                        && call.is_async
                    {
                        calls.insert(call.id.as_str());
                    }
                }
            }
            ModelInput::ToolResult(result) => {
                calls.remove(result.call_id.as_str());
            }
            _ => {}
        }
    }
    calls
}

fn held_call(prefix: &[ModelInput]) -> Option<&str> {
    match prefix.last()? {
        ModelInput::Assistant((_, output)) => output.iter().find_map(|block| match block {
            ModelOutput::ToolCall(call) if !call.is_async => Some(call.id.as_str()),
            _ => None,
        }),
        ModelInput::Compaction((_, checkpoint)) => {
            checkpoint.attestation.as_deref()?.strip_prefix("agy:call:")
        }
        _ => None,
    }
}

pub struct Callback<'a> {
    pub index: usize,
    pub result: &'a ToolResult,
    pub detached: bool,
}

pub struct ToolInput<'a> {
    pub callback: Option<Callback<'a>>,
    /// Identifying background input requires evidence before the delta.
    pub needs_prefix: bool,
}

/// Only the checkpoint turn can supply a callback. A detach answers it once and
/// leaves the final result outstanding, even across a turn boundary.
pub fn tool_input<'a>(
    prefix: &[ModelInput],
    delta: &'a [ModelInput],
    native: bool,
) -> Result<ToolInput<'a>, ModelsError> {
    let ambiguous = || {
        if native && prefix.is_empty() {
            crate::invalid_continuation()
        } else if prefix
            .iter()
            .any(|item| matches!(item, ModelInput::Compaction(_)))
        {
            invalid_compaction()
        } else {
            crate::stall(
                "ambiguous or unmatched agy tool results; reconcile effects before continuing",
            )
        }
    };
    let mut calls = background(prefix);
    let needs_prefix = delta.iter().any(|item| match item {
        ModelInput::ToolResult(result) => calls.contains(result.call_id.as_str()),
        ModelInput::User((MessageOrigin::ToolCall(id), _)) => calls.contains(id.as_str()),
        _ => false,
    });
    let mut callback = None;
    let mut checkpoint_turn = native;
    let boundary = delta
        .iter()
        .rposition(|item| matches!(item, ModelInput::TurnEnd(_)));
    for (index, item) in delta.iter().enumerate() {
        let result = match item {
            ModelInput::TurnEnd(_) => {
                checkpoint_turn = false;
                continue;
            }
            ModelInput::User(_) => continue,
            ModelInput::ToolResult(result) => {
                if calls.remove(result.call_id.as_str()) {
                    continue;
                }
                result
            }
            ModelInput::ToolCallDetached(result) => {
                if !calls.insert(result.call_id.as_str()) {
                    return Err(ambiguous());
                }
                result
            }
            ModelInput::Assistant(_) | ModelInput::Compaction(_) => break,
        };
        if !checkpoint_turn && boundary.is_some_and(|end| index < end) {
            continue;
        }
        if !checkpoint_turn || callback.is_some() {
            return Err(ambiguous());
        }
        callback = Some(Callback {
            index,
            result,
            detached: matches!(item, ModelInput::ToolCallDetached(_)),
        });
    }
    let held = held_call(prefix);
    if let Some(reply) = &callback {
        let opaque = prefix.is_empty()
            || matches!(prefix.last(), Some(ModelInput::Compaction((_, saved))) if saved.content.is_none());
        if !opaque && held != Some(reply.result.call_id.as_str()) {
            return Err(ambiguous());
        }
    } else if held.is_some() && (native || boundary.is_none()) {
        return Err(crate::stall("unresolved tool call before agy recovery"));
    }
    Ok(ToolInput {
        callback,
        needs_prefix,
    })
}

fn earlier(
    mut checkpoint: Checkpoint,
    prefix: &[ModelInput],
    later: &[ModelInput],
) -> Result<Checkpoint, ModelsError> {
    let Some(next) = later.first() else {
        return Ok(checkpoint);
    };
    let interrupts = interrupts(later);
    let completed = matches!(checkpoint, Checkpoint::Earlier(_))
        || matches!(next, ModelInput::TurnEnd(TurnEnd::Completed));
    let anchor = match checkpoint {
        Checkpoint::Interrupted {
            interrupts: ref mut count,
            ..
        } => {
            *count = count.saturating_add(interrupts);
            return Ok(checkpoint);
        }
        Checkpoint::Native(anchor)
            if matches!(later,
            [ModelInput::ToolResult(result), ModelInput::TurnEnd(TurnEnd::ToolRequested), ..]
                if !result.output.is_error && held_call(prefix) == Some(result.call_id.as_str())) =>
        {
            return Ok(Checkpoint::ToolRequested {
                anchor,
                call: held_call(prefix).expect("matched held call").into(),
            });
        }
        Checkpoint::Native(token) | Checkpoint::Earlier(token) if interrupts > 0 => token,
        Checkpoint::Native(token) if completed => return Ok(Checkpoint::Earlier(token)),
        Checkpoint::Native(_) => {
            return Err(crate::stall("cannot switch back to unfinished agy work"));
        }
        Checkpoint::Rebuild if interrupts > 0 => {
            let Some(ModelInput::Assistant((_, output))) = prefix.last() else {
                return Err(invalid_compaction());
            };
            let Some(ModelOutput::Opaque(session)) = output.last() else {
                return Ok(Checkpoint::Rebuild);
            };
            session.clone()
        }
        Checkpoint::Summary => return Ok(Checkpoint::EarlierSummary),
        _ => return Ok(checkpoint),
    };
    let call = if completed {
        None
    } else {
        let first = later
            .split(|item| matches!(item, ModelInput::TurnEnd(_)))
            .next()
            .unwrap_or_default();
        tool_input(prefix, first, true)?
            .callback
            .map(|call| call.result.call_id.clone())
    };
    Ok(Checkpoint::Interrupted {
        anchor,
        completed,
        call,
        interrupts,
    })
}

pub fn compact(
    provider: &str,
    model: &str,
    continuation: Option<ModelContinuation>,
    mut input: Vec<ModelInput>,
) -> Result<Vec<ModelInput>, ModelsError> {
    let (source, checkpoint) = if let Some(previous) = continuation {
        if previous.provenance.provider_id != provider
            || previous.token.starts_with("agy:")
            || !split(&input).0.is_empty()
        {
            return Err(crate::invalid_continuation());
        }
        // Older responses have no replayable checkpoint in their output.
        (
            previous.provenance,
            ModelCompaction {
                content: None,
                redacted_content: Some(previous.token),
                attestation: None,
            },
        )
    } else {
        let (prefix, delta) = split(&input);
        let saved = checkpoint(prefix, provider)?;
        // A transcript cannot establish client provenance or the input that
        // produced a held call, even when an interruption discards its result.
        if prefix.is_empty()
            || (!delta.is_empty()
                && tool_input(prefix, delta, saved.accepts_callback())?.needs_prefix)
            || (saved.accepts_callback() && held_call(prefix).is_some())
            || (saved.accepts_callback()
                && ready_session(prefix).is_some()
                && !delta
                    .iter()
                    .any(|item| matches!(item, ModelInput::TurnEnd(_))))
        {
            return Ok(input);
        }
        let call = match &saved {
            Checkpoint::Interrupted { call, .. } => call.as_deref(),
            Checkpoint::ToolRequested { call, .. } => Some(call.as_str()),
            Checkpoint::Native(_) | Checkpoint::Rebuild => held_call(prefix),
            _ => None,
        };
        let checkpoint = ModelCompaction {
            content: Some(transcript(prefix, provider)?),
            redacted_content: Some(
                serde_json::to_string(&saved).expect("checkpoints contain only strings"),
            ),
            attestation: call.map(|id| format!("agy:call:{id}")),
        };
        let source = ModelProvenance {
            provider_id: provider.into(),
            model_id: model.into(),
        };
        input.drain(..prefix.len());
        (source, checkpoint)
    };
    input.insert(0, ModelInput::Compaction((source, checkpoint)));
    Ok(input)
}

fn excerpt(text: &str) -> String {
    let text = text.trim();
    if text.len() <= BLOCK_LIMIT {
        return text.to_owned();
    }
    let (head, _) = text.split_at(text.floor_char_boundary(BLOCK_LIMIT));
    format!("{head}…")
}

/// Context for a lost callback, never a checkpoint or part of a portable transcript.
#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Handoff {
    previous_clients: Vec<String>,
    current_clients: Vec<String>,
    recent_assistant: Vec<String>,
    prior_results: usize,
    prior_errors: usize,
    database_creations: usize,
    detached_task_hints: Vec<String>,
}

#[derive(Deserialize)]
struct Execute<'a> {
    task: &'a str,
    #[serde(rename = "background_after_ms")]
    _delay: u32,
}

impl Handoff {
    fn record(&mut self, call: &ToolCall, result: &ToolResult, detached: bool) {
        let name = match &call.tool {
            ToolKey::Tool(name) | ToolKey::Toolkit((_, name)) => name.as_str(),
        };
        if result.output.is_error {
            self.prior_errors = self.prior_errors.saturating_add(1);
        } else if detached {
            if name == "execute"
                && let Ok(Execute { task, .. }) = serde_json::from_str(&call.input)
                && !task.is_empty()
                && task.len() <= 128
                && task
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"._:-".contains(&c))
            {
                recent(&mut self.detached_task_hints, task.into(), 32);
            }
        } else {
            self.prior_results = self.prior_results.saturating_add(1);
            if name == "create_database" && call.input == "{}" {
                self.database_creations = self.database_creations.saturating_add(1);
            }
        }
    }
}

fn recent(lines: &mut Vec<String>, line: String, limit: usize) {
    if lines.len() == limit {
        lines.remove(0);
    }
    lines.push(line);
}

/// Keep the start of the assignment and recent corrections independently of tool volume.
fn client_text(input: &[ModelInput]) -> Vec<String> {
    let mut texts = Vec::new();
    for item in input {
        if let ModelInput::User((MessageOrigin::Client, blocks)) = item {
            for block in blocks {
                if let ContentBlock::Text(text) = block
                    && !text.trim().is_empty()
                {
                    if texts.len() == 4 {
                        texts.remove(1);
                    }
                    texts.push(excerpt(text));
                }
            }
        }
    }
    texts
}

pub fn handoff(prefix: &[ModelInput], provider: &str) -> Handoff {
    let start = prefix.iter().rposition(|item| match item {
        ModelInput::TurnEnd(end) => !matches!(end, TurnEnd::Completed | TurnEnd::ToolRequested),
        ModelInput::Assistant((source, _)) => source.provider_id != provider,
        ModelInput::Compaction(_) => true,
        _ => false,
    });
    let (_, input) = prefix.split_at(start.map_or(0, |i| i.saturating_add(1)));
    let turn = input
        .iter()
        .rposition(|item| matches!(item, ModelInput::TurnEnd(_)));
    let (previous, current) = input.split_at(turn.map_or(0, |i| i.saturating_add(1)));
    let mut context = Handoff {
        previous_clients: client_text(previous),
        current_clients: client_text(current),
        ..Handoff::default()
    };
    let mut pending = None;
    for item in input {
        match item {
            ModelInput::Assistant((_, output)) => {
                pending = None;
                for block in output {
                    match block {
                        ModelOutput::Text(text) if !text.trim().is_empty() => {
                            recent(&mut context.recent_assistant, excerpt(text), 3);
                        }
                        ModelOutput::ToolCall(call) if !call.is_async => pending = Some(call),
                        _ => {}
                    }
                }
            }
            ModelInput::TurnEnd(_) => pending = None,
            ModelInput::ToolResult(result) | ModelInput::ToolCallDetached(result) => {
                let Some(call) = pending.filter(|call| call.id == result.call_id) else {
                    continue;
                };
                pending = None;
                context.record(
                    call,
                    result,
                    matches!(item, ModelInput::ToolCallDetached(_)),
                );
            }
            _ => {}
        }
    }
    context
}

const fn reserve(remaining: &mut usize, line: &str) -> bool {
    let fits = line.len() <= *remaining;
    *remaining = remaining.saturating_sub(line.len().saturating_add(1));
    fits
}

pub fn transcript(input: &[ModelInput], provider: &str) -> Result<String, ModelsError> {
    let mut lines = Vec::new();
    let mut history_budget = LIMIT.saturating_sub(2);
    let mut task_budget = history_budget;
    let mut visible = false;
    let mut push = |line: Line, active: bool| {
        let instruction = active && matches!(line, Line::User(_));
        let remaining = if instruction {
            &mut task_budget
        } else {
            &mut history_budget
        };
        if *remaining == 0 {
            return;
        }
        let text = match &line {
            Line::User(text) | Line::Assistant(text) | Line::Summary(text) => {
                if text.is_empty() {
                    return;
                }
                true
            }
            Line::Interrupted | Line::ToolActivity => false,
        };
        let encoded = serde_json::to_string(&line)
            .expect("history lines contain only strings")
            .replace('<', "\\u003c")
            .replace('>', "\\u003e");
        if reserve(remaining, &encoded) {
            visible |= text;
            lines.push((instruction, encoded));
        }
    };
    let mut active = matches!(input.last(), Some(ModelInput::Assistant((source, output)))
        if source.provider_id == provider && output.iter().any(|block| matches!(block, ModelOutput::ToolCall(_))));
    for item in input.iter().rev() {
        if matches!(item, ModelInput::TurnEnd(_)) {
            active = false;
        }
        let mut push = |line| push(line, active);
        match item {
            ModelInput::User((MessageOrigin::Client, blocks)) => {
                for block in blocks.iter().rev() {
                    if let ContentBlock::Text(text) = block {
                        push(Line::User(excerpt(text)));
                    }
                }
            }
            ModelInput::Assistant((_, output)) => {
                for block in output.iter().rev() {
                    match block {
                        ModelOutput::Text(text) => push(Line::Assistant(excerpt(text))),
                        ModelOutput::ToolCall(_) | ModelOutput::ProviderToolCall(_) => {
                            push(Line::ToolActivity);
                        }
                        ModelOutput::Opaque(_) | ModelOutput::Reasoning(_) => {}
                    }
                }
            }
            ModelInput::Compaction((source, checkpoint)) => {
                let content = checkpoint
                    .content
                    .as_deref()
                    .ok_or_else(invalid_compaction)?;
                if source.provider_id != provider {
                    push(Line::Summary(excerpt(content)));
                    continue;
                }
                let previous: Vec<Line> =
                    serde_json::from_str(content).map_err(|_| invalid_compaction())?;
                for line in previous.into_iter().rev() {
                    push(line);
                }
            }
            ModelInput::TurnEnd(TurnEnd::Interrupted) => push(Line::Interrupted),
            ModelInput::TurnEnd(
                TurnEnd::Completed | TurnEnd::ToolRequested | TurnEnd::Refused(_),
            )
            | ModelInput::ToolResult(_)
            | ModelInput::ToolCallDetached(_)
            | ModelInput::User((MessageOrigin::ToolCall(_), _)) => {}
        }
    }
    if !visible {
        return Ok("[]".into());
    }
    let mut selected = Vec::new();
    for (instruction, line) in lines {
        if instruction || reserve(&mut task_budget, &line) {
            selected.push(line);
        }
    }
    selected.reverse();
    Ok(format!("[{}]", selected.join(",")))
}
