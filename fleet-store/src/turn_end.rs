use crate::{
    Store, StoreError,
    records::{self, Records, ToolCallRecord},
};
use fleet_core::{AgentId, ToolCallId};
use serde::{Deserialize, Serialize};

/// Permission to request completion of the turn from one blocking tool call.
/// Clones and retries share the same scope, including across suspension and restart.
#[derive(Clone)]
pub struct TurnEndAccess {
    store: Store,
    agent: AgentId,
    call: ToolCallId,
}

/// The current state of a single-use intent, not a promise that the turn will end.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TurnEndIntent {
    /// Outstanding until withdrawn or the scope closes.
    Requested,
    /// Permanently withdrawn, including for delayed requests.
    Withdrawn,
}

impl Store {
    /// Grants access for a driving call. Operations check the scope at commit time.
    #[must_use]
    pub fn turn_end_access(&self, agent: AgentId, call: ToolCallId) -> TurnEndAccess {
        TurnEndAccess {
            store: self.clone(),
            agent,
            call,
        }
    }
}

impl TurnEndAccess {
    /// Requests turn completion on successful resolution. Reuse the ID on retry and
    /// choose a fresh ID for each new intent. IDs need only be unique within this call.
    /// Returns the current state, even on replay after withdrawal.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::ScopeClosed`] for absent, interrupted, async or resolved calls.
    /// Returns [`StoreError::BudgetExceeded`] after 256 distinct IDs, including withdrawals.
    pub async fn request(&self, id: u128) -> Result<TurnEndIntent, StoreError> {
        self.record(id, TurnEndIntent::Requested).await
    }

    /// Withdraws only this ID. Withdrawal wins even if the request has not arrived yet.
    ///
    /// # Errors
    ///
    /// As for [`request`](Self::request). Existing IDs can always be withdrawn while open.
    pub async fn withdraw(&self, id: u128) -> Result<(), StoreError> {
        self.record(id, TurnEndIntent::Withdrawn).await?;
        Ok(())
    }

    async fn record(&self, id: u128, intent: TurnEndIntent) -> Result<TurnEndIntent, StoreError> {
        let agent = u128::from(self.agent);
        let key = records::key(records::TOOL_CALL, agent, self.call.as_ref().as_bytes());
        self.store
            .worker()
            .call(move |worker| {
                let transaction = worker.database.begin_write()?;
                {
                    let mut records = Records(transaction.open_table(records::RECORDS)?);
                    let mut call = records
                        .get::<ToolCallRecord>(&key)?
                        .filter(|call| call.resolved_at.is_none() && !call.is_async())
                        .ok_or(StoreError::ScopeClosed)?;
                    if records.agent(agent)?.interrupts_tool_call(&call) {
                        return Err(StoreError::ScopeClosed);
                    }
                    if let Some(&previous) = call.turn_end_intents.get(&id) {
                        if previous == intent || previous == TurnEndIntent::Withdrawn {
                            return Ok(previous);
                        }
                    } else if call.turn_end_intents.len() >= 256 {
                        return Err(StoreError::BudgetExceeded);
                    }
                    call.turn_end_intents.insert(id, intent);
                    records.put(&key, &call)?;
                }
                transaction.commit()?;
                Ok(intent)
            })
            .await
    }
}
