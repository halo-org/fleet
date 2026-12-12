//! Transactional summaries, inbox and child indexes, subagent counts, and resumable collection
//! reads.

#[cfg(feature = "queries")]
use crate::{Store, Topic, records::Request};
use crate::{
    StoreError, data,
    records::{self, AgentRecord, Records, ToolCallRecord},
};
#[cfg(feature = "queries")]
use core::ops::ControlFlow;
#[cfg(feature = "queries")]
use fleet_core::{AgentId, ToolCallId};
#[cfg(feature = "queries")]
use fleet_kit::{
    AgentCollection, AgentKind, AgentParent, AgentPosition, AgentSection, AgentSummary,
    AgentsFilter, AgentsPage, AgentsQuery, AgentsScope, AgentsUpdates, ChildFilter, ChildState,
    CollectionRevision, EventDirection, InboxAction, InboxFilter, InboxState, Revision,
};
#[cfg(feature = "queries")]
use redb::ReadableDatabase as _;
use redb::{ReadableTable, Table};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::{SystemTime, UNIX_EPOCH},
};

const META: u8 = 13;
const SUMMARY: u8 = 14;
const INBOX: u8 = 15;
const CHANGE: u8 = 16;
const SNOOZE: u8 = 17;
const CHILDREN: u8 = 20;
const CALL_CHILDREN: u8 = 28;
/// The number of agents a tool call has created, keyed by the caller and call.
pub const SUBAGENTS: u8 = 29;
const STALLED_CHILDREN: u8 = 30;

pub const PENDING: u8 = 0;
const BUSY: u8 = 1;
const SNOOZED: u8 = 2;
pub const SETTLED: u8 = 3;

const IDLE: u8 = 0;
const WORKING: u8 = 1;
const ENDED: u8 = 2;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Summary {
    role: String,
    #[serde(default)]
    parent: Option<Parent>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    pinned: Option<u64>,
    #[serde(default = "records::initial_metadata_revision")]
    metadata_version: u128,
    // A root's inbox section or a child's state.
    #[serde(rename = "inbox")]
    section: u8,
    since: u64,
    until: Option<u64>,
    interrupt_pending: bool,
    #[serde(default)]
    stalled: Option<data::StallReason>,
    #[serde(default)]
    stalled_until: Option<u64>,
    #[serde(default)]
    stalled_descendants: u64,
    order: u128,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Parent {
    agent: u128,
    call: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SummaryRecord {
    id: u128,
    version: u128,
    // A deletion is retained here and in CHANGE, so resumes cannot resurrect it.
    value: Option<Summary>,
    // A deleted child's parent, so its parent's change stream reports the deletion.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    deleted_parent: Option<Parent>,
}

#[cfg(feature = "queries")]
impl SummaryRecord {
    fn summary(self) -> Result<Option<AgentSummary>, StoreError> {
        let Some(value) = self.value else {
            return Ok(None);
        };
        let (kind, section) = match value.parent {
            None => {
                let inbox = inbox_state(value.section)?;
                let kind = AgentKind::Root {
                    inbox,
                    until: value.until,
                    pinned: value.pinned,
                };
                (kind, AgentSection::Inbox(inbox))
            }
            Some(parent) => {
                let state = child_state(value.section)?;
                let parent = AgentParent {
                    agent: parent.agent.into(),
                    call: parent.call.into(),
                };
                (
                    AgentKind::Child { parent, state },
                    AgentSection::Child(state),
                )
            }
        };
        Ok(Some(AgentSummary {
            id: self.id.into(),
            role: value.role.into(),
            title: value.title,
            metadata_version: value.metadata_version.into(),
            version: CollectionRevision(self.version),
            kind,
            since: value.since,
            interrupt_pending: value.interrupt_pending,
            stalled: value.stalled.map(Into::into),
            stalled_until: value.stalled_until.map(Into::into),
            stalled_descendants: value.stalled_descendants,
            position: AgentPosition {
                section,
                order: value.order,
                id: self.id.into(),
            },
        }))
    }

    // Deletions recorded without a parent are reported as roots.
    fn in_scope(&self, scope: &AgentsScope) -> bool {
        let parent = self
            .value
            .as_ref()
            .map_or(self.deleted_parent.as_ref(), |value| value.parent.as_ref());
        match (scope, parent) {
            (AgentsScope::Roots, parent) => parent.is_none(),
            (AgentsScope::Children(agent, call), Some(parent)) => {
                parent.agent == u128::from(*agent)
                    && call
                        .as_ref()
                        .is_none_or(|call| call.as_ref() == parent.call)
            }
            (AgentsScope::Children(..), None) => false,
        }
    }
}

/// The progress of an update stream through changes outside its scope.
#[cfg(feature = "queries")]
#[derive(Debug, Clone, Copy)]
struct Skipped {
    /// Every change through this revision is outside the scope.
    through: u128,
    /// How many changes were skipped since the stream's revision.
    changes: usize,
}

#[cfg(feature = "queries")]
const fn inbox_state(value: u8) -> Result<InboxState, StoreError> {
    match value {
        PENDING => Ok(InboxState::Pending),
        BUSY => Ok(InboxState::Busy),
        SNOOZED => Ok(InboxState::Snoozed),
        SETTLED => Ok(InboxState::Settled),
        _ => Err(StoreError::UnsupportedFormat),
    }
}

#[cfg(feature = "queries")]
const fn child_state(value: u8) -> Result<ChildState, StoreError> {
    match value {
        IDLE => Ok(ChildState::Idle),
        WORKING => Ok(ChildState::Working),
        ENDED => Ok(ChildState::Ended),
        _ => Err(StoreError::UnsupportedFormat),
    }
}

#[cfg(feature = "queries")]
const fn section_key(value: AgentSection) -> u8 {
    match value {
        AgentSection::Inbox(InboxState::Pending) => PENDING,
        AgentSection::Inbox(InboxState::Busy) => BUSY,
        AgentSection::Inbox(InboxState::Snoozed) => SNOOZED,
        AgentSection::Inbox(InboxState::Settled) => SETTLED,
        AgentSection::Child(ChildState::Idle) => IDLE,
        AgentSection::Child(ChildState::Working) => WORKING,
        AgentSection::Child(ChildState::Ended) => ENDED,
    }
}

#[cfg(feature = "queries")]
const fn child_sections(filter: ChildFilter) -> (u8, u8) {
    match filter {
        ChildFilter::All => (IDLE, ENDED + 1),
        ChildFilter::Live => (IDLE, ENDED),
        ChildFilter::State(state) => {
            let key = section_key(AgentSection::Child(state));
            (key, key.saturating_add(1))
        }
    }
}

fn index_key(parent: Option<u128>) -> Vec<u8> {
    parent.map_or_else(
        || vec![INBOX],
        |parent| [&[CHILDREN], parent.to_be_bytes().as_slice()].concat(),
    )
}

fn call_index_key(parent: u128, call: &str) -> Vec<u8> {
    let length = u64::try_from(call.len()).expect("call ID lengths fit u64");
    [
        &[CALL_CHILDREN],
        parent.to_be_bytes().as_slice(),
        length.to_be_bytes().as_slice(),
        call.as_bytes(),
    ]
    .concat()
}

#[cfg(feature = "queries")]
fn children_index_key(parent: AgentId, call: Option<&ToolCallId>) -> Vec<u8> {
    call.map_or_else(
        || index_key(Some(parent.into())),
        |call| call_index_key(parent.into(), call.as_ref()),
    )
}

fn stalled_index_key(parent: u128) -> Vec<u8> {
    [&[STALLED_CHILDREN], parent.to_be_bytes().as_slice()].concat()
}

pub fn children<T: ReadableTable<&'static [u8], &'static [u8]>>(
    records: &Records<T>,
    parent: u128,
) -> Result<impl Iterator<Item = Result<u128, StoreError>> + '_, StoreError> {
    records.prefix(&index_key(Some(parent)))
}

/// Returns the children that are stalled or have stalled descendants, in the order of
/// [`children`].
pub fn stalled_children<T: ReadableTable<&'static [u8], &'static [u8]>>(
    records: &Records<T>,
    parent: u128,
) -> Result<impl Iterator<Item = Result<u128, StoreError>> + '_, StoreError> {
    records.prefix(&stalled_index_key(parent))
}

