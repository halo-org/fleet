use crate::{
    Store, StoreError, data,
    records::{self, Records, ToolCallRecord},
    tool_access_records,
};
use fleet_core::{AgentId, JsonObject, ToolCallId, ToolKey, ToolOutput};
use fleet_kit::ToolAccessErrorKind;
use redb::{ReadableDatabase as _, ReadableTable as _};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

/// Receipts and state of the calls a caller makes through tool access within a driving call.
///
/// Access closes once the driving call is absent, resolved or being interrupted. Resolving the
/// driving call deletes its receipts and state. Receipts and state count toward a budget by the
/// size of their keys and values, shared by the nested callers within the driving call. Callers
/// must not forget a call while it runs.
///
/// Each caller has a generation, which starts at zero and advances with each checkpoint. A call
/// keeps the generation it started in until it is forgotten, so a key used again after it is
/// forgotten is a call of a later generation.
#[derive(Clone)]
pub struct ToolAccessScope {
    store: Store,
    agent: AgentId,
    call: ToolCallId,
    keys: Vec<(u64, String)>,
}

/// The receipt of a call through tool access.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolAccessReceipt {
    /// No attempt has started.
    New,
    /// An attempt started and stored no output.
    Started,
    /// The call's output.
    Completed(ToolOutput),
}

#[derive(Serialize, Deserialize)]
struct Receipt {
    request: [u8; 32],
    generation: u64,
    output: Option<data::ToolOutput>,
}

/// The generation of a receipt, read without its output.
#[derive(Deserialize)]
struct ReceiptGeneration {
    generation: u64,
}

impl Store {
    /// Grants access to the receipts and state of tool access within a driving tool call.
    #[must_use]
    pub fn tool_access_scope(&self, agent: AgentId, call: ToolCallId) -> ToolAccessScope {
        ToolAccessScope {
            store: self.clone(),
            agent,
            call,
            keys: Vec::new(),
        }
    }
}

impl ToolAccessScope {
    /// Scopes receipts and state to the call made through the given generations and keys.
    #[must_use]
    pub fn nested(mut self, keys: Vec<(u64, String)>) -> Self {
        self.keys = keys;
        self
    }

    /// Returns an error once access closes.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::ScopeClosed`] once access closes.
    pub async fn check_open(&self) -> Result<(), StoreError> {
        let agent = u128::from(self.agent);
        let call = self.call.to_string();
        self.store
            .worker()
            .call(move |worker| {
                let transaction = worker.database.begin_read()?;
                check_open(
                    &Records(transaction.open_table(records::RECORDS)?),
                    agent,
                    &call,
                )
            })
            .await
    }

    /// Returns the receipt of a call.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::ScopeClosed`] once access closes and
    /// [`StoreError::IdempotencyConflict`] when the key was used for another tool or input.
    pub async fn receipt(
        &self,
        key: &str,
        tool: &ToolKey,
        input: &JsonObject,
    ) -> Result<ToolAccessReceipt, StoreError> {
        let (agent, call, key) = self.receipt_key(key)?;
        let request = request(tool, input)?;
        self.store
            .worker()
            .call(move |worker| {
                let transaction = worker.database.begin_read()?;
                let records = Records(transaction.open_table(records::RECORDS)?);
                check_open(&records, agent, &call)?;
                Ok(receipt(&records, &key, request)?.map_or(ToolAccessReceipt::New, Into::into))
            })
            .await
    }

    /// Records that a call starts unless it has an output, and returns its receipt from before
    /// with the generation of the call.
    ///
    /// A call without a receipt starts in the caller's current generation.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::ScopeClosed`] once access closes,
    /// [`StoreError::IdempotencyConflict`] when the key was used for another tool or input and
    /// [`StoreError::BudgetExceeded`] when the scope exceeds the budget.
    pub async fn start(
        &self,
        key: &str,
        tool: &ToolKey,
        input: &JsonObject,
        budget: u64,
    ) -> Result<(ToolAccessReceipt, u64), StoreError> {
        let (agent, call, key) = self.receipt_key(key)?;
        let state = tool_access_records::key(agent, &(&call, &self.keys))?;
        let request = request(tool, input)?;
        self.store
            .worker()
            .call(move |worker| {
                let transaction = worker.database.begin_write()?;
                let started = {
                    let mut records = Records(transaction.open_table(records::RECORDS)?);
                    check_open(&records, agent, &call)?;
                    let previous = receipt(&records, &key, request)?;
                    if let Some(Receipt {
                        generation,
                        output: Some(output),
                        ..
                    }) = previous
                    {
                        return Ok((ToolAccessReceipt::Completed(output.into()), generation));
                    }
                    let size = tool_access_records::key(agent, &(&call,))?;
                    let mut bytes = records.get::<u64>(&size)?.unwrap_or(0);
                    if bytes > budget {
                        return Err(StoreError::BudgetExceeded);
                    }
                    if let Some(previous) = previous {
                        (ToolAccessReceipt::Started, previous.generation)
                    } else {
                        let generation = generation(&records, &state)?;
                        let value = serde_json::to_vec(&Receipt {
                            request,
                            generation,
                            output: None,
                        })?;
                        records.0.insert(key.as_slice(), value.as_slice())?;
                        bytes = bytes.saturating_add(len(&key)).saturating_add(len(&value));
                        records.put(&size, &bytes)?;
                        (ToolAccessReceipt::New, generation)
                    }
                };
                transaction.commit()?;
                Ok(started)
            })
            .await
    }

