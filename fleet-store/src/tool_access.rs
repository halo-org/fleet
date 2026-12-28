use crate::{
    Store, StoreError, data,
    records::{self, Records, ToolCallRecord},
    tool_access_records::{self, Receipt, len},
};
use fleet_core::{AgentId, JsonObject, ToolCall, ToolCallId, ToolKey, ToolOutput};
use fleet_kit::ToolAccessErrorKind;
use redb::ReadableDatabase as _;
use serde::Deserialize;
use sha2::{Digest as _, Sha256};

/// Receipts and state of the calls a caller makes through tool access within a driving call.
///
/// Access closes once the driving call is absent or resolved. Only state reads remain available
/// during interruption. Resolving the driving call deletes its receipts and state. They count
/// toward a budget by the size of their keys and values, shared by the nested callers within
/// the driving call. Callers must not forget a call while it runs.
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
        let pending = ToolCall {
            id: key.into(),
            tool: tool.clone(),
            is_async: false,
            input: input.clone(),
        };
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
                    if records.get::<u64>(&size)?.unwrap_or(0) > budget {
                        return Err(StoreError::BudgetExceeded);
                    }
                    if let Some(previous) = previous {
                        (ToolAccessReceipt::Started, previous.generation)
                    } else {
                        let generation = tool_access_records::generation(&records, &state)?;
                        let value = serde_json::to_vec(&Receipt {
                            request,
                            generation,
                            output: None,
                            pending: Some(pending.into()),
                        })?;
                        tool_access_records::replace(&mut records, &size, &key, &value, 0)?;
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
        self.complete_with_votes(key, generation, tool, input, output, &[])
            .await
    }

    /// Probe only: observe accepted requests without scheduling anything.
    ///
    /// # Errors
    /// Returns an error when the probe state cannot be read.
    pub async fn votes(&self) -> Result<Vec<String>, StoreError> {
        let key = tool_access_records::key(
            self.agent.into(),
            &(&self.call.as_ref(), "turn", &self.keys),
        )?;
        self.store
            .worker()
            .call(move |worker| {
                let transaction = worker.database.begin_read()?;
                let records = Records(transaction.open_table(records::RECORDS)?);
                let all = records.get::<Votes>(&key)?.unwrap_or_default();
                Ok(all
                    .into_iter()
                    .filter_map(|(id, active)| active.then_some(id))
                    .collect())
            })
            .await
    }

    /// Probe only: simulate an invocation's local requests and withdrawals, supplied
    /// by the host alongside its final output. False is an irrevocable withdrawal.
    ///
    /// # Errors
    /// As for `complete`.
    pub async fn complete_with_votes(
        &self,
        key: &str,
        generation: u64,
        tool: &ToolKey,
        input: &JsonObject,
        output: &ToolOutput,
        local: &[(String, bool)],
    ) -> Result<ToolOutput, StoreError> {
        let local = local.to_vec();
        let mut child = self.keys.clone();
        child.push((generation, key.to_owned()));
        let child =
            tool_access_records::key(self.agent.into(), &(&self.call.as_ref(), "turn", child))?;
        let parent = tool_access_records::key(
            self.agent.into(),
            &(&self.call.as_ref(), "turn", &self.keys),
        )?;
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
                    let Some(previous) = records.get::<Receipt>(&key)? else {
                        return Ok(output.into());
                    };
                    if previous.request != request || previous.generation != generation {
                        return Ok(output.into());
                    }
                    if let Some(output) = previous.output {
                        return Ok(output.into());
                    }
                    let nested = records.get::<Votes>(&child)?.unwrap_or_default();
                    records.remove(&child)?;
                    if !(output.is_error || nested.is_empty() && local.is_empty()) {
                        let mut votes = records.get::<Votes>(&parent)?.unwrap_or_default();
                        for (id, active) in nested.into_iter().chain(local) {
                            *votes.entry(id).or_insert(true) &= active;
                        }
                        records.put(&parent, &votes)?;
                    }
                    let value = serde_json::to_vec(&Receipt {
                        request,
                        generation,
                        output: Some(output.clone()),
                        pending: None,
                    })?;
                    let size = tool_access_records::key(agent, &(&call,))?;
                    tool_access_records::replace(&mut records, &size, &key, &value, 0)?;
                    output
                };
                transaction.commit()?;
                Ok(output.into())
            })
            .await
    }

    /// Returns the caller's unfinished direct calls for interruption, with their generations.
    /// The call ID in each request is its key within this caller.
    ///
    /// # Errors
    ///
    /// Returns an error when the receipts cannot be read.
    pub async fn pending(&self) -> Result<Vec<(u64, ToolCall)>, StoreError> {
        let mut prefix =
            tool_access_records::key(self.agent.into(), &(&self.call.as_ref(), &self.keys))?;
        *prefix.last_mut().expect("key ends in a closing bracket") = b',';
        self.store
            .worker()
            .call(move |worker| {
                let transaction = worker.database.begin_read()?;
                let records = Records(transaction.open_table(records::RECORDS)?);
                let mut pending = Vec::new();
                for receipt in records.prefix::<Receipt>(&prefix)? {
                    let receipt = receipt?;
                    if let Some(call) = receipt.pending {
                        pending.push((receipt.generation, call.into()));
                    }
                }
                Ok(pending)
            })
            .await
    }

    /// Returns the caller's state, including during interruption.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::ScopeClosed`] once access closes.
    pub async fn state(&self) -> Result<Option<Vec<u8>>, StoreError> {
        tool_access_records::read(&self.store, self.agent, &self.call, &self.keys).await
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
                    tool_access_records::save(&mut records, &size, &key, &state, removed)?;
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

type Votes = std::collections::BTreeMap<String, bool>;