fn position_key(index: &[u8], section: u8, order: u128, id: u128) -> Vec<u8> {
    [
        index,
        &[section],
        order.to_be_bytes().as_slice(),
        id.to_be_bytes().as_slice(),
    ]
    .concat()
}

fn section_index_keys(id: u128, value: &Summary) -> Vec<Vec<u8>> {
    let indexes = value.parent.as_ref().map_or_else(
        || vec![index_key(None)],
        |parent| {
            let mut indexes = vec![
                index_key(Some(parent.agent)),
                call_index_key(parent.agent, &parent.call),
            ];
            if value.stalled.is_some() || value.stalled_descendants != 0 {
                indexes.push(stalled_index_key(parent.agent));
            }
            indexes
        },
    );
    indexes
        .iter()
        .map(|index| position_key(index, value.section, value.order, id))
        .collect()
}

fn change_key(revision: u128, id: u128) -> Vec<u8> {
    [
        &[CHANGE],
        revision.to_be_bytes().as_slice(),
        id.to_be_bytes().as_slice(),
    ]
    .concat()
}

fn snooze_key(until: u64, id: u128) -> Vec<u8> {
    [
        &[SNOOZE],
        until.to_be_bytes().as_slice(),
        id.to_be_bytes().as_slice(),
    ]
    .concat()
}

pub fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

fn revision<T: ReadableTable<&'static [u8], &'static [u8]>>(
    records: &Records<T>,
) -> Result<u128, StoreError> {
    Ok(records.get(&[META])?.unwrap_or(0))
}

#[cfg(feature = "queries")]
fn validate_revision<T: ReadableTable<&'static [u8], &'static [u8]>>(
    records: &Records<T>,
    since: Option<CollectionRevision>,
) -> Result<u128, StoreError> {
    let current = revision(records)?;
    if since.is_some_and(|since| since.0 > current) {
        return Err(StoreError::InvalidRevision);
    }
    Ok(current)
}

/// How many changes outside its scope an update stream skips before returning an empty group.
///
/// The group ends at a revision, so all changes of the last revision are read first.
#[cfg(feature = "queries")]
const SKIPPED_CHANGES: usize = 256;

/// Reads the first group in scope after the skipped changes. Returns an empty group at a
/// revision boundary once enough changes were skipped, and the progress at the last change.
#[cfg(feature = "queries")]
fn updates<T: ReadableTable<&'static [u8], &'static [u8]>>(
    records: &Records<T>,
    scope: &AgentsScope,
    mut skipped: Skipped,
    current: u128,
) -> Result<ControlFlow<AgentsUpdates, Skipped>, StoreError> {
    let empty = |revision| AgentsUpdates {
        revision: CollectionRevision(revision),
        agents: Vec::new(),
        removed: Vec::new(),
    };
    let Some(next) = skipped.through.checked_add(1) else {
        return Ok(ControlFlow::Continue(skipped));
    };
    let start = [&[CHANGE], next.to_be_bytes().as_slice()].concat();
    let mut update = None;
    let mut revision = skipped.through;
    for id in records.range::<u128>(&start, &[CHANGE + 1])? {
        let row = records
            .get::<SummaryRecord>(&records::key(SUMMARY, id?, &[]))?
            .ok_or(StoreError::UnsupportedFormat)?;
        if row.version != revision {
            if update.is_some() {
                break;
            }
            skipped.through = revision;
            if skipped.changes >= SKIPPED_CHANGES {
                return Ok(ControlFlow::Break(empty(revision)));
            }
            revision = row.version;
        }
        if !row.in_scope(scope) {
            skipped.changes = skipped.changes.saturating_add(1);
            continue;
        }
        let id = row.id;
        let update = update.get_or_insert_with(|| empty(revision));
        if let Some(summary) = row.summary()? {
            update.agents.push(summary);
        } else {
            update.removed.push(id.into());
        }
    }
    if let Some(update) = update {
        return Ok(ControlFlow::Break(update));
    }
    skipped.through = current;
    if skipped.changes >= SKIPPED_CHANGES {
        return Ok(ControlFlow::Break(empty(current)));
    }
    Ok(ControlFlow::Continue(skipped))
}

// Change entries reference only current versions, just like per-agent resource changes.
// Their cardinality is bounded by the number of agents, not the number of events.
fn write_summary(
    records: &mut Records<Table<'_, &'static [u8], &'static [u8]>>,
    id: u128,
    old: Option<&SummaryRecord>,
    value: Summary,
) -> Result<bool, StoreError> {
    if old.and_then(|row| row.value.as_ref()) == Some(&value) {
        return Ok(false);
    }
    put_summary(records, id, old, value)?;
    Ok(true)
}

fn put_summary(
    records: &mut Records<Table<'_, &'static [u8], &'static [u8]>>,
    id: u128,
    old: Option<&SummaryRecord>,
    mut value: Summary,
) -> Result<(), StoreError> {
    let version = revision(records)?
        .checked_add(1)
        .expect("collection revisions do not overflow");
    if old
        .and_then(|row| row.value.as_ref())
        .is_none_or(|previous| previous.section != value.section || previous.until != value.until)
    {
        value.order = u128::from(value.until.unwrap_or(value.since));
    }
    if let Some(old) = old {
        records.remove(&change_key(old.version, id))?;
        if let Some(previous) = &old.value {
            for key in section_index_keys(id, previous) {
                records.remove(&key)?;
            }
            if let Some(until) = previous.until {
                records.remove(&snooze_key(until, id))?;
            }
        }
    }
    let settled_root = |summary: &Summary| summary.section == SETTLED && summary.parent.is_none();
    match old
        .and_then(|row| row.value.as_ref())
        .filter(|previous| settled_root(previous))
    {
        Some(previous) if !settled_root(&value) => crate::release_records::cancel(
            records,
            crate::release_records::SETTLED,
            previous.since,
            id,
        )?,
        None if settled_root(&value) => crate::release_records::schedule(
            records,
            crate::release_records::SETTLED,
            value.since,
            id,
            version,
        )?,
        _ => {}
    }
    for key in section_index_keys(id, &value) {
        records.put(&key, &id)?;
    }
    if let Some(until) = value.until {
        records.put(&snooze_key(until, id), &(id, version))?;
    }
    records.put(
        &records::key(SUMMARY, id, &[]),
        &SummaryRecord {
            id,
            version,
            value: Some(value),
            deleted_parent: None,
        },
    )?;
    records.put(&change_key(version, id), &id)?;
    records.put(&[META], &version)
}

