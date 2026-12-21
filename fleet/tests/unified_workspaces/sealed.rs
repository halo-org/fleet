//! Alternative: one authenticated envelope in the *old*, untyped checkpoint slot.
//! Only the fixture has a stable host secret. No new record, format or guest API.

use aws_lc_rs::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use fleet_core::{AgentId, ToolCallId};
use fleet_kit::{Checkpoint, InvocationState};
use fleet_store::{Store, StoreError, ToolAccessScope};

const PREFIX: &[u8] = b"fleet:workspace:v1\0";
const DENIED: StoreError = StoreError::Conflict("unauthenticated workspace receipt");

pub struct Sealed {
    scope: ToolAccessScope,
    key: LessSafeKey,
    aad: Vec<u8>,
}

impl Sealed {
    pub fn new(
        store: &Store,
        agent: AgentId,
        call: ToolCallId,
        path: Vec<(u64, String)>,
        secret: &[u8; 32],
    ) -> Self {
        let aad = serde_json::to_vec(&(PREFIX, agent.to_string(), call.as_ref(), &path)).unwrap();
        Self {
            scope: store.tool_access_scope(agent, call).nested(path),
            key: LessSafeKey::new(UnboundKey::new(&AES_256_GCM, secret).unwrap()),
            aad,
        }
    }
}

impl InvocationState for Sealed {
    type Error = StoreError;

    async fn load(&self) -> Result<Option<Checkpoint>, StoreError> {
        let Some(mut bytes) = self.scope.state().await? else {
            return Ok(None);
        };
        if !bytes.starts_with(PREFIX) {
            return Ok(Some(Checkpoint {
                state: bytes,
                metadata: Vec::new(),
            }));
        }
        let (_, body) = bytes.split_at_mut(PREFIX.len());
        let (nonce, ciphertext) = body.split_first_chunk_mut().ok_or(DENIED)?;
        let plain = self
            .key
            .open_in_place(
                Nonce::assume_unique_for_key(*nonce),
                Aad::from(&self.aad),
                ciphertext,
            )
            .map_err(|_| DENIED)?;
        let (size, data) = plain.split_first_chunk().ok_or(DENIED)?;
        let length = usize::try_from(u64::from_be_bytes(*size)).map_err(|_| DENIED)?;
        let (metadata, state) = data.split_at_checked(length).ok_or(DENIED)?;
        Ok(Some(Checkpoint {
            state: state.to_vec(),
            metadata: metadata.to_vec(),
        }))
    }

    async fn save(&self, state: &[u8], metadata: &[u8]) -> Result<(), StoreError> {
        let previous = self
            .load()
            .await?
            .map(|saved| saved.metadata)
            .unwrap_or_default();
        if !previous.is_empty() && !metadata.is_empty() && previous != metadata {
            return Err(StoreError::IdempotencyConflict);
        }
        let metadata = if metadata.is_empty() {
            &previous
        } else {
            metadata
        };
        let mut nonce = [0; 12];
        getrandom::fill(&mut nonce).map_err(StoreError::Random)?;
        let length = u64::try_from(metadata.len()).unwrap().to_be_bytes();
        let mut payload = [length.as_slice(), metadata, state].concat();
        self.key
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(&self.aad),
                &mut payload,
            )
            .map_err(|_| DENIED)?;
        self.scope
            .checkpoint(&[PREFIX, &nonce, &payload].concat(), &[], 4096)
            .await
    }
}
