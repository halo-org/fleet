//! Token usage by UTC hour, maintained with all feature sets.

use crate::{StoreError, data, records::AgentRecord};
use redb::{ReadableTable as _, TableDefinition, WriteTransaction};
use serde::{Deserialize, Serialize};

/// Usage keyed by the start of its hour in Unix milliseconds, the provider and model IDs, the role
/// name and the kind of model call. Usage with an unknown model has no provider and model.
pub const USAGE: TableDefinition<UsageKey, &[u8]> = TableDefinition::new("usage");
pub const MODEL_RESPONSE: u8 = 1;
pub const COMPACTION: u8 = 2;
pub const HOUR: u64 = 3_600_000;

type UsageKey = (u64, Option<(&'static str, &'static str)>, &'static str, u8);

/// Token totals and the number of model calls.
#[derive(Default, Serialize, Deserialize)]
pub struct UsageRecord {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub requests: u64,
}

impl UsageRecord {
    pub const fn add(&mut self, other: &Self) {
        self.input = self.input.saturating_add(other.input);
        self.output = self.output.saturating_add(other.output);
        self.cache_read = self.cache_read.saturating_add(other.cache_read);
        self.cache_write = self.cache_write.saturating_add(other.cache_write);
        self.requests = self.requests.saturating_add(other.requests);
    }
}

impl From<&data::ModelUsage> for UsageRecord {
    fn from(usage: &data::ModelUsage) -> Self {
        Self {
            input: usage.input.into(),
            output: usage.output.into(),
            cache_read: usage.cache_read.into(),
            cache_write: usage.cache_write.into(),
            requests: 1,
        }
    }
}

/// Adds the reported usage of a generation.
pub fn record_response(
    transaction: &WriteTransaction,
    agent: &AgentRecord,
    provenance: &data::ModelProvenance,
    usage: &data::ModelUsage,
) -> Result<(), StoreError> {
    record(
        transaction,
        crate::agents::now_millis(),
        Some(provenance),
        &agent.agent.role.name,
        MODEL_RESPONSE,
        usage,
    )
}

/// Adds the usage of an appended compaction under the model its input names.
pub fn record_compaction(
    transaction: &WriteTransaction,
    agent: &AgentRecord,
    compaction: &data::Compaction,
) -> Result<(), StoreError> {
    record(
        transaction,
        crate::agents::now_millis(),
        compaction_model(&compaction.input),
        &agent.agent.role.name,
        COMPACTION,
        &compaction.usage,
    )
}

/// Adds a model call's usage to the hour containing `now`.
pub fn record(
    transaction: &WriteTransaction,
    now: u64,
    model: Option<&data::ModelProvenance>,
    role: &str,
    kind: u8,
    tokens: &data::ModelUsage,
) -> Result<(), StoreError> {
    let hour = now.saturating_sub(now % HOUR);
    let model = model.map(|model| (model.provider_id.as_str(), model.model_id.as_str()));
    let key = (hour, model, role, kind);
    let mut usage = transaction.open_table(USAGE)?;
    let mut record = usage
        .get(&key)?
        .map(|value| serde_json::from_slice::<UsageRecord>(value.value()))
        .transpose()?
        .unwrap_or_default();
    record.add(&tokens.into());
    usage.insert(&key, serde_json::to_vec(&record)?.as_slice())?;
    Ok(())
}

/// Returns the model that produced a compaction, if its compacted input names exactly one.
fn compaction_model(input: &[data::ModelInput]) -> Option<&data::ModelProvenance> {
    let mut models = input.iter().filter_map(|input| match input {
        data::ModelInput::Compaction(model, _) => Some(model),
        data::ModelInput::User(_)
        | data::ModelInput::UserFromToolCall(..)
        | data::ModelInput::Assistant(..)
        | data::ModelInput::ToolCallDetached(_)
        | data::ModelInput::ToolResult(_)
        | data::ModelInput::TurnEnd(_) => None,
    });
    let model = models.next()?;
    models.all(|other| other == model).then_some(model)
}