/// Replaces the summaries of deleted agents with deletions in one collection revision.
///
/// Deleted children keep their parent for its change stream. Settled root agents' releases are
/// cancelled.
pub fn delete(
    records: &mut Records<Table<'_, &'static [u8], &'static [u8]>>,
    ids: &BTreeSet<u128>,
) -> Result<(), StoreError> {
    let version = revision(records)?
        .checked_add(1)
        .expect("collection revisions do not overflow");
    for &id in ids {
        let key = records::key(SUMMARY, id, &[]);
        let old = records.get::<SummaryRecord>(&key)?;
        if let Some(old) = &old {
            records.remove(&change_key(old.version, id))?;
            if let Some(previous) = &old.value {
                for key in section_index_keys(id, previous) {
                    records.remove(&key)?;
                }
                if let Some(until) = previous.until {
                    records.remove(&snooze_key(until, id))?;
                }
                if previous.section == SETTLED && previous.parent.is_none() {
                    crate::release_records::cancel(
                        records,
                        crate::release_records::SETTLED,
                        previous.since,
                        id,
                    )?;
                }
            }
        }
        records.put(
            &key,
            &SummaryRecord {
                id,
                version,
                value: None,
                deleted_parent: old
                    .and_then(|old| old.value.map_or(old.deleted_parent, |value| value.parent)),
            },
        )?;
        records.put(&change_key(version, id), &id)?;
    }
    records.put(&[META], &version)
}

/// Returns whether the agent was deleted.
pub fn deleted<T: ReadableTable<&'static [u8], &'static [u8]>>(
    records: &Records<T>,
    id: u128,
) -> Result<bool, StoreError> {
    Ok(records
        .get::<SummaryRecord>(&records::key(SUMMARY, id, &[]))?
        .is_some_and(|row| row.value.is_none()))
}

/// Schedules releases for root agents settled before releases were indexed.
pub fn index_releases(
    records: &mut Records<Table<'_, &'static [u8], &'static [u8]>>,
) -> Result<(), StoreError> {
    if records
        .get::<()>(crate::release_records::INDEXED)?
        .is_some()
    {
        return Ok(());
    }
    let settled = records
        .prefix::<u128>(&[INBOX, SETTLED])?
        .collect::<Result<Vec<_>, _>>()?;
    for id in settled {
        let row = records
            .get::<SummaryRecord>(&records::key(SUMMARY, id, &[]))?
            .ok_or(StoreError::UnsupportedFormat)?;
        let value = row.value.ok_or(StoreError::UnsupportedFormat)?;
        crate::release_records::schedule(
            records,
            crate::release_records::SETTLED,
            value.since,
            id,
            row.version,
        )?;
    }
    records.put(crate::release_records::INDEXED, &())
}

/// Restates the summaries of children stored with an inbox section as child states.
///
/// A child is live while it has a scope. Ended children keep their entry time as the best
/// estimate of when they ended. Every child gets a new collection version, so clients replace
/// summaries read in the previous format.
pub fn restate_children(
    records: &mut Records<Table<'_, &'static [u8], &'static [u8]>>,
    scopes: &impl ReadableTable<u128, &'static [u8]>,
) -> Result<(), StoreError> {
    let children = records
        .prefix::<u128>(&[CHILDREN])?
        .collect::<Result<Vec<_>, _>>()?;
    for id in children {
        let agent = records.agent(id)?;
        let old = records
            .get::<SummaryRecord>(&records::key(SUMMARY, id, &[]))?
            .ok_or(StoreError::UnsupportedFormat)?;
        let mut value = old.value.clone().ok_or(StoreError::UnsupportedFormat)?;
        value.section = if scopes.get(id)?.is_none() {
            ENDED
        } else if agent.turn_active || agent.pending_messages != 0 {
            WORKING
        } else {
            IDLE
        };
        value.until = None;
        put_summary(records, id, Some(&old), value)?;
    }
    Ok(())
}

/// Indexes children by the call that created them and counts the agents each call has created.
///
/// Every child's index entries are written, including those [`index_stalled`] writes. Calls that
/// have created agents change, so clients replace calls read in the previous format.
pub fn index_calls(
    records: &mut Records<Table<'_, &'static [u8], &'static [u8]>>,
) -> Result<(), StoreError> {
    let children = records
        .prefix::<u128>(&[CHILDREN])?
        .collect::<Result<Vec<_>, _>>()?;
    let mut counts = BTreeMap::<_, u64>::new();
    for id in children {
        let value = records
            .get::<SummaryRecord>(&records::key(SUMMARY, id, &[]))?
            .and_then(|row| row.value)
            .ok_or(StoreError::UnsupportedFormat)?;
        for key in section_index_keys(id, &value) {
            records.put(&key, &id)?;
        }
        let parent = value.parent.ok_or(StoreError::UnsupportedFormat)?;
        let count = counts.entry((parent.agent, parent.call)).or_default();
        *count = count
            .checked_add(1)
            .expect("subagent counts do not overflow");
    }
    for ((parent, call), count) in counts {
        records.put(&records::key(SUBAGENTS, parent, call.as_bytes()), &count)?;
        update_call(records, parent, &call)?;
    }
    Ok(())
}

/// Indexes the children that are stalled or have stalled descendants.
///
/// Every child's other index entries are written again unchanged. Summaries don't change.
pub fn index_stalled(
    records: &mut Records<Table<'_, &'static [u8], &'static [u8]>>,
) -> Result<(), StoreError> {
    let children = records
        .prefix::<u128>(&[CHILDREN])?
        .collect::<Result<Vec<_>, _>>()?;
    for id in children {
        let value = records
            .get::<SummaryRecord>(&records::key(SUMMARY, id, &[]))?
            .and_then(|row| row.value)
            .ok_or(StoreError::UnsupportedFormat)?;
        for key in section_index_keys(id, &value) {
            records.put(&key, &id)?;
        }
    }
    Ok(())
}

/// Counts a new agent toward the call that created it. Returns the caller if the call changed.
///
/// An existing call changes in a new revision of the caller. Nothing else about the caller
/// changes.
pub fn count_child(
    records: &mut Records<Table<'_, &'static [u8], &'static [u8]>>,
    agent: &AgentRecord,
) -> Result<Option<u128>, StoreError> {
    let Some((parent, call)) = crate::metadata::agent_parent(&agent.agent.extensions) else {
        return Ok(None);
    };
    let count = subagents(records, parent, call)?
        .checked_add(1)
        .expect("subagent counts do not overflow");
    records.put(&records::key(SUBAGENTS, parent, call.as_bytes()), &count)?;
    Ok(update_call(records, parent, call)?.then_some(parent))
}