    /// Stores the output of a call started in a generation and returns the call's stored output.
    ///
    /// An output that another attempt stored first is kept. A call that was forgotten or started
    /// again with another tool or input stores nothing.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::ScopeClosed`] once access closes.
    pub async fn complete(
        &self,
        key: &str,
        generation: u64,
        tool: &ToolKey,
        input: &JsonObject,
        output: &ToolOutput,
    ) -> Result<ToolOutput, StoreError> {
        let (agent, call, key) = self.receipt_key(key)?;
        let request = request(tool, input)?;
        let output = data::ToolOutput::from(output.clone());
        self.store
            .worker()
            .call(move |worker| {
                let transaction = worker.database.begin_write()?;
                let output = {
                    let mut records = Records(transaction.open_table(records::RECORDS)?);
                    check_open(&records, agent, &call)?;
                    let Some(previous) = records.0.get(key.as_slice())?.map(|value| {
                        let bytes = len(value.value());
                        serde_json::from_slice::<Receipt>(value.value()).map(|value| (value, bytes))
                    }) else {
                        return Ok(output.into());
                    };
                    let (previous, previous_bytes) = previous?;
                    if previous.request != request || previous.generation != generation {
                        return Ok(output.into());
                    }
                    if let Some(output) = previous.output {
                        return Ok(output.into());
                    }
                    let value = serde_json::to_vec(&Receipt {
                        request,
                        generation,
                        output: Some(output.clone()),
                    })?;
                    records.0.insert(key.as_slice(), value.as_slice())?;
                    let size = tool_access_records::key(agent, &(&call,))?;
                    let bytes = records
                        .get::<u64>(&size)?
                        .unwrap_or(0)
                        .saturating_sub(previous_bytes)
                        .saturating_add(len(&value));
                    records.put(&size, &bytes)?;
                    output
                };
                transaction.commit()?;
                Ok(output.into())
            })
            .await
    }

    /// Returns the caller's state, if it has one.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::ScopeClosed`] once access closes.
    pub async fn state(&self) -> Result<Option<Vec<u8>>, StoreError> {
        let agent = u128::from(self.agent);
        let call = self.call.to_string();
        let key = tool_access_records::key(agent, &(&call, &self.keys))?;
        self.store
            .worker()
            .call(move |worker| {
                let transaction = worker.database.begin_read()?;
                let records = Records(transaction.open_table(records::RECORDS)?);
                check_open(&records, agent, &call)?;
                records
                    .0
                    .get(key.as_slice())?
                    .map(|value| Ok(checkpoint(value.value())?.1.to_vec()))
                    .transpose()
            })
            .await
    }

    /// Replaces the caller's state, forgets calls and advances the caller's generation in one
    /// transaction.
    ///
    /// Forgetting a call also forgets the receipts and state of the calls made through it. Keys
    /// without receipts are ignored.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::ScopeClosed`] once access closes and [`StoreError::BudgetExceeded`]
    /// when the state alone exceeds the budget.
    pub async fn checkpoint(
        &self,
        state: &[u8],
        forget: &[String],
        budget: u64,
    ) -> Result<(), StoreError> {
        if len(state) > budget {
            self.check_open().await?;
            return Err(StoreError::BudgetExceeded);
        }
        let agent = u128::from(self.agent);
        let call = self.call.to_string();
        let size = tool_access_records::key(agent, &(&call,))?;
        let key = tool_access_records::key(agent, &(&call, &self.keys))?;
        let receipts = forget
            .iter()
            .map(|forget| {
                let receipt = tool_access_records::key(agent, &(&call, &self.keys, forget))?;
                Ok((receipt, forget.clone()))
            })
            .collect::<Result<Vec<_>, StoreError>>()?;
        let keys = self.keys.clone();
        let state = state.to_vec();
        self.store
            .worker()
            .call(move |worker| {
                let transaction = worker.database.begin_write()?;
                {
                    let mut records = Records(transaction.open_table(records::RECORDS)?);
                    check_open(&records, agent, &call)?;
                    let mut removed = 0_u64;
                    for (receipt, forget) in receipts {
                        let Some(previous) = records.0.remove(receipt.as_slice())? else {
                            continue;
                        };
                        let value = previous.value();
                        removed = removed
                            .saturating_add(len(&receipt))
                            .saturating_add(len(value));
                        let generation =
                            serde_json::from_slice::<ReceiptGeneration>(value)?.generation;
                        drop(previous);
                        let mut keys = keys.clone();
                        keys.push((generation, forget));
                        let prefix = tool_access_records::prefix(agent, &(&call, &keys))?;
                        let end = records::prefix_end(&prefix);
                        records
                            .0
                            .retain_in(prefix.as_slice()..end.as_slice(), |key, value| {
                                removed =
                                    removed.saturating_add(len(key)).saturating_add(len(value));
                                false
                            })?;
                    }
                    let generation = generation(&records, &key)?.saturating_add(1);
                    if let Some(previous) = records.0.remove(key.as_slice())? {
                        removed = removed
                            .saturating_add(len(&key))
                            .saturating_add(len(previous.value()));
                    }
                    let value = [generation.to_be_bytes().as_slice(), &state].concat();
                    records.0.insert(key.as_slice(), value.as_slice())?;
                    let bytes = records
                        .get::<u64>(&size)?
                        .unwrap_or(0)
                        .saturating_sub(removed)
                        .saturating_add(len(&key))
                        .saturating_add(len(&value));
                    records.put(&size, &bytes)?;
                }
                transaction.commit()?;
                Ok(())
            })
            .await
    }

