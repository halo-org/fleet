//! Format 15 rotates caller-chosen IDs before possession grants read access.

use super::{BYTES, Index, METADATA, Metadata, UPLOADS};
use crate::{StoreError, data, records, tool_access_records as access};
use redb::{ReadableTable as _, WriteTransaction};
use std::collections::BTreeMap;

const GRANT: u8 = 14;
const UPLOAD_SEQUENCE: u8 = 15;
const HOLDER: u8 = 23;

pub fn migrate(transaction: &WriteTransaction, records: &mut Index<'_>) -> Result<(), StoreError> {
    let mut owners = BTreeMap::new();
    for key in keys(records, GRANT)? {
        // Shorter keys in this range are agent summaries.
        if let Some((owner, id)) = key
            .strip_prefix(&[GRANT])
            .and_then(<[u8]>::split_first_chunk)
            .filter(|(_, id)| id.len() == 16)
        {
            let owner = u128::from_be_bytes(*owner);
            let id = u128::from_be_bytes(id.try_into().map_err(|_| StoreError::InvalidBlob)?);
            owners.entry(id).or_insert(owner);
            records.remove(&key)?;
        }
    }
    records
        .0
        .retain_in([HOLDER].as_slice()..[HOLDER + 1].as_slice(), |_, _| false)?;
    let mut bytes = transaction.open_table(BYTES)?;
    let mut ids = BTreeMap::new();
    records.remove(&[UPLOAD_SEQUENCE])?;
    for key in keys(records, METADATA)? {
        if key.len() == 1 {
            continue;
        }
        let old = u128::from_be_bytes(
            key.strip_prefix(&[METADATA])
                .ok_or(StoreError::InvalidBlob)?
                .try_into()
                .map_err(|_| StoreError::InvalidBlob)?,
        );
        let Some(owner) = owners.remove(&old) else {
            records.remove(&key)?;
            bytes.remove(old)?;
            continue;
        };
        records.agent(owner)?;
        let info = records
            .get::<Metadata>(&key)?
            .ok_or(StoreError::InvalidBlob)?;
        let id = super::new_id(records, &bytes)?;
        let value = bytes
            .remove(old)?
            .ok_or(StoreError::InvalidBlob)?
            .value()
            .to_vec();
        bytes.insert(id, value.as_slice())?;
        records.remove(&key)?;
        records.put(&records::key(METADATA, id, &[]), &info)?;
        super::own(records, owner, id, &info)?;
        ids.insert(old, id);
    }
    if !owners.is_empty() {
        return Err(StoreError::InvalidBlob);
    }
    discard_completions(transaction)?;
    if !ids.is_empty() {
        rewrite(records, &ids)?;
    }
    Ok(())
}

fn discard_completions(transaction: &WriteTransaction) -> Result<(), StoreError> {
    #[derive(serde::Deserialize)]
    struct Legacy {
        complete: bool,
    }
    let mut uploads = transaction.open_table(UPLOADS)?;
    let mut completed = Vec::new();
    for entry in uploads.iter()? {
        let (key, value) = entry?;
        if serde_json::from_slice::<Legacy>(value.value())?.complete {
            completed.push(key.value());
        }
    }
    for id in completed {
        uploads.remove(id)?;
    }
    Ok(())
}

fn keys(records: &Index<'_>, kind: u8) -> Result<Vec<Vec<u8>>, StoreError> {
    records
        .0
        .range([kind].as_slice()..records::prefix_end(&[kind]).as_slice())?
        .map(|entry| Ok(entry?.0.value().to_vec()))
        .collect()
}

fn rewrite(records: &mut Index<'_>, ids: &BTreeMap<u128, u128>) -> Result<(), StoreError> {
    let update = |blocks: &mut [data::ContentBlock]| {
        let mut changed = false;
        for block in blocks {
            if let data::ContentBlock::Image(id) = block
                && let Some(new) = ids.get(id)
            {
                *id = *new;
                changed = true;
            }
        }
        changed
    };
    for key in keys(records, records::MESSAGE)? {
        let mut record = records
            .get::<records::MessageRecord>(&key)?
            .ok_or(StoreError::UnsupportedFormat)?;
        if let Some(message) = &mut record.message
            && update(&mut message.content)
        {
            records.put(&key, &record)?;
        }
    }
    for key in keys(records, records::EVENT)? {
        let mut record = records
            .get::<records::EventRecord>(&key)?
            .ok_or(StoreError::UnsupportedFormat)?;
        let changed = match &mut record.event.payload {
            data::EventPayload::Input(_, blocks, _) => update(blocks),
            data::EventPayload::ToolCallDetached(_, data::ToolDetach { output })
            | data::EventPayload::ToolResult(data::ToolResult { output, .. }) => {
                update(&mut output.content)
            }
            data::EventPayload::Compaction(state) => {
                let mut changed = false;
                for item in &mut state.input {
                    changed |= match item {
                        data::ModelInput::User(blocks)
                        | data::ModelInput::UserFromToolCall(_, blocks) => update(blocks),
                        data::ModelInput::ToolResult(result)
                        | data::ModelInput::ToolCallDetached(result) => {
                            update(&mut result.output.content)
                        }
                        _ => false,
                    };
                }
                changed
            }
            _ => false,
        };
        if changed {
            records.put(&key, &record)?;
        }
    }
    for key in keys(records, access::TOOL_ACCESS)? {
        let (agent, suffix) = key
            .strip_prefix(&[access::TOOL_ACCESS])
            .and_then(<[u8]>::split_first_chunk)
            .ok_or(StoreError::UnsupportedFormat)?;
        let parts: Vec<serde_json::Value> = serde_json::from_slice(suffix)?;
        if let [call, _, _] = parts.as_slice() {
            let mut receipt = records
                .get::<access::Receipt>(&key)?
                .ok_or(StoreError::UnsupportedFormat)?;
            if let Some(output) = &mut receipt.output
                && update(&mut output.content)
            {
                let size = access::key(u128::from_be_bytes(*agent), &(call,))?;
                access::replace(records, &size, &key, &serde_json::to_vec(&receipt)?, 0)?;
            }
        }
    }
    Ok(())
}