/// Returns how many agents the call has created.
pub fn subagents<T: ReadableTable<&'static [u8], &'static [u8]>>(
    records: &Records<T>,
    parent: u128,
    call: &str,
) -> Result<u64, StoreError> {
    Ok(records
        .get(&records::key(SUBAGENTS, parent, call.as_bytes()))?
        .unwrap_or(0))
}

fn update_call(
    records: &mut Records<Table<'_, &'static [u8], &'static [u8]>>,
    parent: u128,
    call: &str,
) -> Result<bool, StoreError> {
    let key = records::key(records::TOOL_CALL, parent, call.as_bytes());
    let Some(mut record) = records.get::<ToolCallRecord>(&key)? else {
        return Ok(false);
    };
    let mut agent = records.agent(parent)?;
    agent.revision = agent
        .revision
        .checked_add(1)
        .expect("revisions do not overflow");
    records.change(
        parent,
        records::TOOL_CALL,
        call.as_bytes(),
        Some(record.revision),
        agent.revision,
    )?;
    record.revision = agent.revision;
    records.put(&key, &record)?;
    records.save_agent(&agent)?;
    Ok(true)
}

/// Called by both runtime writes and client writes before their transaction commits.
pub fn sync_agent(
    records: &mut Records<Table<'_, &'static [u8], &'static [u8]>>,
    agent: &AgentRecord,
    now: u64,
) -> Result<bool, StoreError> {
    let (old, value) = summarize(records, agent, now)?;
    write_summary(records, agent.agent.id, old.as_ref(), value)
}

/// Synchronizes a child whose scope has closed and ends it. Children never leave this state.
///
/// Only children have scopes, so a root agent's summary is rejected as an unsupported format.
#[cfg(feature = "subagents")]
pub fn end(
    records: &mut Records<Table<'_, &'static [u8], &'static [u8]>>,
    agent: &AgentRecord,
    now: u64,
) -> Result<bool, StoreError> {
    let (old, mut value) = summarize(records, agent, now)?;
    if value.parent.is_none() {
        return Err(StoreError::UnsupportedFormat);
    }
    if value.section != ENDED {
        value.section = ENDED;
        value.since = now;
    }
    write_summary(records, agent.agent.id, old.as_ref(), value)
}

fn summarize(
    records: &Records<Table<'_, &'static [u8], &'static [u8]>>,
    agent: &AgentRecord,
    now: u64,
) -> Result<(Option<SummaryRecord>, Summary), StoreError> {
    let parent =
        crate::metadata::agent_parent(&agent.agent.extensions).map(|(agent, call)| Parent {
            agent,
            call: call.to_owned(),
        });
    let old = records.get::<SummaryRecord>(&records::key(SUMMARY, agent.agent.id, &[]))?;
    let previous = old
        .as_ref()
        .and_then(|row| row.value.as_ref())
        .map(|value| value.section);
    let busy = agent.turn_active || agent.pending_messages != 0;
    let section = match (&parent, previous) {
        (Some(_), Some(ENDED)) => ENDED,
        (Some(_), _) if busy => WORKING,
        (Some(_), _) => IDLE,
        (None, _) if busy => BUSY,
        (None, None | Some(BUSY)) => PENDING,
        (None, Some(section)) => section,
    };
    let mut value = old
        .as_ref()
        .and_then(|row| row.value.clone())
        .unwrap_or_else(|| Summary {
            role: agent.agent.role.name.clone(),
            parent: None,
            title: None,
            pinned: None,
            metadata_version: agent.metadata_revision,
            section,
            since: now,
            until: None,
            interrupt_pending: agent.interrupt_intent,
            stalled: None,
            stalled_until: None,
            stalled_descendants: 0,
            order: 0,
        });
    if section != value.section {
        value.section = section;
        value.since = now;
        value.until = None;
    }
    value.role.clone_from(&agent.agent.role.name);
    value.parent = parent;
    value.title = crate::metadata::agent_title(&agent.agent.extensions).map(str::to_owned);
    value.pinned = crate::metadata::agent_pinned(&agent.agent.extensions);
    value.metadata_version = agent.metadata_revision;
    value.interrupt_pending = agent.interrupt_intent;
    value.stalled.clone_from(&agent.stalled);
    value.stalled_until = agent.stalled_until;
    value.stalled_descendants = agent.stalled_descendants;
    Ok((old, value))
}

pub fn set_inbox(
    records: &mut Records<Table<'_, &'static [u8], &'static [u8]>>,
    id: u128,
    expected: u128,
    inbox: u8,
    until: Option<u64>,
    now: u64,
) -> Result<(bool, bool), StoreError> {
    let mut agent = records.agent(id)?;
    if crate::metadata::agent_parent(&agent.agent.extensions).is_some() {
        return Err(StoreError::Conflict("child agents have no inbox"));
    }
    let old = records
        .get::<SummaryRecord>(&records::key(SUMMARY, id, &[]))?
        .ok_or(StoreError::UnsupportedFormat)?;
    if old.version != expected {
        return Err(StoreError::PreconditionFailed);
    }
    if agent.turn_active || agent.pending_messages != 0 {
        return Err(StoreError::Conflict(
            "only idle agents can be settled or snoozed",
        ));
    }
    if until.is_some_and(|until| until <= now) {
        return Err(StoreError::Conflict(
            "snooze deadline must be in the future",
        ));
    }
    let mut value = old.value.clone().ok_or(StoreError::AgentNotFound)?;
    let changed = inbox == SETTLED && crate::metadata::unpin(records, &mut agent)?;
    value.pinned = crate::metadata::agent_pinned(&agent.agent.extensions);
    value.metadata_version = agent.metadata_revision;
    if value.section != inbox || value.until != until {
        value.section = inbox;
        value.until = until;
        value.since = now;
    }
    Ok((changed, write_summary(records, id, Some(&old), value)?))
}

pub fn settled<T: ReadableTable<&'static [u8], &'static [u8]>>(
    records: &Records<T>,
    id: u128,
) -> Result<bool, StoreError> {
    Ok(records
        .get::<SummaryRecord>(&records::key(SUMMARY, id, &[]))?
        .and_then(|row| row.value)
        .is_some_and(|value| value.section == SETTLED))
}

pub fn expire(
    records: &mut Records<Table<'_, &'static [u8], &'static [u8]>>,
    now: u64,
) -> Result<bool, StoreError> {
    let end = if now == u64::MAX {
        vec![SNOOZE + 1]
    } else {
        [&[SNOOZE], now.saturating_add(1).to_be_bytes().as_slice()].concat()
    };
    let due = records
        .range::<(u128, u128)>(&[SNOOZE], &end)?
        .collect::<Result<Vec<_>, _>>()?;
    let mut changed = false;
    for (id, expected) in due {
        let old = records
            .get::<SummaryRecord>(&records::key(SUMMARY, id, &[]))?
            .ok_or(StoreError::UnsupportedFormat)?;
        let Some(mut value) = old.value.clone() else {
            continue;
        };
        if old.version == expected
            && value.section == SNOOZED
            && value.until.is_some_and(|until| until <= now)
        {
            value.section = PENDING;
            value.since = value.until.take().expect("snoozed agent has deadline");
            changed |= write_summary(records, id, Some(&old), value)?;
        }
    }
    Ok(changed)
}

