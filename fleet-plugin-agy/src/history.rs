use crate::{
    ModelCompaction, ModelContinuation, ModelInput, ModelsError, ModelsErrorKind,
    bindings::fleet::providers::types::{
        ContentBlock, MessageOrigin, ModelOutput, ModelProvenance, TurnEnd,
    },
};
use serde::{Deserialize, Serialize};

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
    Earlier(String),
    Rebuild,
    Summary,
    EarlierSummary,
    Imported,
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
        let next = prefix.get(index.saturating_add(1));
        return Ok(match checkpoint {
            Checkpoint::Native(token) if next.is_some() => {
                if !matches!(next, Some(ModelInput::TurnEnd(TurnEnd::Completed))) {
                    return Err(crate::stall("cannot switch back to unfinished agy work"));
                }
                Checkpoint::Earlier(token)
            }
            Checkpoint::Summary if next.is_some() => Checkpoint::EarlierSummary,
            _ => checkpoint,
        });
    }
    Ok(Checkpoint::Imported)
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
        let (prefix, _) = split(&input);
        if prefix.is_empty() {
            return Ok(input);
        }
        let checkpoint = ModelCompaction {
            content: Some(transcript(prefix, provider)?),
            redacted_content: Some(
                serde_json::to_string(&checkpoint(prefix, provider)?)
                    .expect("checkpoints contain only strings"),
            ),
            attestation: None,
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

pub fn transcript(input: &[ModelInput], provider: &str) -> Result<String, ModelsError> {
    let mut lines = Vec::new();
    let mut remaining = LIMIT.saturating_sub(2);
    let mut visible = false;
    let mut push = |line: Line| {
        if remaining == 0 {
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
        if encoded.len() > remaining {
            remaining = 0;
            return;
        }
        visible |= text;
        remaining = remaining.saturating_sub(encoded.len().saturating_add(1));
        lines.push(encoded);
    };
    for item in input.iter().rev() {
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
    lines.reverse();
    Ok(format!("[{}]", lines.join(",")))
}
