use crate::{
    AgentId, Failure, MAX_BYTES,
    bindings::fleet::providers::{
        call_state,
        types::{ToolAccessError, ToolAccessErrorKind},
    },
    inspection::{self, Detail, Entry},
};
use serde::Deserialize;
use serde_json::{Value, json};

const TYPES: [&str; 6] = [
    "input",
    "model_response",
    "tool_call_detached",
    "tool_result",
    "turn_end",
    "compaction",
];
const REASONS: [&str; 4] = ["completed", "interrupted", "tool_requested", "refused"];

pub fn schema(agent: &Value) -> Value {
    json!({
        "agent":agent,
        "after": {"type":"string", "description":"Exclusive cursor or now for a future-only wait."},
        "before": {"type":"string"},
        "wait": {"type":"boolean"},
        "direction":{"enum":["forward","backward"]},
        "types":{"type":"array","items":{"enum":TYPES}},
        "reasons":{"type":"array","items":{"enum":REASONS},"description":"Only matching turn ends."},
        "detail":{"enum":["summary","conversation","full"],"description":"Previews (default), conversation or also tool arguments and results."},
        "max_bytes":{"type":"integer","minimum":512,"maximum":MAX_BYTES,"default":8192},
        "event":{"type":"string","description":"One exact cursor for chunk retrieval."},
        "offset":{"type":"integer","minimum":0}
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Query {
    agent: Option<String>,
    after: Option<String>,
    before: Option<String>,
    direction: Option<String>,
    #[serde(default)]
    wait: bool,
    #[serde(default)]
    types: Vec<String>,
    #[serde(default)]
    reasons: Vec<String>,
    detail: Option<String>,
    max_bytes: Option<usize>,
    event: Option<String>,
    offset: Option<u64>,
}

impl Query {
    fn matches(&self, entry: &Entry) -> bool {
        (self.types.is_empty() || self.types.contains(&entry.kind))
            && (self.reasons.is_empty()
                || entry
                    .reason
                    .as_ref()
                    .is_some_and(|reason| self.reasons.contains(reason)))
    }

    fn backward(&self) -> Result<bool, Failure> {
        if self.wait
            && (self.event.is_some()
                || self.before.is_some()
                || self.direction.as_deref() == Some("backward"))
        {
            return Err(Failure::Invalid("Waits read forward only.".into()));
        }
        if self.event.is_some()
            && (self.direction.is_some()
                || self.after.is_some()
                || self.before.is_some()
                || !self.types.is_empty()
                || !self.reasons.is_empty())
            || self.event.is_none() && self.offset.is_some()
        {
            return Err(Failure::Invalid(
                "Use event and offset without filters or direction.".into(),
            ));
        }
        if self
            .types
            .iter()
            .any(|kind| !TYPES.contains(&kind.as_str()))
            || self
                .reasons
                .iter()
                .any(|reason| !REASONS.contains(&reason.as_str()))
            || (!self.reasons.is_empty()
                && !self.types.is_empty()
                && !self.types.iter().any(|kind| kind == "turn_end"))
        {
            return Err(Failure::Invalid(
                "Invalid event types or turn end reasons.".into(),
            ));
        }
        match self.direction.as_deref() {
            None if self.after.is_none() => Ok(self.before.is_some()),
            None | Some("forward") if self.before.is_none() => Ok(false),
            Some("backward") if self.after.is_none() => Ok(true),
            _ => Err(Failure::Invalid(
                "Use after for forward reads or before for backward reads.".into(),
            )),
        }
    }
}

fn state_error(error: &ToolAccessError) -> Failure {
    let message = format!(
        "Failed to access the inspection checkpoint: {}",
        error.message
    );
    match error.kind {
        ToolAccessErrorKind::BudgetExceeded | ToolAccessErrorKind::ScopeClosed => {
            Failure::Invalid(message)
        }
        _ => Failure::Other(message),
    }
}

async fn now(agent: AgentId) -> Result<Option<String>, Failure> {
    if let Some(bytes) = call_state::get()
        .await
        .map_err(|error| state_error(&error))?
    {
        let (high, low, after): (u64, u64, Option<String>) = serde_json::from_slice(&bytes)
            .map_err(|error| Failure::Other(format!("Invalid inspection checkpoint: {error}")))?;
        if (high, low) != (agent.high, agent.low) {
            return Err(Failure::Invalid(
                "The checkpoint belongs to a different agent.".into(),
            ));
        }
        return Ok(after);
    }
    let after = inspection::latest(agent).await?;
    let bytes = serde_json::to_vec(&(agent.high, agent.low, &after)).expect("cursor serializes");
    call_state::checkpoint(bytes)
        .await
        .map_err(|error| state_error(&error))?;
    Ok(after)
}

pub async fn read(caller: AgentId, input: &str) -> Result<(String, usize), Failure> {
    let query: Query = crate::parse(input)?;
    let agent = query
        .agent
        .as_deref()
        .map(crate::id)
        .transpose()?
        .unwrap_or(caller);
    let backward = query.backward()?;
    let limit = query.max_bytes.unwrap_or(8192);
    if !(512..=MAX_BYTES).contains(&limit) {
        return Err(Failure::Invalid(format!(
            "max_bytes must be between 512 and {MAX_BYTES}."
        )));
    }
    let detail = match query.detail.as_deref() {
        None | Some("summary") => Detail::Summary,
        Some("conversation") => Detail::Conversation,
        Some("full") => Detail::Full,
        _ => return Err(Failure::Invalid("Invalid detail level.".into())),
    };
    if let Some(cursor) = &query.event {
        let id = crate::decimal(cursor)?;
        let offset = query.offset.unwrap_or(0);
        let from = id.checked_sub(1).map(|n| n.to_string());
        let entry = inspection::event(agent, from, false, detail, offset)
            .await?
            .filter(|e| e.cursor == id.to_string())
            .ok_or_else(|| Failure::Invalid("Event not found.".into()))?;
        return Ok((chunk(&entry, offset, limit, false), limit));
    }
    let mut next = match query.after.as_deref().or(query.before.as_deref()) {
        Some("now") if query.wait => now(agent).await?,
        Some(value) => Some(crate::decimal(value)?.to_string()),
        None => None,
    };
    if query.wait {
        return wait(agent, &query, next, detail, limit).await;
    }
    let mut events = Vec::<Value>::new();
    let mut remaining = limit.saturating_sub(96);
    let mut more = true;
    for _ in 0..128 {
        let Some(entry) = inspection::event(agent, next.clone(), backward, detail, 0).await? else {
            more = false;
            break;
        };
        if query.matches(&entry) {
            if entry.bytes >= remaining as u64 {
                if events.is_empty() {
                    return Ok((chunk(&entry, 0, limit, true), limit));
                }
                break;
            }
            remaining = remaining.saturating_sub(entry.data.len().saturating_add(1));
            events.push(
                serde_json::from_str(&entry.data)
                    .map_err(|error| Failure::Other(error.to_string()))?,
            );
        }
        next = Some(entry.cursor);
    }
    Ok((
        json!({"events":events,"next":next,"more":more}).to_string(),
        limit,
    ))
}

async fn wait(
    agent: AgentId,
    query: &Query,
    mut after: Option<String>,
    detail: Detail,
    limit: usize,
) -> Result<(String, usize), Failure> {
    loop {
        let Some(entry) = inspection::wait_event(agent, after.clone(), detail).await? else {
            return Ok((
                json!({"events":[],"next":after,"ended":true}).to_string(),
                limit,
            ));
        };
        if query.matches(&entry) {
            if entry.bytes >= limit.saturating_sub(96) as u64 {
                return Ok((chunk(&entry, 0, limit, true), limit));
            }
            let event: Value = serde_json::from_str(&entry.data)
                .map_err(|error| Failure::Other(error.to_string()))?;
            return Ok((
                json!({"events":[event],"next":entry.cursor,"ended":false}).to_string(),
                limit,
            ));
        }
        after = Some(entry.cursor);
    }
}

fn chunk(entry: &Entry, offset: u64, limit: usize, more: bool) -> String {
    let page = |data: &str, next: Option<u64>| {
        json!({
            "events": [], "next": entry.cursor, "more": more,
            "chunk": {
                "cursor": entry.cursor, "offset": offset, "next_offset": next,
                "bytes": entry.bytes, "data": data,
            }
        })
        .to_string()
    };
    let mut remaining = limit.saturating_sub(page("", Some(u64::MAX)).len());
    let mut size = 0_usize;
    for ch in entry.data.chars() {
        let cost = match ch {
            '"' | '\\' => 2,
            _ => ch.len_utf8(),
        };
        let Some(left) = remaining.checked_sub(cost) else {
            break;
        };
        remaining = left;
        size = size.saturating_add(ch.len_utf8());
    }
    let end = offset.saturating_add(size as u64);
    let data = entry.data.get(..size).expect("character boundary");
    page(data, (end < entry.bytes).then_some(end))
}