#[cfg(feature = "queries")]
impl AgentCollection for Store {
    type Error = StoreError;

    async fn agents(&self, query: AgentsQuery) -> Result<AgentsPage, StoreError> {
        self.worker()
            .call(move |worker| {
                let transaction = worker.database.begin_read()?;
                let records = Records(transaction.open_table(records::RECORDS)?);
                let revision = CollectionRevision(validate_revision(&records, query.since)?);
                let (index, low, high) = match query.filter {
                    AgentsFilter::Roots(InboxFilter::All) => {
                        (index_key(None), PENDING, SETTLED + 1)
                    }
                    AgentsFilter::Roots(InboxFilter::Unsettled) => {
                        (index_key(None), PENDING, SETTLED)
                    }
                    AgentsFilter::Roots(InboxFilter::State(state)) => {
                        let key = section_key(AgentSection::Inbox(state));
                        (index_key(None), key, key.saturating_add(1))
                    }
                    AgentsFilter::Children(parent, call, filter) => {
                        let (low, high) = child_sections(filter);
                        (children_index_key(parent, call.as_ref()), low, high)
                    }
                    AgentsFilter::StalledChildren(parent, filter) => {
                        let (low, high) = child_sections(filter);
                        (stalled_index_key(parent.into()), low, high)
                    }
                };
                let (lower, upper) = match query.direction {
                    EventDirection::Forward => (query.from, query.until),
                    EventDirection::Backward => (query.until, query.from),
                };
                let mut start = [index.as_slice(), &[low]].concat();
                let mut end = [index.as_slice(), &[high]].concat();
                if let Some(lower) = lower {
                    let mut key = position_key(
                        &index,
                        section_key(lower.section),
                        lower.order,
                        lower.id.into(),
                    );
                    key.push(0);
                    start = start.max(key);
                }
                if let Some(upper) = upper {
                    end = end.min(position_key(
                        &index,
                        section_key(upper.section),
                        upper.order,
                        upper.id.into(),
                    ));
                }
                let mut agents = Vec::new();
                let mut next = None;
                if start < end {
                    let rows = records.range::<u128>(&start, &end)?;
                    let rows: Box<dyn Iterator<Item = Result<u128, StoreError>> + '_> =
                        match query.direction {
                            EventDirection::Forward => Box::new(rows),
                            EventDirection::Backward => Box::new(rows.rev()),
                        };
                    for id in rows {
                        let row = records
                            .get::<SummaryRecord>(&records::key(SUMMARY, id?, &[]))?
                            .ok_or(StoreError::UnsupportedFormat)?;
                        if query.since.is_some_and(|since| row.version <= since.0) {
                            continue;
                        }
                        if let Some(summary) = row.summary()? {
                            if agents.len() == query.limit.get() {
                                next = agents.last().map(|row: &AgentSummary| row.position);
                                break;
                            }
                            agents.push(summary);
                        }
                    }
                }
                Ok(AgentsPage {
                    revision,
                    agents,
                    next,
                })
            })
            .await
    }

    async fn agents_updates(
        &self,
        scope: AgentsScope,
        after: CollectionRevision,
    ) -> Result<AgentsUpdates, StoreError> {
        let mut skipped = Skipped {
            through: after.0,
            changes: 0,
        };
        loop {
            let notified = self.listeners().listen(Topic::Agents);
            let scope = scope.clone();
            let flow = self
                .worker()
                .call(move |worker| {
                    let transaction = worker.database.begin_read()?;
                    let records = Records(transaction.open_table(records::RECORDS)?);
                    let current = validate_revision(&records, Some(after))?;
                    updates(&records, &scope, skipped, current)
                })
                .await?;
            match flow {
                ControlFlow::Break(update) => return Ok(update),
                ControlFlow::Continue(next) => skipped = next,
            }
            notified.await;
        }
    }

    async fn set_title(
        &self,
        idempotency_key: &str,
        agent: AgentId,
        expected: Revision,
        title: Option<&str>,
    ) -> Result<(), StoreError> {
        self.request(
            idempotency_key.into(),
            Request::SetTitle {
                id: agent.into(),
                expected: expected.into(),
                title: title.map(str::to_owned),
            },
        )
        .await
    }

    async fn set_pinned(
        &self,
        idempotency_key: &str,
        agent: AgentId,
        expected: Revision,
        pinned: bool,
    ) -> Result<(), StoreError> {
        self.request(
            idempotency_key.into(),
            Request::SetPinned {
                id: agent.into(),
                expected: expected.into(),
                pinned,
            },
        )
        .await
    }

    async fn set_inbox(
        &self,
        idempotency_key: &str,
        agent: AgentId,
        expected: CollectionRevision,
        action: InboxAction,
    ) -> Result<(), StoreError> {
        let (inbox, until) = match action {
            InboxAction::Pending => (PENDING, None),
            InboxAction::Settle => (SETTLED, None),
            InboxAction::Snooze(until) => (SNOOZED, Some(until)),
        };
        self.request(
            idempotency_key.into(),
            Request::SetInbox {
                id: agent.into(),
                expected: expected.0,
                inbox,
                until,
            },
        )
        .await
    }

    async fn resume_subtree(
        &self,
        idempotency_key: &str,
        agent: AgentId,
    ) -> Result<(), StoreError> {
        self.request(idempotency_key.into(), Request::ResumeSubtree(agent.into()))
            .await
    }
}

#[cfg(feature = "queries")]
impl Store {
    /// Reads the collection's current revision without scanning summaries.
    ///
    /// # Errors
    /// Returns an error if the store cannot be read.
    pub async fn collection_revision(&self) -> Result<CollectionRevision, StoreError> {
        self.worker()
            .call(|worker| {
                let transaction = worker.database.begin_read()?;
                revision(&Records(transaction.open_table(records::RECORDS)?))
                    .map(CollectionRevision)
            })
            .await
    }

    /// Expires due snoozes transactionally, including while no clients are connected.
    ///
    /// # Errors
    /// Returns an error if the store cannot commit the expirations.
    pub async fn expire_snoozes(&self, now: u64) -> Result<(), StoreError> {
        self.worker()
            .call(move |worker| {
                let transaction = worker.database.begin_write()?;
                let changed = expire(&mut Records(transaction.open_table(records::RECORDS)?), now)?;
                transaction.commit()?;
                if changed {
                    worker.listeners.notify(Topic::Agents);
                    worker.listeners.notify(Topic::Snoozes);
                }
                Ok(())
            })
            .await
    }

    /// Reads the next persisted deadline in Unix milliseconds.
    ///
    /// # Errors
    /// Returns an error if the store cannot be read.
    pub async fn next_snooze(&self) -> Result<Option<u64>, StoreError> {
        self.worker()
            .call(|worker| {
                let transaction = worker.database.begin_read()?;
                let records = Records(transaction.open_table(records::RECORDS)?);
                let first = records
                    .prefix::<(u128, u128)>(&[SNOOZE])?
                    .next()
                    .transpose()?;
                match first {
                    None => Ok(None),
                    Some((id, _)) => Ok(records
                        .get::<SummaryRecord>(&records::key(SUMMARY, id, &[]))?
                        .and_then(|row| row.value)
                        .and_then(|value| value.until)),
                }
            })
            .await
    }

