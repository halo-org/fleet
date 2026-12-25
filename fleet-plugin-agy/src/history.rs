use crate::{
    ModelCompaction, ModelContinuation, ModelInput, ModelsError, ModelsErrorKind,
    bindings::fleet::providers::types::{
        ContentBlock, MessageOrigin, ModelOutput, ModelProvenance, TurnEnd,
    },
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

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
        if let Checkpoint::Interrupted { call: Some(id), .. } = &checkpoint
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

fn background(prefix: &[ModelInput]) -> BTreeMap<&str, usize> {
    let mut calls = BTreeMap::new();
    for (index, item) in prefix.iter().enumerate() {
        match item {
            ModelInput::ToolCallDetached(result) => {
                calls.insert(result.call_id.as_str(), index);
            }
            ModelInput::Assistant((_, output)) => {
                for block in output {
                    if let ModelOutput::ToolCall(call) = block
                        && call.is_async
                    {
                        calls.insert(call.id.as_str(), index);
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

/// The earliest background call behind a late result or tool message in the delta.
pub fn hidden_call(prefix: &[ModelInput], delta: &[ModelInput]) -> Option<usize> {
    let calls = background(prefix);
    delta
        .iter()
        .filter_map(|item| match item {
            ModelInput::ToolResult(result) => calls.get(result.call_id.as_str()).copied(),
            ModelInput::User((MessageOrigin::ToolCall(id), _)) => calls.get(id.as_str()).copied(),
            _ => None,
        })
        .min()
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

pub fn interrupted_call<'a>(
    prefix: &[ModelInput],
    delta: &'a [ModelInput],
) -> Result<Option<&'a str>, ModelsError> {
    let mut call = None;
    let mut background = background(prefix);
    for item in delta {
        let result = match item {
            ModelInput::User(_) => continue,
            ModelInput::ToolResult(result)
                if background.remove(result.call_id.as_str()).is_some() =>
            {
                continue;
            }
            ModelInput::ToolResult(result) => result,
            ModelInput::ToolCallDetached(result) => {
                background.insert(result.call_id.as_str(), 0);
                result
            }
            _ => break,
        };
        if call.replace(result.call_id.as_str()).is_some() || ready_session(prefix).is_some() {
            if prefix.is_empty() {
                return Err(crate::invalid_continuation());
            }
            if prefix
                .iter()
                .any(|item| matches!(item, ModelInput::Compaction(_)))
            {
                return Err(invalid_compaction());
            }
            return Err(crate::stall(
                "ambiguous tool results before agy interruption",
            ));
        }
    }
    if let Some(held) = held_call(prefix) {
        if call != Some(held) {
            return Err(crate::stall("mismatched interrupted agy tool call"));
        }
    } else if call.is_some()
        && matches!(prefix.last(), Some(ModelInput::Compaction((_, saved))) if saved.content.is_some())
    {
        return Err(invalid_compaction());
    }
    Ok(call)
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
        interrupted_call(prefix, later)?.map(str::to_owned)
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
        if previous.provenance.provider_id != provider || previous.token.starts_with("agy:") {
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
        if matches!(prefix.last(), Some(ModelInput::Assistant((source, _))) if source.provider_id == provider)
            && delta
                .iter()
                .any(|item| !matches!(item, ModelInput::User(_)))
        {
            interrupted_call(prefix, delta)?;
        }
        let prefix = hidden_call(prefix, delta).map_or(prefix, |index| {
            let (before, _) = prefix.split_at(index);
            split(before).0
        });
        if prefix.is_empty() {
            return Ok(input);
        }
        let saved = checkpoint(prefix, provider)?;
        let call = match &saved {
            Checkpoint::Interrupted { call, .. } => call.as_deref(),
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
            ModelInput::TurnEnd(TurnEnd::Completed | TurnEnd::Refused(_))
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
