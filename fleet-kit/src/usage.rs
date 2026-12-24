use alloc::{collections::BTreeSet, vec::Vec};
use fleet_core::{ModelProvenance, RoleName, Timestamp};

/// A query for token usage totals.
///
/// Usage is recorded in UTC hours. The range selects the hours that start within it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageQuery {
    /// The inclusive start of the range.
    pub from: Timestamp,
    /// The exclusive end of the range.
    pub until: Timestamp,
    /// The dimensions to group totals by.
    pub group_by: BTreeSet<UsageDimension>,
    /// The intervals to total, or `None` for one total per group.
    pub interval: Option<UsageInterval>,
}

/// A dimension to group usage by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum UsageDimension {
    /// The provider and model.
    Model,
    /// The agent's role name.
    Role,
    /// The kind of model call.
    Kind,
}

/// An interval to total usage over.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UsageInterval {
    /// UTC hours.
    Hour,
    /// Days starting at local midnight, at an offset from UTC in minutes.
    ///
    /// Each hour belongs to the day containing its start. With an offset that is not a whole
    /// number of hours, a day's first hour starts less than an hour after its midnight.
    Day {
        /// The offset of local time from UTC in minutes.
        utc_offset: i16,
    },
}

/// The model of recorded usage.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum UsageModel {
    /// The model that served the call.
    Known(ModelProvenance),
    /// A model that could not be determined.
    Unknown,
}

/// The kind of model call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum UsageKind {
    /// A model generation, including refusals with reported usage.
    ModelResponse,
    /// A compaction.
    Compaction,
}

/// Token usage totals of a group in an interval.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct UsageTotal {
    /// The start of the interval, absent without an interval.
    pub start: Option<Timestamp>,
    /// The model, absent unless grouped by model.
    pub model: Option<UsageModel>,
    /// The role name, absent unless grouped by role.
    pub role: Option<RoleName>,
    /// The kind of model call, absent unless grouped by kind.
    pub kind: Option<UsageKind>,
    /// Input tokens, including cache reads and writes.
    pub input: u64,
    /// Output tokens.
    pub output: u64,
    /// Tokens read from cache.
    pub cache_read: u64,
    /// Tokens written to cache.
    pub cache_write: u64,
    /// The number of model responses and compactions.
    pub requests: u64,
}

/// Reads the token usage reported by appended model responses and compactions.
///
/// Usage is recorded with the append, under the agent's role name at that time. It outlives the
/// agent. Model calls whose result was never appended are not recorded.
pub trait UsageLedger {
    /// The error type returned by this provider.
    type Error: core::error::Error + Send + 'static;

    /// Returns usage totals ordered by interval start, then by group.
    ///
    /// Intervals and groups without usage are omitted.
    fn usage(
        &self,
        query: &UsageQuery,
    ) -> impl Future<Output = Result<Vec<UsageTotal>, Self::Error>> + Send;
}
