//! Storage for [`fleet_core`].
//!
//! Without optional features, the store exposes [`fleet_core::ClientStore`] and
//! [`fleet_core::RuntimeStore`] and does not depend on `fleet-kit`.
//!
//! The `databases` feature runs agent SQL on a separate worker. Ownership and pending cleanup
//! are maintained with all feature sets. Reopen with this feature to finish cleanup.
//!
//! The `blobs` feature implements `fleet_kit::Blobs` and resumable attachment uploads. Payloads
//! are raw values in separate tables, not embedded in event JSON. Published blobs are immutable
//! and retained until their owner is deleted. Attachment validation and ownership are maintained
//! with all feature sets.
//!
//! Stall deadlines are maintained with all feature sets. Hosts must run `Store::expire_stalls`
//! once `Store::next_stall_deadline` passes, rereading it after `Store::stall_deadline_changed`.
//! Opening the store resumes agents whose deadlines have already passed.
//!
//! Pending messages can be edited, withdrawn and moved with all feature sets. A queued message
//! from a client is placed after the last pending queued message from a client and before the
//! queued messages from tool calls that follow it. Other messages are placed at the end.
//!
//! Clients can stash messages outside the queue with [`Store::change_stash`]. Stashed messages
//! are not work. Sending one gives it a new ID and delivers it as a normal client message.
//!
//! Suspended tool calls are maintained with all feature sets. Hosts must run
//! `Store::wake_tool_calls` once `Store::next_tool_call_wake` passes, rereading it after
//! `Store::tool_call_wake_changed`. Opening the store wakes calls whose times have already passed.
//!
//! The `queries` feature enables the `fleet-kit` query and collection interfaces,
//! including title/inbox mutations and the store's snooze-management methods. It also
//! enables `Store::message_index` to page and search settled chat messages.
//! Persisted records, idempotency receipts, and index maintenance are shared by
//! both configurations, so a database can be reopened with or without `queries`.
//!
//! The `roles` feature stores versioned roles and implements [`fleet_core::Roles`] and
//! `fleet_kit::RoleStore`. Role records live in their own table, which is created and preserved
//! with all feature sets.
//!
//! The `skills` feature stores versioned skills, each a `SKILL.md` and other files at relative
//! paths. File contents live in their own table. Skill records and files are preserved with all
//! feature sets.
//!
//! The `notifications` feature claims notifications and stores the devices that receive them.
//! With all feature sets, a model completing a top-level turn with no queued messages records a
//! notification in the same transaction. Tool-requested completions do not.
//!
//! The `subagents` feature provides scoped `fleet_kit::Agents` access. Hosts must run
//! `Store::reconcile_agent_scopes` on startup and after `Store::agent_scopes_changed` to stop
//! execution whose driving call has ended. The separate `AgentTaskAccess` grant allows calls to
//! publish and message named children. Scope records are preserved with all feature sets.
//!
//! The `tool-calls` feature provides `ToolCallAccess`, which binds task handles, reads the state
//! of an agent's own tool calls and interrupts them for `fleet_kit::ToolCalls`, and
//! `Store::task_handles`, which reads the handles bound to calls. Consumed message counts are
//! recorded, and task handles preserved, with all feature sets.
//!
//! The `tool-access` feature provides `ToolAccessScope`, the receipts and state of tool calls made
//! within a driving call through tool access. They are deleted with all feature sets when the
//! driving call resolves or its agent is deleted.
//!
//! The `usage` feature implements `fleet_kit::UsageLedger`. Appending a model response or
//! compaction adds its token usage to totals by UTC hour, model, role name and kind, with all
//! feature sets. A compaction's model is the one named by the compaction entries of its input, or
//! unknown. The totals live in their own table and are kept when agents are deleted.

#[cfg(feature = "subagents")]
mod agent_access;
mod agents;
mod blob_records;
#[cfg(feature = "blobs")]
mod blobs;
mod data;
mod database_records;
#[cfg(feature = "databases")]
mod databases;
mod deletion;
#[cfg(feature = "subagents")]
mod inspection;
mod listeners;
mod message_index;
mod messages;
mod metadata;
mod notification_records;
#[cfg(feature = "notifications")]
mod notifications;
mod preview;
mod records;
mod release_records;
#[cfg(feature = "queries")]
mod releases;
mod role_records;
#[cfg(feature = "roles")]
mod roles;
mod scope_records;
mod skill_records;
#[cfg(feature = "skills")]
mod skills;
mod stalls;
mod stash;
mod store;
mod store_error;
mod suspensions;
#[cfg(feature = "tool-access")]
mod tool_access;
mod tool_access_records;
#[cfg(feature = "tool-calls")]
mod tool_call_access;
mod turn_end;
#[cfg(feature = "usage")]
mod usage;
mod usage_records;
#[cfg(feature = "tool-calls")]
mod waits;
mod worker;

#[cfg(feature = "queries")]
mod queries;

#[cfg(feature = "subagents")]
pub use self::agent_access::{AgentAccess, AgentDelivery, AgentTaskAccess};
#[cfg(feature = "blobs")]
pub use self::blobs::{AgentBlobs, MAX_BLOB_BYTES, MAX_UPLOAD_CHUNK_BYTES, Upload};
#[cfg(feature = "databases")]
pub use self::databases::{DatabaseRequest, DatabaseResult};
#[cfg(feature = "subagents")]
pub use self::inspection::Inspection;
#[cfg(feature = "queries")]
pub use self::message_index::MessageAuthor;
#[cfg(feature = "notifications")]
pub use self::notifications::NotificationClaim;
#[cfg(feature = "queries")]
pub use self::queries::message_index::{
    IndexedMessage, MessageIndex, MessageIndexQuery, MessagePageStart, MessageScope,
};
#[cfg(feature = "queries")]
pub use self::releases::{WorkspaceRelease, WorkspaceReleaseState};
#[cfg(feature = "tool-access")]
pub use self::tool_access::{ToolAccessReceipt, ToolAccessScope};
#[cfg(feature = "tool-calls")]
pub use self::tool_call_access::ToolCallAccess;
pub(crate) use self::{
    listeners::{Listeners, Topic},
    worker::WorkerHandle,
};
#[cfg(feature = "skills")]
pub use self::{
    skill_records::SkillPrecondition,
    skills::{MAX_SKILL_FILE_BYTES, Skill},
};
pub use self::{stash::StashChange, store::Store, store_error::StoreError};