    fn receipt_key(&self, key: &str) -> Result<(u128, String, Vec<u8>), StoreError> {
        let agent = u128::from(self.agent);
        let call = self.call.to_string();
        let receipt = tool_access_records::key(agent, &(&call, &self.keys, key))?;
        Ok((agent, call, receipt))
    }
}

fn check_open<T: redb::ReadableTable<&'static [u8], &'static [u8]>>(
    records: &Records<T>,
    agent: u128,
    call: &str,
) -> Result<(), StoreError> {
    let agent = records.agent(agent)?;
    records
        .get::<ToolCallRecord>(&records::key(
            records::TOOL_CALL,
            agent.agent.id,
            call.as_bytes(),
        ))?
        .filter(|record| record.resolved_at.is_none() && !agent.interrupts_tool_call(record))
        .map(drop)
        .ok_or(StoreError::ScopeClosed)
}

fn receipt<T: redb::ReadableTable<&'static [u8], &'static [u8]>>(
    records: &Records<T>,
    key: &[u8],
    request: [u8; 32],
) -> Result<Option<Receipt>, StoreError> {
    let receipt = records.get::<Receipt>(key)?;
    if receipt
        .as_ref()
        .is_some_and(|receipt| receipt.request != request)
    {
        return Err(StoreError::IdempotencyConflict);
    }
    Ok(receipt)
}

/// Returns the generation of the caller with the given state key.
fn generation<T: redb::ReadableTable<&'static [u8], &'static [u8]>>(
    records: &Records<T>,
    key: &[u8],
) -> Result<u64, StoreError> {
    records
        .0
        .get(key)?
        .map_or(Ok(0), |value| Ok(checkpoint(value.value())?.0))
}

/// Splits a caller's stored checkpoint into its generation and state.
fn checkpoint(value: &[u8]) -> Result<(u64, &[u8]), StoreError> {
    let (generation, state) = value.split_first_chunk().ok_or_else(|| {
        StoreError::Encoding(serde::de::Error::custom(
            "tool access state lacks a generation",
        ))
    })?;
    Ok((u64::from_be_bytes(*generation), state))
}

fn request(tool: &ToolKey, input: &JsonObject) -> Result<[u8; 32], StoreError> {
    let tool = match tool {
        ToolKey::Tool(alias) => (None, alias.as_ref()),
        ToolKey::Toolkit(toolkit, alias) => (Some(toolkit.as_ref()), alias.as_ref()),
    };
    Ok(Sha256::digest(serde_json::to_vec(&(tool, input))?).into())
}

impl From<Receipt> for ToolAccessReceipt {
    fn from(receipt: Receipt) -> Self {
        receipt
            .output
            .map_or(Self::Started, |output| Self::Completed(output.into()))
    }
}

fn len(value: &[u8]) -> u64 {
    u64::try_from(value.len()).expect("stored values fit in u64")
}

impl fleet_core::Error<ToolAccessErrorKind> for StoreError {
    fn kind(&self) -> ToolAccessErrorKind {
        match self {
            Self::ScopeClosed | Self::AgentNotFound => ToolAccessErrorKind::ScopeClosed,
            Self::BudgetExceeded => ToolAccessErrorKind::BudgetExceeded,
            Self::Conflict(_) | Self::IdempotencyConflict => ToolAccessErrorKind::Conflict,
            _ => ToolAccessErrorKind::Other,
        }
    }
}