    /// Registers immediately for deadline changes. Register before reading `next_snooze`.
    pub fn snooze_changed(&self) -> impl Future<Output = ()> + Send + use<> {
        self.listeners().listen(Topic::Snoozes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Store, records::Request};
    use core::assert_matches;
    use fleet_core::{
        Agent, ClientStore as _, Configured, ContentBlock, JsonObject, Message, MessageMode,
        MessageOrigin, RuntimeStore,
    };
    #[cfg(not(feature = "queries"))]
    use redb::ReadableDatabase as _;

    fn agent() -> Agent {
        Agent {
            id: 1.into(),
            role: Configured {
                name: "test".into(),
                config: JsonObject::new(),
            },
            extensions: JsonObject::new(),
        }
    }

    #[test]
    fn sync_agent_preserves_metadata_after_reopening() {
        let path =
            std::env::temp_dir().join(format!("fleet-core-metadata-{}.redb", std::process::id()));
        let agent = agent();
        let message = Message {
            id: 1.into(),
            origin: MessageOrigin::Client,
            mode: MessageMode::Steer,
            content: vec![ContentBlock::Text("Hello".into())],
        };
        let title_request = || Request::SetTitle {
            id: 1,
            expected: 1,
            title: Some("Title".into()),
        };

        futures_executor::block_on(async {
            {
                let store = Store::open(&path).unwrap();
                store.create_agent("create", &agent, None).await.unwrap();
                store
                    .request("title".into(), title_request())
                    .await
                    .unwrap();
            }

            let store = Store::open(&path).unwrap();
            let error = store
                .send_message("title", agent.id, &message)
                .await
                .unwrap_err();
            assert_matches!(error, StoreError::IdempotencyConflict);

            store
                .send_message("send", agent.id, &message)
                .await
                .unwrap();
            store.consume_messages(agent.id, None, true).await.unwrap();
            store
                .request("title".into(), title_request())
                .await
                .unwrap();
            let stored = RuntimeStore::agent(&store, agent.id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(stored.extensions["fleet.title"], "Title");

            let (agent, summary) = store
                .worker()
                .call(|worker| {
                    let transaction = worker.database.begin_read()?;
                    let records = Records(transaction.open_table(records::RECORDS)?);
                    let agent = records.agent(1)?;
                    let summary = records
                        .get::<SummaryRecord>(&records::key(SUMMARY, 1, &[]))?
                        .unwrap();
                    Ok((agent, summary))
                })
                .await
                .unwrap();
            let value = summary.value.unwrap();
            assert_eq!(agent.revision, 4);
            assert_eq!(agent.metadata_revision, 2);
            assert_eq!(summary.version, 3);
            assert_eq!(value.title.as_deref(), Some("Title"));
            assert_eq!(value.metadata_version, 2);
            assert_eq!(value.section, BUSY);
        });

        std::fs::remove_file(path).unwrap();
    }

    #[cfg(feature = "queries")]
    #[test]
    fn overdue_snoozes_expire_before_reads_after_reopening() {
        let path =
            std::env::temp_dir().join(format!("fleet-inbox-reopen-{}.redb", std::process::id()));
        futures_executor::block_on(async {
            let cursor;
            {
                let store = Store::open(&path).unwrap();
                store.create_agent("create", &agent(), None).await.unwrap();
                let page = store.agents(AgentsQuery::default()).await.unwrap();
                assert_eq!(page.agents.len(), 1);
                assert_matches!(
                    page.agents[0].kind,
                    AgentKind::Root {
                        inbox: InboxState::Pending,
                        ..
                    }
                );
                cursor = page.revision;
                store
                    .worker()
                    .call(move |worker| {
                        let tx = worker.database.begin_write()?;
                        set_inbox(
                            &mut Records(tx.open_table(records::RECORDS)?),
                            1,
                            cursor.0,
                            SNOOZED,
                            Some(1),
                            0,
                        )?;
                        tx.commit()?;
                        Ok(())
                    })
                    .await
                    .unwrap();
            }
            let store = Store::open(&path).unwrap();
            let update = store
                .agents_updates(AgentsScope::Roots, cursor)
                .await
                .unwrap();
            assert_matches!(
                update.agents[0].kind,
                AgentKind::Root {
                    inbox: InboxState::Pending,
                    ..
                }
            );
            assert_eq!(update.agents[0].since, 1);
            assert_eq!(store.next_snooze().await.unwrap(), None);
            assert_eq!(
                store.agents(AgentsQuery::default()).await.unwrap().agents,
                update.agents
            );
        });
        std::fs::remove_file(path).unwrap();
    }

    /// Creates agent 1 with the unresolved tool calls `open` and `closed`.
    #[cfg(feature = "subagents")]
    async fn caller(store: &Store) {
        use fleet_core::{
            ModelOutput, ModelProvenance, ModelResponse, ModelUsage, ToolCall, ToolKey,
        };

        let call = |id: &str| {
            ModelOutput::ToolCall(ToolCall {
                id: id.into(),
                tool: ToolKey::Tool("drive".into()),
                is_async: true,
                input: JsonObject::new(),
            })
        };
        let response = ModelResponse {
            output: vec![call("open"), call("closed")],
            usage: ModelUsage {
                input: 1,
                output: 1,
                cache_read: 0,
                cache_write: 0,
                context: 2,
            },
            provenance: ModelProvenance {
                provider_id: "test".into(),
                model_id: "test".into(),
            },
            continuation_token: None,
        };
        let message = Message {
            id: 1.into(),
            origin: MessageOrigin::Client,
            mode: MessageMode::Queue,
            content: vec![],
        };
        store
            .create_agent("root", &agent(), Some(&message))
            .await
            .unwrap();
        store.consume_messages(1.into(), None, true).await.unwrap();
        store
            .append_model_response(1.into(), 0.into(), true, &response)
            .await
            .unwrap();
    }

    /// Creates children of agent 1 and stores them as format 7 did: ended, idle, busy, snoozed,
    /// settled and pinned. Only the idle, busy and pinned children have open scopes. Also deletes
    /// a child of another agent.
    #[cfg(feature = "subagents")]
    async fn format_7_children(store: &Store) -> Vec<AgentId> {
        use fleet_core::{ToolOutput, ToolResult};
        use fleet_kit::Agents as _;

        caller(store).await;
        let open = store.agent_access(1.into()).for_call("open".into());
        let closed = store.agent_access(1.into()).for_call("closed".into());
        let pinned = JsonObject::from_iter([("fleet.pinned".into(), 5.into())]);
        let mut ids = Vec::new();
        for (access, key, extensions) in [
            (&closed, "ended", &JsonObject::new()),
            (&open, "idle", &JsonObject::new()),
            (&open, "busy", &JsonObject::new()),
            (&closed, "snoozed", &JsonObject::new()),
            (&closed, "settled", &JsonObject::new()),
            (&open, "pinned", &pinned),
        ] {
            let id = access.create(key, &agent().role, extensions).await.unwrap();
            ids.push(id);
        }
        open.send("start", ids[2], &[]).await.unwrap();
        let result = ToolResult {
            call_id: "closed".into(),
            output: ToolOutput {
                content: vec![],
                structured_content: None,
                is_error: false,
            },
        };
        store.append_tool_result(1.into(), &result).await.unwrap();
        store.reconcile_agent_scopes().await.unwrap();

        let mut deleted = Agent {
            id: 3.into(),
            ..agent()
        };
        deleted.extensions.insert(
            "fleet.parent".into(),
            serde_json::json!({
                "agent": "2",
                "call": "call",
            }),
        );
        let root = Agent {
            id: 2.into(),
            ..agent()
        };
        store.create_agent("other", &root, None).await.unwrap();
        store.create_agent("deleted", &deleted, None).await.unwrap();
        store.delete_agent(2.into()).await.unwrap();

        let inboxes = [
            (ids[0], PENDING, 30, None),
            (ids[3], SNOOZED, 10, Some(50)),
            (ids[4], SETTLED, 20, None),
        ]
        .map(|(id, inbox, since, until)| (u128::from(id), inbox, since, until));
        store
            .worker()
            .call(move |worker| {
                let transaction = worker.database.begin_write()?;
                {
                    let mut records = Records(transaction.open_table(records::RECORDS)?);
                    for (id, inbox, since, until) in inboxes {
                        let key = records::key(SUMMARY, id, &[]);
                        let old = records.get::<SummaryRecord>(&key)?.unwrap();
                        let mut value = old.value.clone().unwrap();
                        value.section = inbox;
                        value.since = since;
                        value.until = until;
                        write_summary(&mut records, id, Some(&old), value)?;
                        let version = revision(&records)?;
                        let value = serde_json::json!({
                            "role": "test",
                            "parent": {
                                "agent": 1,
                                "call": "closed",
                            },
                            "inbox": inbox,
                            "since": since,
                            "until": until,
                            "interrupt_pending": false,
                            "order": until.unwrap_or(since),
                        });
                        let record =
                            format!(r#"{{"id":{id},"version":{version},"value":{value}}}"#);
                        records.0.insert(key.as_slice(), record.as_bytes())?;
                    }
                    records.put(&[], &7_u32)?;
                }
                transaction.commit()?;
                Ok(())
            })
            .await
            .unwrap();
        ids
    }

    #[cfg(feature = "subagents")]
    #[test]
    fn upgrading_from_format_7_restates_children_by_scope() {
        let path =
            std::env::temp_dir().join(format!("fleet-child-states-{}.redb", std::process::id()));
        let children = |filter| AgentsQuery {
            filter: AgentsFilter::Children(1.into(), None, filter),
            ..AgentsQuery::default()
        };
        let state = |summary: &AgentSummary| {
            let AgentKind::Child { state, .. } = summary.kind else {
                panic!("agent is a root");
            };
            (summary.id, state)
        };

        futures_executor::block_on(async {
            let (ids, cursor) = {
                let store = Store::open(&path).unwrap();
                let ids = format_7_children(&store).await;
                let root = Agent {
                    id: 4.into(),
                    ..agent()
                };
                store.create_agent("snoozed", &root, None).await.unwrap();
                let version = store.collection_revision().await.unwrap();
                let snooze = InboxAction::Snooze(u64::MAX);
                store
                    .set_inbox("snooze", 4.into(), version, snooze)
                    .await
                    .unwrap();
                (ids, store.collection_revision().await.unwrap())
            };
            let store = Store::open(&path).unwrap();
            let snooze = store.next_snooze().await.unwrap();
            let revision = store.collection_revision().await.unwrap();
            let mut updated = Vec::new();
            let mut after = cursor;
            while after < revision {
                let scope = AgentsScope::Children(1.into(), None);
                let update = store.agents_updates(scope, after).await.unwrap();
                assert_eq!(update.removed, []);
                updated.extend(update.agents.iter().map(|summary| summary.id));
                after = update.revision;
            }
            let all = store.agents(children(ChildFilter::All)).await.unwrap();
            let ended = store
                .agents(children(ChildFilter::State(ChildState::Ended)))
                .await
                .unwrap();
            store.expire_snoozes(u64::MAX - 1).await.unwrap();
            let expired = store.collection_revision().await.unwrap();
            drop(store);
            let reopened = Store::open(&path).unwrap();
            let again = reopened.agents(children(ChildFilter::All)).await.unwrap();

            let mut states = all.agents.iter().map(state).collect::<Vec<_>>();
            states.sort_by_key(|(id, _)| ids.iter().position(|child| child == id));
            assert_eq!(
                states,
                [
                    (ids[0], ChildState::Ended),
                    (ids[1], ChildState::Idle),
                    (ids[2], ChildState::Working),
                    (ids[3], ChildState::Ended),
                    (ids[4], ChildState::Ended),
                    (ids[5], ChildState::Idle),
                ]
            );
            assert_eq!(
                ended
                    .agents
                    .iter()
                    .map(|summary| (summary.id, summary.since))
                    .collect::<Vec<_>>(),
                [(ids[3], 10), (ids[4], 20), (ids[0], 30)]
            );
            updated.sort_unstable();
            let mut restated = ids.clone();
            restated.sort_unstable();
            assert_eq!(updated, restated);
            assert_eq!(snooze, Some(u64::MAX));
            assert_eq!(expired, revision);
            assert_eq!(again, all);
            assert_eq!(reopened.collection_revision().await.unwrap(), revision);
        });
        std::fs::remove_file(path).unwrap();
    }

    #[cfg(feature = "subagents")]
    #[test]
    fn upgrading_from_format_8_indexes_and_counts_children_by_call() {
        use fleet_core::{ToolKey, ToolOutput, ToolResult};
        use fleet_kit::{Agents as _, EventQuery, Queries};

        let path =
            std::env::temp_dir().join(format!("fleet-call-children-{}.redb", std::process::id()));
        let result = ToolResult {
            call_id: "closed".into(),
            output: ToolOutput {
                content: vec![],
                structured_content: None,
                is_error: false,
            },
        };

        futures_executor::block_on(async {
            let (ids, before) = {
                let store = Store::open(&path).unwrap();
                caller(&store).await;
                let open = store.agent_access(1.into()).for_call("open".into());
                let closed = store.agent_access(1.into()).for_call("closed".into());
                let mut ids = Vec::new();
                let role = agent().role;
                for (access, key) in [(&open, "first"), (&open, "second"), (&closed, "third")] {
                    let id = access.create(key, &role, &JsonObject::new()).await.unwrap();
                    ids.push(id);
                }
                store.append_tool_result(1.into(), &result).await.unwrap();
                store
                    .worker()
                    .call(|worker| {
                        let transaction = worker.database.begin_write()?;
                        {
                            let mut records = Records(transaction.open_table(records::RECORDS)?);
                            let added = [CALL_CHILDREN].as_slice()..[SUBAGENTS + 1].as_slice();
                            records.0.retain_in(added, |_, _| false)?;
                            records.put(&[], &8_u32)?;
                        }
                        transaction.commit()?;
                        Ok(())
                    })
                    .await
                    .unwrap();
                (
                    ids,
                    store.tool_calls(1.into(), None).await.unwrap().revision,
                )
            };
            let store = Store::open(&path).unwrap();
            let changed = store.tool_calls(1.into(), Some(before)).await.unwrap();
            let events = Queries::events(&store, 1.into(), EventQuery::default())
                .await
                .unwrap();
            let query = AgentsQuery {
                filter: AgentsFilter::Children(1.into(), Some("open".into()), ChildFilter::All),
                ..AgentsQuery::default()
            };
            let open = store.agents(query).await.unwrap();
            drop(store);
            let reopened = Store::open(&path).unwrap();
            let again = reopened.tool_calls(1.into(), Some(before)).await.unwrap();

            assert_eq!(
                changed.value,
                [
                    fleet_kit::ToolCallRecord::Resolved {
                        id: "closed".into(),
                        subagents: 1,
                    },
                    fleet_kit::ToolCallRecord::Pending {
                        id: "open".into(),
                        tool: ToolKey::Tool("drive".into()),
                        is_async: true,
                        interrupt_pending: false,
                        subagents: 2,
                    },
                ]
            );
            assert_eq!(
                events.value.subagents,
                BTreeMap::from([("closed".into(), 1), ("open".into(), 2)])
            );
            let mut open = open.agents.iter().map(|agent| agent.id).collect::<Vec<_>>();
            open.sort_unstable();
            let mut expected = ids[..2].to_vec();
            expected.sort_unstable();
            assert_eq!(open, expected);
            assert_eq!(
                (again.revision, again.value),
                (changed.revision, changed.value)
            );
        });
        std::fs::remove_file(path).unwrap();
    }

    #[cfg(feature = "subagents")]
    #[test]
    fn upgrading_from_format_9_indexes_stalled_children() {
        use fleet_core::StallReason;
        use fleet_kit::{Agents as _, Queries as _};

        let path = std::env::temp_dir().join(format!(
            "fleet-stalled-children-{}.redb",
            std::process::id()
        ));
        let query = || AgentsQuery {
            filter: AgentsFilter::StalledChildren(1.into(), ChildFilter::All),
            ..AgentsQuery::default()
        };
        let reason = StallReason::RoleNotFound {
            role: "test".into(),
        };

        futures_executor::block_on(async {
            let (stalled, before, revision, calls) = {
                let store = Store::open(&path).unwrap();
                caller(&store).await;
                let open = store.agent_access(1.into()).for_call("open".into());
                let role = agent().role;
                let stalled = open
                    .create("stalled", &role, &JsonObject::new())
                    .await
                    .unwrap();
                open.create("idle", &role, &JsonObject::new())
                    .await
                    .unwrap();
                let state = store.agent_state(stalled).await.unwrap().unwrap();
                store
                    .stall(
                        stalled,
                        state.latest_event,
                        state.stall_token,
                        &reason,
                        None,
                    )
                    .await
                    .unwrap();
                store
                    .worker()
                    .call(|worker| {
                        let transaction = worker.database.begin_write()?;
                        {
                            let mut records = Records(transaction.open_table(records::RECORDS)?);
                            let added =
                                [STALLED_CHILDREN].as_slice()..[STALLED_CHILDREN + 1].as_slice();
                            records.0.retain_in(added, |_, _| false)?;
                            records.put(&[], &9_u32)?;
                        }
                        transaction.commit()?;
                        Ok(())
                    })
                    .await
                    .unwrap();
                let before = store.agents(query()).await.unwrap();
                let revision = store.collection_revision().await.unwrap();
                let calls = store.tool_calls(1.into(), None).await.unwrap().revision;
                (stalled, before, revision, calls)
            };
            let store = Store::open(&path).unwrap();
            let upgraded = store.agents(query()).await.unwrap();
            let upgraded_calls = store.tool_calls(1.into(), None).await.unwrap().revision;
            drop(store);
            let reopened = Store::open(&path).unwrap();
            let again = reopened.agents(query()).await.unwrap();

            assert_eq!(before.agents, []);
            assert_eq!((upgraded.revision, upgraded_calls), (revision, calls));
            let ids = upgraded
                .agents
                .iter()
                .map(|agent| agent.id)
                .collect::<Vec<_>>();
            assert_eq!(ids, [stalled]);
            assert_eq!(upgraded.agents[0].stalled, Some(reason));
            assert_eq!(again, upgraded);
        });
        std::fs::remove_file(path).unwrap();
    }

    #[cfg(feature = "queries")]
    #[test]
    fn deletions_recorded_without_a_parent_are_reported_as_roots() {
        let mut child = Agent {
            id: 2.into(),
            ..agent()
        };
        child.extensions.insert(
            "fleet.parent".into(),
            serde_json::json!({
                "agent": "1",
                "call": "call",
            }),
        );

        futures_executor::block_on(async {
            let store = Store::memory().unwrap();
            store.create_agent("root", &agent(), None).await.unwrap();
            store.create_agent("child", &child, None).await.unwrap();
            let before = store.collection_revision().await.unwrap();
            store.delete_agent(1.into()).await.unwrap();
            store
                .worker()
                .call(|worker| {
                    let transaction = worker.database.begin_write()?;
                    {
                        let mut records = Records(transaction.open_table(records::RECORDS)?);
                        let key = records::key(SUMMARY, 2, &[]);
                        let mut row = records.get::<SummaryRecord>(&key)?.unwrap();
                        row.deleted_parent = None;
                        records.put(&key, &row)?;
                    }
                    transaction.commit()?;
                    Ok(())
                })
                .await
                .unwrap();

            let update = store
                .agents_updates(AgentsScope::Roots, before)
                .await
                .unwrap();
            assert_eq!(update.removed, [1.into(), 2.into()]);
        });
    }

    #[cfg(feature = "queries")]
    #[test]
    fn deletion_tombstones_are_repeatable_and_absent_from_scans() {
        futures_executor::block_on(async {
            let store = Store::memory().unwrap();
            store.create_agent("create", &agent(), None).await.unwrap();
            let delayed_page = store.agents(AgentsQuery::default()).await.unwrap();
            store.delete_agent(1.into()).await.unwrap();
            store.delete_agent(1.into()).await.unwrap();
            let deleted = store
                .agents_updates(AgentsScope::Roots, delayed_page.revision)
                .await
                .unwrap();
            assert_eq!(deleted.removed, vec![1.into()]);
            assert!(deleted.revision > delayed_page.agents[0].version);
            assert_eq!(
                store
                    .agents_updates(AgentsScope::Roots, delayed_page.revision)
                    .await
                    .unwrap(),
                deleted
            );
            assert_eq!(
                store.agents(AgentsQuery::default()).await.unwrap().agents,
                []
            );
            assert_eq!(store.collection_revision().await.unwrap(), deleted.revision);

            store.create_agent("create", &agent(), None).await.unwrap();
            let error = store
                .create_agent("other", &agent(), None)
                .await
                .unwrap_err();
            assert_matches!(error, StoreError::Conflict(_));
            let error = store.resume_agent("create", 1.into()).await.unwrap_err();
            assert_matches!(error, StoreError::IdempotencyConflict);
            assert_eq!(store.collection_revision().await.unwrap(), deleted.revision);
        });
    }
}
