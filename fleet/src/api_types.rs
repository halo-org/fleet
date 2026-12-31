use crate::conventions::{Name, Title};
use crate::{
    Plugin, PluginEntry, PluginPreview, PluginSource, ProviderEntry, ProviderRequirements,
    ProviderStatus, RoleDefinition, plugins::ProviderCapabilities, roles,
};
use core::{fmt, num::NonZeroUsize, str::FromStr};
use fleet_core::{
    Agent, Compaction, Configured, ContentBlock, Event, EventPayload, JsonObject, JsonValue,
    Message, MessageMode, MessageOrigin, ModelCompaction, ModelInput, ModelOutput, ModelProvenance,
    ModelProviderToolCall, ModelReasoning, ModelResponse, ModelUsage, Role, RoleParameterTarget,
    StallReason, ToolCall, ToolCallId, ToolKey, ToolOutput, ToolResult, TurnEnd,
};
use fleet_kit::{
    AgentActivity, AgentMetadata, AgentUpdates, EventDirection, EventQuery, EventRecord,
    MessageRecord, Preview, PreviewContent, QueryUpdate, StashRecord, ToolCallRecord, TurnStatus,
    UsageDimension, UsageInterval, UsageKind, UsageModel, UsageQuery, UsageTotal,
};
use fleet_kit::{Extension as _, StoredRole};
use fleet_store::{MessageAuthor, MessageIndex, MessageIndexQuery, MessagePageStart, MessageScope};
use fleet_wasm::ToolList;
use serde::{
    Deserialize, Deserializer, Serialize, Serializer,
    de::{DeserializeOwned, value::MapDeserializer},
};
use std::collections::{BTreeMap, BTreeSet};

// === Configuration ===

/// A bundled or installed plugin.
#[derive(Serialize)]
pub struct ApiPlugin {
    /// The plugin name.
    pub name: String,
    /// Where the plugin comes from.
    pub source: ApiPluginSource,
    /// Whether the plugin is loaded.
    pub status: ApiProviderStatus,
    /// Why the plugin could not be loaded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The component URL, or an OCI reference prefixed with `oci://`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// The SHA-256 the component is pinned to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// The version of an installed plugin, used by edits' If-Match precondition.
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_optional_id"
    )]
    pub version: Option<u128>,
    /// The imported interfaces that contain functions, if the plugin is loaded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub imports: Option<Vec<String>>,
    /// The JSON Schema of its providers' config.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schema: Option<JsonObject>,
}

/// Where a plugin comes from.
#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ApiPluginSource {
    /// `config.json`.
    Bundled,
    /// The API.
    Installed,
}

/// A stored provider.
///
/// A provider whose record cannot be read has only its name, version, status and error.
#[derive(Serialize)]
pub struct ApiProvider {
    /// The provider name.
    pub name: String,
    /// The plugin supplying the provider.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plugin: Option<String>,
    /// Whether the provider is loaded.
    pub status: ApiProviderStatus,
    /// Why the provider could not be loaded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The config without the properties its plugin's schema marks write-only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config: Option<JsonObject>,
    /// The approved capabilities.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<ProviderCapabilities>,
    /// The provider version, used by edits' If-Match precondition.
    #[serde(serialize_with = "serialize_id")]
    pub version: u128,
}

/// Whether a stored provider or a plugin is loaded.
#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ApiProviderStatus {
    /// It is available.
    Loaded,
    /// It could not be loaded.
    Failed,
}

/// A plugin fetched for a preview.
#[derive(Serialize)]
pub struct ApiPluginPreview {
    /// The SHA-256 of the component.
    pub sha256: String,
    /// The imported interfaces that contain functions.
    pub imports: Vec<String>,
    /// The JSON Schema of its providers' config.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schema: Option<JsonObject>,
    /// The stored providers of the named plugin.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub providers: Option<Vec<ApiProviderChange>>,
}

/// The requirements of a stored provider under its plugin and under a previewed one.
#[derive(Serialize)]
pub struct ApiProviderChange {
    /// The provider name.
    pub name: String,
    /// The requirements under the plugin as it is, if they are available.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current: Option<ProviderRequirements>,
    /// The requirements under the previewed plugin, if it describes them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proposed: Option<ProviderRequirements>,
    /// Why the previewed plugin rejects the provider's config.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// The access a provider config requires.
#[derive(Serialize)]
pub struct ApiProviderPreview {
    /// The requirements its plugin describes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requirements: Option<ProviderRequirements>,
}

/// A provider's tools and toolkits, named relative to the provider.
#[derive(Serialize)]
pub struct ApiProviderTools {
    /// The tools in order of their names.
    pub tools: Vec<ApiTool>,
    /// The toolkits in order of their names.
    pub toolkits: Vec<ApiToolkit>,
}

/// A provider's tool.
#[derive(Serialize)]
pub struct ApiTool {
    /// The tool name.
    pub name: String,
    /// The display title.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// A description of the tool.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// A provider's toolkit.
#[derive(Serialize)]
pub struct ApiToolkit {
    /// The toolkit name.
    pub name: String,
    /// The names of its tools by their aliases.
    pub tools: BTreeMap<String, String>,
}

/// An available role.
#[derive(Serialize)]
pub struct ApiRole {
    /// The role name.
    pub name: String,
    /// The display title.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// A description of the role.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Whether to hide the role from selection.
    pub hidden: bool,
    /// The available parameters.
    pub parameters: BTreeMap<String, ApiRoleParameter>,
}

/// A role's full definition.
#[derive(Serialize)]
pub struct ApiRoleDefinition {
    /// The role name.
    pub name: String,
    /// The role version, used by edits' If-Match precondition.
    #[serde(serialize_with = "serialize_id")]
    pub version: u128,
    /// The definition.
    #[serde(flatten)]
    pub definition: RoleDefinition,
}

/// A role parameter.
#[derive(Serialize)]
pub struct ApiRoleParameter {
    /// The display title.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// A description of the parameter.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The JSON Schema for supplied values.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schema: Option<serde_json::Value>,
    /// The value configured by the role.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<serde_json::Value>,
}

// === Requests ===

/// A request to preview a plugin.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginPreviewRequest {
    /// The component URL, or an OCI reference prefixed with `oci://`.
    pub url: String,
    /// A plugin whose stored providers are described.
    #[serde(default)]
    pub name: Option<Name>,
}

/// A request to install or upgrade a plugin.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginRequest {
    /// The component URL, or an OCI reference prefixed with `oci://`.
    pub url: String,
    /// The SHA-256 the component must have.
    pub sha256: String,
    /// Replacements for stored providers of the plugin, by name.
    #[serde(default)]
    pub providers: BTreeMap<String, ProviderReplacementRequest>,
}

/// A replacement for a stored provider of a plugin.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderReplacementRequest {
    /// The version of the provider the replacement is based on.
    #[serde(deserialize_with = "deserialize_id")]
    pub version: u128,
    /// The configuration passed to the plugin, if it replaces the stored one.
    #[serde(default, deserialize_with = "deserialize_some")]
    pub config: Option<JsonObject>,
    /// The approved capabilities, if they replace the stored ones.
    #[serde(default, deserialize_with = "deserialize_some")]
    pub capabilities: Option<ProviderCapabilities>,
}

/// A request to preview a provider.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderPreviewRequest {
    /// The plugin name.
    pub plugin: String,
    /// The configuration passed to the plugin.
    #[serde(default)]
    pub config: JsonObject,
    /// A stored provider whose write-only properties fill those the config omits.
    #[serde(default)]
    pub name: Option<String>,
}

/// A request to create an agent.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateAgentRequest {
    /// The agent ID.
    #[serde(deserialize_with = "deserialize_id")]
    pub id: u128,
    /// The agent's role.
    pub role: String,
    /// The role parameters.
    #[serde(default)]
    pub parameters: JsonObject,
    /// The optional display title.
    pub title: Option<Title>,
    /// The initial message.
    pub message: Option<ApiMessage>,
}

/// A request to set or clear an agent's display title.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetTitleRequest {
    /// The new title, or null to clear it. The field must be present.
    #[serde(deserialize_with = "Option::deserialize")]
    pub title: Option<Title>,
}

/// A request to pin or unpin an agent.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetPinnedRequest {
    /// Whether the agent should be pinned.
    pub pinned: bool,
}

/// A new stashed message.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SaveStashRequest {
    /// The new message ID.
    #[serde(deserialize_with = "deserialize_id")]
    pub id: u128,
    /// The content blocks.
    pub content: Vec<ApiContentBlock>,
}

/// A request to stash a pending message.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StashPendingRequest {
    /// The new stash ID.
    #[serde(deserialize_with = "deserialize_id")]
    pub id: u128,
}

/// A request to send a stashed message.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SendStashedRequest {
    /// The new message ID.
    #[serde(deserialize_with = "deserialize_id")]
    pub id: u128,
    /// How the message should be delivered.
    pub mode: ApiMessageMode,
}

/// A request to replace the content of a pending or stashed message.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EditMessageRequest {
    /// The new content blocks.
    pub content: Vec<ApiContentBlock>,
}

/// A request to move a pending message.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MoveMessageRequest {
    /// The pending message to move before, or null for the end of the queue. The field must be
    /// present.
    #[serde(deserialize_with = "deserialize_nullable_id")]
    pub before: Option<u128>,
}

/// A request to interrupt an agent.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InterruptAgentRequest {
    /// Whether to interrupt async tool calls as well as the turn.
    pub include_async_tool_calls: bool,
    /// A message to send with the interrupt.
    pub message: Option<ApiMessage>,
}

/// A request to interrupt tool calls without interrupting the agent.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InterruptToolCallsRequest {
    /// The IDs of the tool calls to interrupt.
    pub call_ids: Vec<String>,
}

/// A request to resume an agent and its stalled descendants.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
#[expect(
    clippy::empty_structs_with_brackets,
    reason = "the request is an empty JSON object"
)]
pub struct ResumeAgentRequest {}

/// A query for changes after a revision.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SinceQuery {
    /// The exclusive starting revision.
    #[serde(default, deserialize_with = "deserialize_optional_id")]
    pub since: Option<u128>,
}

/// A query for an agent's events.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EventsQuery {
    /// The exclusive starting cursor.
    #[serde(default, deserialize_with = "deserialize_optional_id")]
    pub from: Option<u128>,
    /// The exclusive stopping cursor.
    #[serde(default, deserialize_with = "deserialize_optional_id")]
    pub until: Option<u128>,
    /// The direction to read events.
    #[serde(default)]
    pub direction: ApiEventDirection,
    /// The maximum number of events to return.
    #[serde(
        default = "default_event_limit",
        deserialize_with = "deserialize_limit"
    )]
    pub limit: NonZeroUsize,
    /// The exclusive starting revision.
    #[serde(default, deserialize_with = "deserialize_optional_id")]
    pub since: Option<u128>,
}

// === Message index ===

/// A page or search of settled chat messages.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MessageIndexReadQuery {
    /// Omission requests the original client-only response.
    #[serde(default, deserialize_with = "deserialize_some")]
    author: Option<MessageScope>,
    #[serde(default, deserialize_with = "deserialize_optional_number")]
    offset: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_optional_id")]
    around: Option<u128>,
    #[serde(default, deserialize_with = "deserialize_optional_number")]
    limit: Option<NonZeroUsize>,
    #[serde(default, deserialize_with = "deserialize_some")]
    highlight: Option<String>,
    #[serde(default, deserialize_with = "deserialize_some")]
    search: Option<String>,
}

/// A page of messages or the positions that matched a search.
#[derive(Serialize)]
#[serde(untagged)]
pub enum ApiMessageIndex {
    Page {
        total: u64,
        messages: Vec<ApiIndexedMessage>,
    },
    Matches {
        positions: Vec<u64>,
    },
}

#[derive(Serialize)]
pub struct ApiIndexedMessage {
    position: u64,
    #[serde(serialize_with = "serialize_id")]
    cursor: u128,
    #[serde(skip_serializing_if = "Option::is_none")]
    author: Option<MessageAuthor>,
    #[serde(skip_serializing_if = "Option::is_none")]
    run: Option<usize>,
    preview: String,
}

impl FromStr for MessageIndexReadQuery {
    type Err = serde::de::value::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::deserialize(MapDeserializer::new(form_urlencoded::parse(
            value.as_bytes(),
        )))
    }
}

impl MessageIndexReadQuery {
    pub fn into_parts(self) -> Result<(Option<MessageScope>, MessageIndexQuery), &'static str> {
        if self
            .search
            .iter()
            .chain(&self.highlight)
            .any(|text| text.encode_utf16().count() > 256)
        {
            return Err("search and highlight must be at most 256 UTF-16 units");
        }
        if let Some(search) = self.search {
            if self.offset.is_some()
                || self.around.is_some()
                || self.limit.is_some()
                || self.highlight.is_some()
            {
                return Err("search cannot be combined with page parameters");
            }
            return Ok((self.author, MessageIndexQuery::Search(search)));
        }
        let start = match (self.offset, self.around) {
            (None, None) => MessagePageStart::Latest,
            (Some(offset), None) => MessagePageStart::Offset(offset),
            (None, Some(cursor)) => MessagePageStart::Around(cursor.into()),
            (Some(_), Some(_)) => return Err("offset and around cannot be combined"),
        };
        Ok((
            self.author,
            MessageIndexQuery::Page {
                start,
                limit: self.limit.unwrap_or_else(default_event_limit),
                highlight: self.highlight,
            },
        ))
    }
}

impl ApiMessageIndex {
    pub fn new(index: MessageIndex, scope: Option<MessageScope>) -> Self {
        match index {
            MessageIndex::Page { total, messages } => Self::Page {
                total,
                messages: messages
                    .into_iter()
                    .map(|message| ApiIndexedMessage {
                        position: message.position,
                        cursor: message.cursor.into(),
                        author: scope.map(|_| message.author),
                        run: scope.map(|_| message.run),
                        preview: message.preview,
                    })
                    .collect(),
            },
            MessageIndex::Matches(positions) => Self::Matches { positions },
        }
    }
}

// === Agents ===

/// A stateless collection scan.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentsReadQuery {
    #[serde(default, deserialize_with = "deserialize_optional_id")]
    parent: Option<u128>,
    #[serde(default, deserialize_with = "deserialize_some")]
    call: Option<String>,
    #[serde(default, deserialize_with = "deserialize_some")]
    inbox: Option<ApiInboxFilter>,
    #[serde(default, deserialize_with = "deserialize_some")]
    state: Option<ApiChildFilter>,
    #[serde(default, deserialize_with = "deserialize_some")]
    stalled: Option<ApiStalled>,
    #[serde(default, deserialize_with = "deserialize_agent_position")]
    from: Option<fleet_kit::AgentPosition>,
    #[serde(default, deserialize_with = "deserialize_agent_position")]
    until: Option<fleet_kit::AgentPosition>,
    #[serde(default)]
    direction: ApiEventDirection,
    #[serde(
        default = "default_event_limit",
        deserialize_with = "deserialize_limit"
    )]
    limit: NonZeroUsize,
    #[serde(default, deserialize_with = "deserialize_optional_id")]
    since: Option<u128>,
}

/// The agents a collection subscription covers: roots, or one agent's children.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentsSubscriptionQuery {
    #[serde(default, deserialize_with = "deserialize_optional_id")]
    parent: Option<u128>,
    #[serde(default, deserialize_with = "deserialize_some")]
    call: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ApiInboxFilter {
    #[default]
    All,
    Unsettled,
    Pending,
    Busy,
    Snoozed,
    Settled,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ApiChildFilter {
    #[default]
    All,
    Live,
    Idle,
    Working,
    Ended,
}

/// Selects children that are stalled or have stalled descendants. Only `true` is accepted.
#[derive(Debug, Deserialize)]
enum ApiStalled {
    #[serde(rename = "true")]
    True,
}

impl FromStr for AgentsReadQuery {
    type Err = serde::de::value::Error;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::deserialize(MapDeserializer::new(form_urlencoded::parse(
            value.as_bytes(),
        )))
    }
}

impl TryFrom<AgentsReadQuery> for fleet_kit::AgentsQuery {
    type Error = &'static str;

    fn try_from(value: AgentsReadQuery) -> Result<Self, Self::Error> {
        use fleet_kit::{AgentSection, AgentsFilter};
        let filter = match (
            value.parent,
            value.call,
            value.inbox,
            value.state,
            value.stalled,
        ) {
            (Some(_), _, Some(_), _, _) => return Err("inbox cannot be combined with parent"),
            (None, Some(_), _, _, _) => return Err("call requires parent"),
            (None, _, _, Some(_), _) => return Err("state requires parent"),
            (None, _, _, _, Some(_)) => return Err("stalled requires parent"),
            (Some(_), Some(_), _, _, Some(_)) => {
                return Err("stalled cannot be combined with call");
            }
            (None, None, inbox, None, None) => {
                AgentsFilter::Roots(inbox.unwrap_or_default().into())
            }
            (Some(parent), call, None, state, None) => AgentsFilter::Children(
                parent.into(),
                call.map(Into::into),
                state.unwrap_or_default().into(),
            ),
            (Some(parent), None, None, state, Some(ApiStalled::True)) => {
                AgentsFilter::StalledChildren(parent.into(), state.unwrap_or_default().into())
            }
        };
        let children = !matches!(filter, AgentsFilter::Roots(_));
        if [value.from, value.until]
            .into_iter()
            .flatten()
            .any(|position| matches!(position.section, AgentSection::Child(_)) != children)
        {
            return Err("agent position belongs to another scan");
        }
        Ok(Self {
            filter,
            from: value.from,
            until: value.until,
            direction: value.direction.into(),
            limit: value.limit,
            since: value.since.map(fleet_kit::CollectionRevision),
        })
    }
}

impl FromStr for AgentsSubscriptionQuery {
    type Err = serde::de::value::Error;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::deserialize(MapDeserializer::new(form_urlencoded::parse(
            value.as_bytes(),
        )))
    }
}

impl TryFrom<AgentsSubscriptionQuery> for fleet_kit::AgentsScope {
    type Error = &'static str;

    fn try_from(value: AgentsSubscriptionQuery) -> Result<Self, Self::Error> {
        match (value.parent, value.call) {
            (None, Some(_)) => Err("call requires parent"),
            (None, None) => Ok(Self::Roots),
            (Some(parent), call) => Ok(Self::Children(parent.into(), call.map(Into::into))),
        }
    }
}

impl From<ApiInboxFilter> for fleet_kit::InboxFilter {
    fn from(value: ApiInboxFilter) -> Self {
        use fleet_kit::InboxState;
        match value {
            ApiInboxFilter::All => Self::All,
            ApiInboxFilter::Unsettled => Self::Unsettled,
            ApiInboxFilter::Pending => Self::State(InboxState::Pending),
            ApiInboxFilter::Busy => Self::State(InboxState::Busy),
            ApiInboxFilter::Snoozed => Self::State(InboxState::Snoozed),
            ApiInboxFilter::Settled => Self::State(InboxState::Settled),
        }
    }
}

impl From<ApiChildFilter> for fleet_kit::ChildFilter {
    fn from(value: ApiChildFilter) -> Self {
        use fleet_kit::ChildState;
        match value {
            ApiChildFilter::All => Self::All,
            ApiChildFilter::Live => Self::Live,
            ApiChildFilter::Idle => Self::State(ChildState::Idle),
            ApiChildFilter::Working => Self::State(ChildState::Working),
            ApiChildFilter::Ended => Self::State(ChildState::Ended),
        }
    }
}

const fn section_name(value: fleet_kit::AgentSection) -> &'static str {
    use fleet_kit::{AgentSection, ChildState, InboxState};
    match value {
        AgentSection::Inbox(InboxState::Pending) => "pending",
        AgentSection::Inbox(InboxState::Busy) => "busy",
        AgentSection::Inbox(InboxState::Snoozed) => "snoozed",
        AgentSection::Inbox(InboxState::Settled) => "settled",
        AgentSection::Child(ChildState::Idle) => "idle",
        AgentSection::Child(ChildState::Working) => "working",
        AgentSection::Child(ChildState::Ended) => "ended",
    }
}

fn agent_position(value: fleet_kit::AgentPosition) -> String {
    format!(
        "{}:{}:{}",
        section_name(value.section),
        value.order,
        value.id
    )
}

fn deserialize_agent_position<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<fleet_kit::AgentPosition>, D::Error> {
    use fleet_kit::{AgentSection, ChildState, InboxState};
    let value = String::deserialize(deserializer)?;
    let invalid = || serde::de::Error::custom("invalid agent position");
    let mut parts = value.split(':');
    let section = match parts.next() {
        Some("pending") => AgentSection::Inbox(InboxState::Pending),
        Some("busy") => AgentSection::Inbox(InboxState::Busy),
        Some("snoozed") => AgentSection::Inbox(InboxState::Snoozed),
        Some("settled") => AgentSection::Inbox(InboxState::Settled),
        Some("idle") => AgentSection::Child(ChildState::Idle),
        Some("working") => AgentSection::Child(ChildState::Working),
        Some("ended") => AgentSection::Child(ChildState::Ended),
        _ => return Err(invalid()),
    };
    let order = parts
        .next()
        .ok_or_else(invalid)?
        .parse::<u128>()
        .map_err(|_| invalid())?;
    let id = parts
        .next()
        .ok_or_else(invalid)?
        .parse::<u128>()
        .map_err(|_| invalid())?;
    if parts.next().is_some() {
        return Err(invalid());
    }
    Ok(Some(fleet_kit::AgentPosition {
        section,
        order,
        id: id.into(),
    }))
}

/// An idle agent's desired inbox state.
#[derive(Debug, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
#[expect(
    clippy::empty_enum_variants_with_brackets,
    reason = "Serde only rejects unknown fields for struct variants"
)]
pub enum SetInboxRequest {
    /// Restore to pending.
    Pending {},
    /// Settle the agent.
    Settled {},
    /// Snooze until Unix milliseconds.
    Snoozed {
        /// Deadline in Unix milliseconds.
        until: u64,
    },
}

impl From<SetInboxRequest> for fleet_kit::InboxAction {
    fn from(value: SetInboxRequest) -> Self {
        match value {
            SetInboxRequest::Pending {} => Self::Pending,
            SetInboxRequest::Settled {} => Self::Settle,
            SetInboxRequest::Snoozed { until } => Self::Snooze(until),
        }
    }
}

/// The collection representation; excludes conversation and preview content.
#[derive(Debug, Serialize)]
pub struct ApiAgentSummary {
    #[serde(serialize_with = "serialize_id")]
    id: u128,
    role: String,
    title: Option<String>,
    #[serde(serialize_with = "serialize_id")]
    metadata_version: u128,
    #[serde(serialize_with = "serialize_id")]
    version: u128,
    #[serde(flatten)]
    kind: ApiAgentKind,
    since: u64,
    interrupt_pending: bool,
    stalled: Option<ApiStallReason>,
    stalled_until: Option<u64>,
    stalled_descendants: u64,
    position: String,
}

/// A root agent's inbox fields or a child's parent and state.
#[derive(Debug, Serialize)]
#[serde(untagged)]
enum ApiAgentKind {
    Root {
        pinned: Option<u64>,
        inbox: &'static str,
        #[serde(skip_serializing_if = "Option::is_none")]
        until: Option<u64>,
    },
    Child {
        parent: ApiAgentParent,
        state: &'static str,
    },
}

impl From<fleet_kit::AgentSummary> for ApiAgentSummary {
    fn from(value: fleet_kit::AgentSummary) -> Self {
        use fleet_kit::{AgentKind, AgentSection};
        Self {
            id: value.id.into(),
            role: value.role.to_string(),
            title: value.title,
            metadata_version: value.metadata_version.into(),
            version: value.version.0,
            kind: match value.kind {
                AgentKind::Root {
                    inbox,
                    until,
                    pinned,
                } => ApiAgentKind::Root {
                    pinned,
                    inbox: section_name(AgentSection::Inbox(inbox)),
                    until,
                },
                AgentKind::Child { parent, state } => ApiAgentKind::Child {
                    parent: parent.into(),
                    state: section_name(AgentSection::Child(state)),
                },
            },
            since: value.since,
            interrupt_pending: value.interrupt_pending,
            stalled: value.stalled.map(Into::into),
            stalled_until: value.stalled_until.map(Into::into),
            stalled_descendants: value.stalled_descendants,
            position: agent_position(value.position),
        }
    }
}

/// The tool call that created an agent.
#[derive(Debug, Serialize)]
pub struct ApiAgentParent {
    /// The agent that made the call.
    #[serde(serialize_with = "serialize_id")]
    pub agent: u128,
    /// The call that created the agent.
    pub call: String,
}

impl From<fleet_kit::AgentParent> for ApiAgentParent {
    fn from(value: fleet_kit::AgentParent) -> Self {
        Self {
            agent: value.agent.into(),
            call: value.call.into(),
        }
    }
}

/// One collection page. A non-null next position means more rows were present.
#[derive(Debug, Serialize)]
pub struct ApiAgentsPage {
    agents: Vec<ApiAgentSummary>,
    next: Option<String>,
}

impl From<fleet_kit::AgentsPage> for ApiAgentsPage {
    fn from(value: fleet_kit::AgentsPage) -> Self {
        Self {
            agents: value.agents.into_iter().map(Into::into).collect(),
            next: value.next.map(agent_position),
        }
    }
}

/// A complete collection revision group; its revision is the SSE ID.
#[derive(Debug, Serialize)]
pub struct ApiAgentsUpdates {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    agents: Vec<ApiAgentSummary>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    removed: Vec<String>,
}

impl From<fleet_kit::AgentsUpdates> for ApiAgentsUpdates {
    fn from(value: fleet_kit::AgentsUpdates) -> Self {
        Self {
            agents: value.agents.into_iter().map(Into::into).collect(),
            removed: value.removed.into_iter().map(|id| id.to_string()).collect(),
        }
    }
}

/// The resources changed by an agent update.
#[derive(Debug, Serialize)]
pub struct ApiAgentUpdates {
    /// The agent's metadata.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<ApiAgent>,
    /// The changed messages.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub messages: Vec<ApiMessageRecord>,
    /// The changed stashed messages.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub stash: Vec<ApiStashRecord>,
    /// The agent's activity.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activity: Option<ApiAgentActivity>,
    /// The changed tool calls.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ApiToolCallRecord>,
    /// The changed events.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub events: Vec<ApiEvent>,
}

/// An agent's metadata.
#[derive(Debug, Serialize)]
pub struct ApiAgent {
    /// The agent ID.
    #[serde(serialize_with = "serialize_id")]
    pub id: u128,
    /// The role name.
    pub role: String,
    /// The role parameters.
    pub parameters: JsonObject,
    /// The tool call that created the agent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<ApiAgentParent>,
    /// The optional display title.
    pub title: Option<String>,
    /// When the agent was pinned, in Unix milliseconds.
    pub pinned: Option<u64>,
    /// The last metadata change, used by title and pin edits' If-Match precondition.
    #[serde(serialize_with = "serialize_id")]
    pub metadata_version: u128,
}

/// An agent's activity.
#[derive(Debug, Serialize)]
pub struct ApiAgentActivity {
    /// Whether a turn is in progress.
    pub turn: ApiTurnStatus,
    /// Whether an agent-wide interrupt is pending.
    pub interrupt_pending: bool,
    /// Whether the pending interrupt includes async tool calls.
    pub interrupt_includes_async_tool_calls: bool,
    /// Why the agent is stalled, or null.
    pub stalled: Option<ApiStallReason>,
    /// When the agent's stall is cleared in Unix milliseconds, or null.
    pub stalled_until: Option<u64>,
    /// How many of the agent's descendants are stalled.
    pub stalled_descendants: u64,
}

/// Why an agent is stalled.
#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ApiStallReason {
    /// The agent's role does not exist.
    RoleNotFound {
        /// The role name.
        role: String,
    },
    /// The role's model does not exist.
    ModelNotFound {
        /// The role name.
        role: String,
        /// The model name.
        model: String,
    },
    /// A tool of the role does not exist.
    ToolNotFound {
        /// The role name.
        role: String,
        /// The alias the role gives the tool.
        alias: String,
        /// The tool name.
        tool: String,
    },
    /// A toolkit of the role does not exist.
    ToolkitNotFound {
        /// The role name.
        role: String,
        /// The alias the role gives the toolkit.
        alias: String,
        /// The toolkit name.
        toolkit: String,
    },
    /// The agent's parameters cannot be applied to the role's model config.
    InvalidModelParameters {
        /// The role name.
        role: String,
    },
    /// The agent's parameters cannot be applied to a tool config of the role.
    InvalidToolParameters {
        /// The role name.
        role: String,
    },
    /// The agent's parameters cannot be applied to a toolkit config of the role.
    InvalidToolkitParameters {
        /// The role name.
        role: String,
    },
    /// The agent's parameters cannot be applied to the role's extensions.
    InvalidExtensionParameters {
        /// The role name.
        role: String,
    },
    /// The model's provider needs a change, such as signing in.
    ModelError {
        /// The model name.
        model: String,
    },
    /// The tools provider needs a change to load the role's tools.
    ToolsError {
        /// The role name.
        role: String,
    },
    /// The tool's provider needs a change, such as signing in.
    ToolError {
        /// The tool name.
        tool: String,
    },
    /// The toolkit's provider needs a change, such as signing in.
    ToolkitError {
        /// The toolkit name.
        toolkit: String,
    },
    /// The tools provider needs a change to answer a call to a tool the role does not have.
    UnknownToolError {
        /// The toolkit alias the model called, absent for a tool of the role.
        #[serde(skip_serializing_if = "Option::is_none")]
        toolkit: Option<String>,
        /// The alias the model called.
        alias: String,
    },
}

/// A turn's current status.
#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ApiTurnStatus {
    /// The agent is responding.
    Active,
    /// The agent has no active turn.
    Idle,
}

// === Previews ===

/// Transient model activity or accumulated response output.
#[derive(Debug, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ApiPreview {
    /// A response being streamed.
    Streaming {
        /// The event the response is answering.
        #[serde(serialize_with = "serialize_id")]
        input_cursor: u128,
        /// The partial output blocks.
        output: Vec<ApiPreviewBlock>,
    },
    /// A compaction attempt has started and may be waiting to retry.
    Compacting {
        /// The last event included in the compaction attempt.
        #[serde(serialize_with = "serialize_id")]
        input_cursor: u128,
    },
    /// No model activity or response output is available.
    Idle,
}

/// A partial output block.
#[derive(Debug, Serialize)]
pub struct ApiPreviewBlock {
    /// The output index.
    pub index: u32,
    /// The partial content.
    #[serde(flatten)]
    pub content: ApiPreviewContent,
}

/// The partial content of an output block.
#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ApiPreviewContent {
    /// Response text.
    Text {
        /// The text received so far.
        text: String,
    },
    /// Reasoning text.
    Reasoning {
        /// The text received so far.
        text: String,
    },
    /// A tool call.
    ToolCall {
        /// The tool call ID.
        id: String,
        /// The toolkit alias, absent for a tool of the role.
        #[serde(skip_serializing_if = "Option::is_none")]
        toolkit: Option<String>,
        /// The tool alias.
        tool: String,
        /// The partial JSON input.
        input: String,
    },
    /// A tool call handled by the model provider.
    ProviderToolCall {
        /// The call ID assigned by the provider.
        call_id: String,
        /// The provider's name for the tool.
        name: String,
        /// The content received so far.
        content: String,
    },
}

/// Selects the block receiving preview text.
#[derive(Debug, Serialize)]
pub struct ApiPreviewSelection<'a> {
    /// The output index.
    pub index: u32,
    /// Metadata for a new block.
    #[serde(flatten)]
    pub kind: Option<ApiPreviewKind<'a>>,
}

/// Metadata for a new preview block.
#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ApiPreviewKind<'a> {
    /// Response text.
    Text,
    /// Reasoning text.
    Reasoning,
    /// A tool call.
    ToolCall {
        /// The tool call ID.
        id: &'a str,
        /// The toolkit alias, absent for a tool of the role.
        #[serde(skip_serializing_if = "Option::is_none")]
        toolkit: Option<&'a str>,
        /// The tool alias.
        tool: &'a str,
    },
    /// A tool call handled by the model provider.
    ProviderToolCall {
        /// The call ID assigned by the provider.
        call_id: &'a str,
        /// The provider's name for the tool.
        name: &'a str,
    },
}

// === Models ===

/// Input to a model.
#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ApiModelInput {
    /// Content of a message to the agent.
    User {
        /// Where the message came from.
        origin: ApiMessageOrigin,
        /// The content blocks.
        content: Vec<ApiContentBlock>,
    },
    /// A previous model response.
    Assistant {
        /// The model that produced the response.
        provenance: ApiModelProvenance,
        /// The output blocks.
        output: Vec<ApiModelOutput>,
    },
    /// Output of a tool call that continues in the background.
    ToolCallDetached(ApiToolResult),
    /// A tool result.
    ToolResult(ApiToolResult),
    /// Compacted model context.
    Compaction {
        /// The model that produced the compaction.
        provenance: ApiModelProvenance,
        /// The compacted context.
        #[serde(flatten)]
        compaction: ApiModelCompaction,
    },
    /// A turn boundary.
    TurnEnd(ApiTurnEnd),
}

/// A response from a model.
#[derive(Debug, Serialize)]
pub struct ApiModelResponse {
    /// The output blocks.
    pub output: Vec<ApiModelOutput>,
    /// The token usage.
    pub usage: ApiModelUsage,
    /// The model that produced the response.
    pub provenance: ApiModelProvenance,
    /// A token to continue from this response.
    pub continuation_token: Option<String>,
}

/// An output block from a model.
#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ApiModelOutput {
    /// Text content.
    Text {
        /// The text.
        text: String,
    },
    /// Reasoning content.
    Reasoning(ApiModelReasoning),
    /// A tool call.
    ToolCall(ApiToolCall),
    /// A tool call handled by the model provider.
    ProviderToolCall(ApiModelProviderToolCall),
}

/// Reasoning output from a model.
#[derive(Debug, Serialize)]
pub struct ApiModelReasoning {
    /// The readable content.
    pub content: Option<String>,
    /// The opaque content.
    pub redacted_content: Option<String>,
    /// The content's signature or ID.
    pub attestation: Option<String>,
}

/// A tool call handled by the model provider.
#[derive(Debug, Serialize)]
pub struct ApiModelProviderToolCall {
    /// The call ID assigned by the provider.
    pub call_id: String,
    /// The provider's name for the tool.
    pub name: String,
    /// The readable content.
    pub content: Option<String>,
    /// The opaque provider data.
    pub payload: String,
}

/// Compacted context from a model.
#[derive(Debug, Serialize)]
pub struct ApiModelCompaction {
    /// The readable summary.
    pub content: Option<String>,
    /// The opaque content.
    pub redacted_content: Option<String>,
    /// The content's signature or ID.
    pub attestation: Option<String>,
}

/// The token usage of a model call.
#[derive(Debug, Serialize)]
pub struct ApiModelUsage {
    /// The input tokens, including cache reads and writes.
    pub input: u32,
    /// The output tokens.
    pub output: u32,
    /// The tokens read from cache.
    pub cache_read: u32,
    /// The tokens written to cache.
    pub cache_write: u32,
    /// Tokens in context after the call.
    pub context: u32,
}

/// The source of a model response.
#[derive(Debug, Serialize)]
pub struct ApiModelProvenance {
    /// The model provider ID.
    pub provider_id: String,
    /// The model ID.
    pub model_id: String,
}

// === Tools ===

/// A tool call's current state.
#[derive(Debug, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ApiToolCallRecord {
    /// A tool call without a committed result.
    Pending {
        /// The tool call ID.
        id: String,
        /// The toolkit alias, absent for a tool of the role.
        #[serde(skip_serializing_if = "Option::is_none")]
        toolkit: Option<String>,
        /// The tool alias.
        tool: String,
        /// Whether the agent can continue before the call completes.
        is_async: bool,
        /// Whether an interrupt is pending for this tool call alone.
        interrupt_pending: bool,
        /// How many agents the call has created, absent when none.
        #[serde(skip_serializing_if = "is_zero")]
        subagents: u64,
    },
    /// A tool call with a committed result.
    Resolved {
        /// The tool call ID.
        id: String,
        /// How many agents the call has created, absent when none.
        #[serde(skip_serializing_if = "is_zero")]
        subagents: u64,
    },
}

/// A request to call a tool.
#[derive(Debug, Serialize)]
pub struct ApiToolCall {
    /// The tool call ID.
    pub id: String,
    /// The toolkit alias, absent for a tool of the role.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub toolkit: Option<String>,
    /// The tool alias.
    pub tool: String,
    /// Whether the model may continue before the tool completes.
    pub is_async: bool,
    /// The tool input.
    pub input: JsonObject,
}

/// The result of a tool call.
#[derive(Debug, Serialize)]
pub struct ApiToolResult {
    /// The tool call ID.
    pub call_id: String,
    /// The tool output.
    pub output: ApiToolOutput,
}

/// The output of a tool call.
#[derive(Debug, Serialize)]
pub struct ApiToolOutput {
    /// The content blocks.
    pub content: Vec<ApiContentBlock>,
    /// The structured output.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub structured_content: Option<JsonValue>,
    /// Whether the tool returned an error.
    pub is_error: bool,
}

// === Content ===

/// A content block.
#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ApiContentBlock {
    /// Text content.
    Text {
        /// The text.
        text: String,
    },
    /// A file supplied as message or tool content.
    Attachment {
        /// The blob identity.
        #[serde(serialize_with = "serialize_id", deserialize_with = "deserialize_id")]
        blob_id: u128,
        /// The media type of the blob.
        media_type: String,
        /// The filename supplied with this attachment.
        #[serde(skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
    /// An image from clients that send only the blob identity.
    Image {
        /// The blob identity.
        #[serde(serialize_with = "serialize_id", deserialize_with = "deserialize_id")]
        blob_id: u128,
    },
}

// === Messages ===

/// A message's current state.
#[derive(Debug, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ApiMessageRecord {
    /// A message waiting to be consumed.
    Pending {
        /// The position in the queue, which changes when the queue is reordered.
        #[serde(serialize_with = "serialize_id")]
        position: u128,
        /// The message.
        #[serde(flatten)]
        message: ApiMessage,
        /// Where the message came from.
        origin: ApiMessageOrigin,
    },
    /// A message that was consumed.
    Consumed {
        /// The message ID.
        #[serde(serialize_with = "serialize_id")]
        id: u128,
    },
    /// A message that was deleted.
    Deleted {
        /// The message ID.
        #[serde(serialize_with = "serialize_id")]
        id: u128,
    },
}

/// A stashed message's current state.
#[derive(Debug, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ApiStashRecord {
    /// A message saved for later.
    Stashed {
        #[serde(serialize_with = "serialize_id")]
        id: u128,
        #[serde(serialize_with = "serialize_id")]
        position: u128,
        content: Vec<ApiContentBlock>,
    },
    /// A message removed from the stash.
    Deleted {
        #[serde(serialize_with = "serialize_id")]
        id: u128,
    },
}

/// A message to an agent.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ApiMessage {
    /// The message ID.
    #[serde(deserialize_with = "deserialize_id", serialize_with = "serialize_id")]
    pub id: u128,
    /// How the message should be delivered.
    pub mode: ApiMessageMode,
    /// The content blocks.
    pub content: Vec<ApiContentBlock>,
}

/// Where a message came from.
#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ApiMessageOrigin {
    /// A client.
    Client,
    /// A tool call of the receiving agent.
    ToolCall {
        /// The tool call ID.
        call_id: String,
    },
}

/// How a message should be delivered.
#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ApiMessageMode {
    /// Steers the current turn.
    Steer,
    /// Waits for the next turn.
    Queue,
}

// === Compaction ===

/// A compaction of an agent's model context.
#[derive(Debug, Serialize)]
pub struct ApiCompaction {
    /// The last event included in the compaction.
    #[serde(serialize_with = "serialize_id")]
    pub last_event: u128,
    /// The replacement model input.
    pub input: Vec<ApiModelInput>,
    /// The unresolved tool calls.
    pub pending_tool_calls: Vec<ApiToolCall>,
    /// The token usage.
    pub usage: ApiModelUsage,
}

// === Turns ===

/// The end of a turn.
#[derive(Debug, Serialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum ApiTurnEnd {
    /// The agent finished responding.
    Completed,
    /// A tool finished the turn without further inference.
    ToolRequested,
    /// The turn was interrupted.
    Interrupted,
    /// The provider refused to generate a response.
    Refused {
        /// Why the provider refused the request.
        message: String,
        /// The provider and model that refused the request.
        provenance: ApiModelProvenance,
        /// Token usage, if reported by the provider.
        usage: Option<ApiModelUsage>,
    },
}

// === Events ===

/// An event in an agent's history.
#[derive(Debug, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ApiEvent {
    /// An event in the log.
    Settled {
        /// The event cursor.
        #[serde(serialize_with = "serialize_id")]
        cursor: u128,
        /// The event payload.
        payload: ApiEventPayload,
        /// How many agents each tool call of a model response has created, in event pages.
        ///
        /// Calls that have created none are left out, and so is an empty map.
        #[serde(skip_serializing_if = "BTreeMap::is_empty")]
        subagents: BTreeMap<String, u64>,
    },
    /// An event that was deleted.
    Deleted {
        /// The event cursor.
        #[serde(serialize_with = "serialize_id")]
        cursor: u128,
    },
}

/// The payload of an agent event.
#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ApiEventPayload {
    /// Input sent to the agent.
    Input {
        /// The message ID.
        #[serde(serialize_with = "serialize_id")]
        message_id: u128,
        /// Where the message came from.
        origin: ApiMessageOrigin,
        /// The content blocks.
        content: Vec<ApiContentBlock>,
    },
    /// A model response.
    ModelResponse(ApiModelResponse),
    /// Output of a tool call that continues in the background.
    ToolCallDetached(ApiToolResult),
    /// A tool result.
    ToolResult(ApiToolResult),
    /// Compacted model context.
    Compaction(ApiCompaction),
    /// The end of a turn.
    TurnEnd(ApiTurnEnd),
}

/// The direction to read events.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApiEventDirection {
    /// Reads from oldest to newest.
    #[default]
    Forward,
    /// Reads from newest to oldest.
    Backward,
}

// === Usage ===

/// A query for token usage totals.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsageReadQuery {
    #[serde(deserialize_with = "deserialize_number")]
    from: u64,
    #[serde(deserialize_with = "deserialize_number")]
    until: u64,
    #[serde(default, deserialize_with = "deserialize_usage_dimensions")]
    group_by: BTreeSet<UsageDimension>,
    #[serde(default, deserialize_with = "deserialize_some")]
    interval: Option<ApiUsageInterval>,
    #[serde(default, deserialize_with = "deserialize_utc_offset")]
    utc_offset: i16,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ApiUsageInterval {
    Hour,
    Day,
}

/// Token usage totals of a group in an interval.
#[derive(Debug, Serialize)]
pub struct ApiUsageTotal {
    /// The start of the interval in Unix milliseconds, absent without an interval.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start: Option<u64>,
    /// The model, null when unknown and absent unless grouped by model.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<ApiUsageModel>,
    /// The role name, absent unless grouped by role.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// The kind of model call, absent unless grouped by kind.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<ApiUsageKind>,
    /// The input tokens, including cache reads and writes.
    pub input: u64,
    /// The output tokens.
    pub output: u64,
    /// The tokens read from cache.
    pub cache_read: u64,
    /// The tokens written to cache.
    pub cache_write: u64,
    /// The number of model responses and compactions.
    pub requests: u64,
}

/// The model of recorded usage, null when unknown.
#[derive(Debug, Serialize)]
#[serde(untagged)]
pub enum ApiUsageModel {
    /// The model that served the call.
    Known(ApiModelProvenance),
    /// A model that could not be determined.
    Unknown,
}

/// The kind of model call.
#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ApiUsageKind {
    /// A model response.
    ModelResponse,
    /// A compaction.
    Compaction,
}

impl FromStr for UsageReadQuery {
    type Err = serde::de::value::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let query = Self::deserialize(MapDeserializer::new(form_urlencoded::parse(
            value.as_bytes(),
        )))?;
        if query.from > query.until {
            return Err(serde::de::Error::custom("from must not be after until"));
        }
        Ok(query)
    }
}

impl From<UsageReadQuery> for UsageQuery {
    fn from(query: UsageReadQuery) -> Self {
        Self {
            from: query.from.into(),
            until: query.until.into(),
            group_by: query.group_by,
            interval: query.interval.map(|interval| match interval {
                ApiUsageInterval::Hour => UsageInterval::Hour,
                ApiUsageInterval::Day => UsageInterval::Day {
                    utc_offset: query.utc_offset,
                },
            }),
        }
    }
}

impl From<UsageTotal> for ApiUsageTotal {
    fn from(total: UsageTotal) -> Self {
        Self {
            start: total.start.map(Into::into),
            model: total.model.map(|model| match model {
                UsageModel::Known(model) => ApiUsageModel::Known(model.into()),
                UsageModel::Unknown => ApiUsageModel::Unknown,
            }),
            role: total.role.map(Into::into),
            kind: total.kind.map(|kind| match kind {
                UsageKind::ModelResponse => ApiUsageKind::ModelResponse,
                UsageKind::Compaction => ApiUsageKind::Compaction,
            }),
            input: total.input,
            output: total.output,
            cache_read: total.cache_read,
            cache_write: total.cache_write,
            requests: total.requests,
        }
    }
}

fn deserialize_usage_dimensions<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeSet<UsageDimension>, D::Error> {
    let mut dimensions = BTreeSet::new();
    for name in String::deserialize(deserializer)?.split(',') {
        let dimension = match name {
            "model" => UsageDimension::Model,
            "role" => UsageDimension::Role,
            "kind" => UsageDimension::Kind,
            _ => {
                return Err(serde::de::Error::custom(
                    "group_by must list model, role or kind",
                ));
            }
        };
        if !dimensions.insert(dimension) {
            return Err(serde::de::Error::custom(
                "group_by must not repeat a dimension",
            ));
        }
    }
    Ok(dimensions)
}

fn deserialize_utc_offset<'de, D: Deserializer<'de>>(deserializer: D) -> Result<i16, D::Error> {
    let offset = deserialize_number::<_, i16>(deserializer)?;
    if !(-1080..=1080).contains(&offset) {
        return Err(serde::de::Error::custom(
            "utc_offset must be within 1080 minutes of UTC",
        ));
    }
    Ok(offset)
}

// === Errors ===

/// An API error response.
#[derive(Debug, Serialize)]
pub struct ErrorResponse<'a> {
    /// The error details.
    pub error: ErrorDetails<'a>,
}

/// The details of an API error.
#[derive(Debug, Serialize)]
pub struct ErrorDetails<'a> {
    /// The error code.
    pub code: &'a str,
    /// The error message.
    pub message: &'a str,
}

// === Impls ===

impl ApiPlugin {
    /// Describes a bundled or installed plugin.
    pub fn new(name: String, entry: PluginEntry) -> Self {
        let (status, error, imports, schema) = match entry.plugin {
            Ok(plugin) => (
                ApiProviderStatus::Loaded,
                None,
                Some(plugin.imports()),
                plugin.schema().cloned(),
            ),
            Err(error) => (ApiProviderStatus::Failed, Some(error), None, None),
        };
        let (source, url, sha256, version) = match entry.source {
            PluginSource::Bundled { url, sha256 } => (ApiPluginSource::Bundled, url, sha256, None),
            PluginSource::Installed(stored) => {
                let (url, sha256) = stored
                    .plugin
                    .map(|plugin| (plugin.url, plugin.sha256))
                    .unzip();
                (
                    ApiPluginSource::Installed,
                    url,
                    sha256,
                    Some(stored.version),
                )
            }
        };
        Self {
            name,
            source,
            status,
            error,
            url,
            sha256,
            version,
            imports,
            schema,
        }
    }
}

impl ApiPluginPreview {
    /// Describes a plugin fetched for a preview.
    pub fn new(preview: PluginPreview) -> Self {
        Self {
            sha256: preview.sha256,
            imports: preview.plugin.imports(),
            schema: preview.plugin.schema().cloned(),
            providers: preview.providers.map(|providers| {
                providers
                    .into_iter()
                    .map(|(name, change)| {
                        let (proposed, error) = match change.proposed {
                            Ok(proposed) => (proposed, None),
                            Err(error) => (None, Some(error)),
                        };
                        ApiProviderChange {
                            name,
                            current: change.current,
                            proposed,
                            error,
                        }
                    })
                    .collect()
            }),
        }
    }
}

impl ApiProvider {
    /// Describes a stored provider, with its config only if its plugin has a schema.
    pub fn new(name: String, entry: ProviderEntry, plugin: Option<&Plugin>) -> Self {
        let (status, error) = match entry.status {
            ProviderStatus::Loaded => (ApiProviderStatus::Loaded, None),
            ProviderStatus::Failed(reason) => (ApiProviderStatus::Failed, Some(reason)),
        };
        let provider = entry.stored.provider;
        let config = plugin
            .and_then(Plugin::schema)
            .zip(provider.as_ref())
            .map(|(schema, provider)| crate::plugins::withhold_secrets(schema, &provider.config));
        let (plugin, capabilities) = provider
            .map(|provider| (provider.plugin, provider.capabilities))
            .unzip();
        Self {
            name,
            plugin,
            status,
            error,
            config,
            capabilities,
            version: entry.stored.version,
        }
    }
}

impl From<&ToolList> for ApiProviderTools {
    fn from(list: &ToolList) -> Self {
        Self {
            tools: list
                .tools()
                .map(|tool| ApiTool {
                    name: tool.name.to_string(),
                    title: tool
                        .extensions
                        .get(roles::TITLE)
                        .and_then(JsonValue::as_str)
                        .map(Into::into),
                    description: tool.description.clone(),
                })
                .collect(),
            toolkits: list
                .toolkits()
                .map(|(name, tools)| ApiToolkit {
                    name: name.into(),
                    tools: tools
                        .iter()
                        .map(|(alias, tool)| (alias.to_string(), tool.name.to_string()))
                        .collect(),
                })
                .collect(),
        }
    }
}

impl TryFrom<Role> for ApiRole {
    type Error = serde_json::Error;

    fn try_from(role: Role) -> Result<Self, Self::Error> {
        let parameters = role
            .parameters
            .iter()
            .map(|(name, parameter)| {
                let schema: Option<serde_json::Value> =
                    extension(&parameter.extensions, roles::SCHEMA)?;
                let default = if schema
                    .as_ref()
                    .is_some_and(|schema| schema.get("writeOnly") == Some(&true.into()))
                {
                    None
                } else {
                    parameter_default(&role, &parameter.target)
                };
                Ok((
                    name.to_string(),
                    ApiRoleParameter {
                        title: extension(&parameter.extensions, roles::TITLE)?,
                        description: extension(&parameter.extensions, roles::DESCRIPTION)?,
                        schema,
                        default,
                    },
                ))
            })
            .collect::<Result<_, Self::Error>>()?;

        Ok(Self {
            name: role.name.to_string(),
            title: extension(&role.extensions, roles::TITLE)?,
            description: extension(&role.extensions, roles::DESCRIPTION)?,
            hidden: extension(&role.extensions, roles::HIDDEN)?.unwrap_or_default(),
            parameters,
        })
    }
}

impl TryFrom<StoredRole> for ApiRoleDefinition {
    type Error = serde_json::Error;

    fn try_from(stored: StoredRole) -> Result<Self, Self::Error> {
        Ok(Self {
            name: stored.role.name.to_string(),
            version: stored.version.into(),
            definition: stored.role.try_into()?,
        })
    }
}

fn extension<T: DeserializeOwned>(
    extensions: &JsonObject,
    key: &str,
) -> Result<Option<T>, serde_json::Error> {
    extensions.get(key).map_or(Ok(None), Option::deserialize)
}

/// Returns the toolkit alias, if any, and the tool alias of a tool key.
pub fn split_tool_key(key: &ToolKey) -> (Option<&str>, &str) {
    match key {
        ToolKey::Tool(tool) => (None, tool.as_ref()),
        ToolKey::Toolkit(toolkit, tool) => (Some(toolkit.as_ref()), tool.as_ref()),
    }
}

fn parameter_default(role: &Role, target: &RoleParameterTarget) -> Option<serde_json::Value> {
    let (config, path) = match target {
        RoleParameterTarget::Model(path) => (&role.model.config, path),
        RoleParameterTarget::Tool(alias, path) => (&role.tools.get(alias)?.tool.config, path),
        RoleParameterTarget::Toolkit(alias, path) => {
            (&role.toolkits.get(alias)?.toolkit.config, path)
        }
        RoleParameterTarget::Extensions(path) => (&role.extensions, path),
    };
    let Some((first, rest)) = path.split_first() else {
        return Some(config.clone().into());
    };
    rest.iter()
        .try_fold(config.get(first)?, |value, key| value.get(key))
        .cloned()
}

impl CreateAgentRequest {
    /// Converts the request to an agent and initial message.
    pub fn into_parts(self) -> (Agent, Option<Message>) {
        let Self {
            id,
            role,
            parameters,
            title,
            message,
        } = self;
        let mut agent = Agent {
            id: id.into(),
            role: Configured {
                name: role.into(),
                config: parameters,
            },
            extensions: JsonObject::new(),
        };
        if let Some(title) = title {
            agent
                .extensions
                .insert(roles::TITLE.into(), String::from(title).into());
        }

        (agent, message.map(Into::into))
    }
}

impl FromStr for EventsQuery {
    type Err = serde::de::value::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::deserialize(MapDeserializer::new(form_urlencoded::parse(
            value.as_bytes(),
        )))
    }
}

impl From<ModelInput> for ApiModelInput {
    fn from(input: ModelInput) -> Self {
        match input {
            ModelInput::User(origin, content) => Self::User {
                origin: origin.into(),
                content: content.into_iter().map(Into::into).collect(),
            },
            ModelInput::Assistant(provenance, output) => Self::Assistant {
                provenance: provenance.into(),
                output: output
                    .into_iter()
                    .filter_map(ApiModelOutput::visible)
                    .collect(),
            },
            ModelInput::ToolCallDetached(result) => Self::ToolCallDetached(result.into()),
            ModelInput::ToolResult(result) => Self::ToolResult(result.into()),
            ModelInput::Compaction(provenance, compaction) => Self::Compaction {
                provenance: provenance.into(),
                compaction: compaction.into(),
            },
            ModelInput::TurnEnd(end) => Self::TurnEnd(end.into()),
        }
    }
}

impl From<ModelResponse> for ApiModelResponse {
    fn from(response: ModelResponse) -> Self {
        let ModelResponse {
            output,
            usage,
            provenance,
            continuation_token,
        } = response;

        Self {
            output: output
                .into_iter()
                .filter_map(ApiModelOutput::visible)
                .collect(),
            usage: usage.into(),
            provenance: provenance.into(),
            continuation_token,
        }
    }
}

impl ApiModelOutput {
    fn visible(output: ModelOutput) -> Option<Self> {
        Some(match output {
            ModelOutput::Text(text) => Self::Text { text },
            ModelOutput::Reasoning(reasoning) => Self::Reasoning(reasoning.into()),
            ModelOutput::ToolCall(call) => Self::ToolCall(call.into()),
            ModelOutput::ProviderToolCall(call) => Self::ProviderToolCall(call.into()),
            ModelOutput::Opaque(_) => return None,
        })
    }
}

impl From<ModelReasoning> for ApiModelReasoning {
    fn from(reasoning: ModelReasoning) -> Self {
        let ModelReasoning {
            content,
            redacted_content,
            attestation,
        } = reasoning;
        Self {
            content,
            redacted_content,
            attestation,
        }
    }
}

impl From<ModelProviderToolCall> for ApiModelProviderToolCall {
    fn from(call: ModelProviderToolCall) -> Self {
        let ModelProviderToolCall {
            call_id,
            name,
            content,
            payload,
        } = call;
        Self {
            call_id: call_id.into(),
            name: name.into(),
            content,
            payload,
        }
    }
}

impl From<ModelCompaction> for ApiModelCompaction {
    fn from(compaction: ModelCompaction) -> Self {
        let ModelCompaction {
            content,
            redacted_content,
            attestation,
        } = compaction;
        Self {
            content,
            redacted_content,
            attestation,
        }
    }
}

impl From<ModelUsage> for ApiModelUsage {
    fn from(usage: ModelUsage) -> Self {
        let ModelUsage {
            input,
            output,
            cache_read,
            cache_write,
            context,
        } = usage;
        Self {
            input,
            output,
            cache_read,
            cache_write,
            context,
        }
    }
}

impl From<ModelProvenance> for ApiModelProvenance {
    fn from(provenance: ModelProvenance) -> Self {
        let ModelProvenance {
            provider_id,
            model_id,
        } = provenance;
        Self {
            provider_id,
            model_id,
        }
    }
}

impl From<ToolCallRecord> for ApiToolCallRecord {
    fn from(record: ToolCallRecord) -> Self {
        match record {
            ToolCallRecord::Pending {
                id,
                tool,
                is_async,
                interrupt_pending,
                subagents,
            } => {
                let (toolkit, tool) = split_tool_key(&tool);
                Self::Pending {
                    id: id.into(),
                    toolkit: toolkit.map(Into::into),
                    tool: tool.into(),
                    is_async,
                    interrupt_pending,
                    subagents,
                }
            }
            ToolCallRecord::Resolved { id, subagents } => Self::Resolved {
                id: id.into(),
                subagents,
            },
        }
    }
}

impl From<ToolCall> for ApiToolCall {
    fn from(call: ToolCall) -> Self {
        let ToolCall {
            id,
            tool,
            is_async,
            input,
        } = call;
        let (toolkit, tool) = split_tool_key(&tool);
        Self {
            id: id.into(),
            toolkit: toolkit.map(Into::into),
            tool: tool.into(),
            is_async,
            input,
        }
    }
}

impl From<ToolResult> for ApiToolResult {
    fn from(result: ToolResult) -> Self {
        let ToolResult { call_id, output } = result;
        Self {
            call_id: call_id.into(),
            output: output.into(),
        }
    }
}

impl From<ToolOutput> for ApiToolOutput {
    fn from(output: ToolOutput) -> Self {
        let ToolOutput {
            content,
            structured_content,
            is_error,
        } = output;

        Self {
            content: content.into_iter().map(Into::into).collect(),
            structured_content,
            is_error,
        }
    }
}

impl From<ContentBlock> for ApiContentBlock {
    fn from(content: ContentBlock) -> Self {
        match content {
            ContentBlock::Text(text) => Self::Text { text },
            ContentBlock::Attachment(a)
                if a.media_type.starts_with("image/") && a.name.is_none() =>
            {
                Self::Image {
                    blob_id: a.blob_id.into(),
                }
            }
            ContentBlock::Attachment(a) => Self::Attachment {
                blob_id: a.blob_id.into(),
                media_type: a.media_type,
                name: a.name,
            },
        }
    }
}

impl From<ApiContentBlock> for ContentBlock {
    fn from(content: ApiContentBlock) -> Self {
        match content {
            ApiContentBlock::Text { text } => Self::Text(text),
            ApiContentBlock::Image { blob_id } => Self::Attachment(fleet_core::Attachment {
                blob_id: blob_id.into(),
                media_type: "image/*".into(),
                name: None,
            }),
            ApiContentBlock::Attachment {
                blob_id,
                media_type,
                name,
            } => Self::Attachment(fleet_core::Attachment {
                blob_id: blob_id.into(),
                media_type,
                name,
            }),
        }
    }
}

impl From<ApiMessage> for Message {
    fn from(message: ApiMessage) -> Self {
        let ApiMessage { id, mode, content } = message;

        Self {
            id: id.into(),
            origin: MessageOrigin::Client,
            mode: mode.into(),
            content: content.into_iter().map(Into::into).collect(),
        }
    }
}

impl From<MessageOrigin> for ApiMessageOrigin {
    fn from(origin: MessageOrigin) -> Self {
        match origin {
            MessageOrigin::Client => Self::Client,
            MessageOrigin::ToolCall(call_id) => Self::ToolCall {
                call_id: call_id.into(),
            },
        }
    }
}

impl From<ApiMessageMode> for MessageMode {
    fn from(mode: ApiMessageMode) -> Self {
        match mode {
            ApiMessageMode::Steer => Self::Steer,
            ApiMessageMode::Queue => Self::Queue,
        }
    }
}

impl From<Compaction> for ApiCompaction {
    fn from(compaction: Compaction) -> Self {
        let Compaction {
            last_event,
            input,
            pending_tool_calls,
            usage,
        } = compaction;

        Self {
            last_event: last_event.into(),
            input: input.into_iter().map(Into::into).collect(),
            pending_tool_calls: pending_tool_calls.into_iter().map(Into::into).collect(),
            usage: usage.into(),
        }
    }
}

impl From<TurnEnd> for ApiTurnEnd {
    fn from(turn_end: TurnEnd) -> Self {
        match turn_end {
            TurnEnd::Completed => Self::Completed,
            TurnEnd::ToolRequested => Self::ToolRequested,
            TurnEnd::Interrupted => Self::Interrupted,
            TurnEnd::Refused(refusal) => Self::Refused {
                message: refusal.message,
                provenance: refusal.provenance.into(),
                usage: refusal.usage.map(Into::into),
            },
        }
    }
}

impl ApiEvent {
    /// Converts an event of a page, with the page's counts for the tool calls it requested.
    pub fn in_page(record: EventRecord, subagents: &BTreeMap<ToolCallId, u64>) -> Self {
        let EventRecord::Settled(Event { cursor, payload }) = record else {
            return record.into();
        };
        let subagents = match &payload {
            EventPayload::ModelResponse(response) => response
                .output
                .iter()
                .filter_map(|output| match output {
                    ModelOutput::ToolCall(call) => subagents
                        .get(&call.id)
                        .map(|&count| (call.id.as_ref().to_owned(), count)),
                    _ => None,
                })
                .collect(),
            _ => BTreeMap::new(),
        };
        Self::Settled {
            cursor: cursor.into(),
            payload: payload.into(),
            subagents,
        }
    }
}

impl From<Event> for ApiEvent {
    fn from(event: Event) -> Self {
        let Event { cursor, payload } = event;
        Self::Settled {
            cursor: cursor.into(),
            payload: payload.into(),
            subagents: BTreeMap::new(),
        }
    }
}

impl From<EventPayload> for ApiEventPayload {
    fn from(payload: EventPayload) -> Self {
        match payload {
            EventPayload::Input(message_id, origin, content) => Self::Input {
                message_id: message_id.into(),
                origin: origin.into(),
                content: content.into_iter().map(Into::into).collect(),
            },
            EventPayload::ModelResponse(response) => Self::ModelResponse(response.into()),
            EventPayload::ToolCallDetached(call_id, output) => {
                Self::ToolCallDetached(ToolResult { call_id, output }.into())
            }
            EventPayload::ToolResult(result) => Self::ToolResult(result.into()),
            EventPayload::Compaction(compaction) => Self::Compaction(compaction.into()),
            EventPayload::TurnEnd(end) => Self::TurnEnd(end.into()),
        }
    }
}

impl From<ApiEventDirection> for EventDirection {
    fn from(direction: ApiEventDirection) -> Self {
        match direction {
            ApiEventDirection::Forward => Self::Forward,
            ApiEventDirection::Backward => Self::Backward,
        }
    }
}

impl FromStr for SinceQuery {
    type Err = serde::de::value::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::deserialize(MapDeserializer::new(form_urlencoded::parse(
            value.as_bytes(),
        )))
    }
}

impl From<EventsQuery> for EventQuery {
    fn from(query: EventsQuery) -> Self {
        Self {
            from: query.from.map(Into::into),
            until: query.until.map(Into::into),
            direction: query.direction.into(),
            limit: query.limit,
            since: query.since.map(Into::into),
        }
    }
}

impl From<AgentUpdates> for ApiAgentUpdates {
    fn from(updates: AgentUpdates) -> Self {
        Self {
            agent: match updates.agent {
                QueryUpdate::Unchanged => None,
                QueryUpdate::Changed(agent) => Some(agent.into()),
            },
            messages: updates.messages.into_iter().map(Into::into).collect(),
            stash: updates.stash.into_iter().map(Into::into).collect(),
            activity: match updates.activity {
                QueryUpdate::Unchanged => None,
                QueryUpdate::Changed(activity) => Some(activity.into()),
            },
            tool_calls: updates.tool_calls.into_iter().map(Into::into).collect(),
            events: updates.events.into_iter().map(Into::into).collect(),
        }
    }
}

impl From<AgentMetadata> for ApiAgent {
    fn from(metadata: AgentMetadata) -> Self {
        let agent = metadata.agent;
        let title = fleet_kit::agent_title(&agent.extensions).map(str::to_owned);
        let pinned = fleet_kit::agent_pinned(&agent.extensions);
        let parent = fleet_kit::AgentParent::get(&agent.extensions)
            .ok()
            .flatten()
            .map(Into::into);
        Self {
            id: agent.id.into(),
            role: agent.role.name.into(),
            parameters: agent.role.config,
            parent,
            title,
            pinned,
            metadata_version: metadata.version.into(),
        }
    }
}

impl From<AgentActivity> for ApiAgentActivity {
    fn from(activity: AgentActivity) -> Self {
        Self {
            turn: match activity.turn {
                TurnStatus::Active => ApiTurnStatus::Active,
                TurnStatus::Idle => ApiTurnStatus::Idle,
            },
            interrupt_pending: activity.interrupt_pending,
            interrupt_includes_async_tool_calls: activity.interrupt_includes_async_tool_calls,
            stalled: activity.stalled.map(Into::into),
            stalled_until: activity.stalled_until.map(Into::into),
            stalled_descendants: activity.stalled_descendants,
        }
    }
}

impl From<StallReason> for ApiStallReason {
    fn from(reason: StallReason) -> Self {
        match reason {
            StallReason::RoleNotFound { role } => Self::RoleNotFound { role: role.into() },
            StallReason::ModelNotFound { role, model } => Self::ModelNotFound {
                role: role.into(),
                model: model.into(),
            },
            StallReason::ToolNotFound { role, alias, tool } => Self::ToolNotFound {
                role: role.into(),
                alias: alias.into(),
                tool: tool.into(),
            },
            StallReason::ToolkitNotFound {
                role,
                alias,
                toolkit,
            } => Self::ToolkitNotFound {
                role: role.into(),
                alias: alias.into(),
                toolkit: toolkit.into(),
            },
            StallReason::InvalidModelParameters { role } => {
                Self::InvalidModelParameters { role: role.into() }
            }
            StallReason::InvalidToolParameters { role } => {
                Self::InvalidToolParameters { role: role.into() }
            }
            StallReason::InvalidToolkitParameters { role } => {
                Self::InvalidToolkitParameters { role: role.into() }
            }
            StallReason::InvalidExtensionParameters { role } => {
                Self::InvalidExtensionParameters { role: role.into() }
            }
            StallReason::ModelError { model } => Self::ModelError {
                model: model.into(),
            },
            StallReason::ToolsError { role } => Self::ToolsError { role: role.into() },
            StallReason::ToolError { tool } => Self::ToolError { tool: tool.into() },
            StallReason::ToolkitError { toolkit } => Self::ToolkitError {
                toolkit: toolkit.into(),
            },
            StallReason::UnknownToolError { tool } => {
                let (toolkit, alias) = split_tool_key(&tool);
                Self::UnknownToolError {
                    toolkit: toolkit.map(Into::into),
                    alias: alias.into(),
                }
            }
        }
    }
}

impl From<Preview> for ApiPreview {
    fn from(preview: Preview) -> Self {
        match preview {
            Preview::Response {
                input_cursor,
                output,
            } => Self::Streaming {
                input_cursor: input_cursor.into(),
                output: output
                    .into_iter()
                    .map(|(index, content)| ApiPreviewBlock {
                        index,
                        content: content.into(),
                    })
                    .collect(),
            },
            Preview::Compaction { input_cursor } => Self::Compacting {
                input_cursor: input_cursor.into(),
            },
        }
    }
}

impl From<Option<Preview>> for ApiPreview {
    fn from(preview: Option<Preview>) -> Self {
        preview.map_or(Self::Idle, Into::into)
    }
}

impl From<PreviewContent> for ApiPreviewContent {
    fn from(content: PreviewContent) -> Self {
        match content {
            PreviewContent::Text(text) => Self::Text { text },
            PreviewContent::Reasoning(text) => Self::Reasoning { text },
            PreviewContent::ToolCall { id, tool, input } => {
                let (toolkit, tool) = split_tool_key(&tool);
                Self::ToolCall {
                    id: id.into(),
                    toolkit: toolkit.map(Into::into),
                    tool: tool.into(),
                    input,
                }
            }
            PreviewContent::ProviderToolCall {
                call_id,
                name,
                content,
            } => Self::ProviderToolCall {
                call_id: call_id.into(),
                name: name.into(),
                content,
            },
        }
    }
}

impl From<MessageRecord> for ApiMessageRecord {
    fn from(record: MessageRecord) -> Self {
        match record {
            MessageRecord::Pending { position, message } => Self::Pending {
                position,
                origin: message.origin.clone().into(),
                message: message.into(),
            },
            MessageRecord::Consumed(id) => Self::Consumed { id: id.into() },
            MessageRecord::Deleted(id) => Self::Deleted { id: id.into() },
        }
    }
}

impl From<StashRecord> for ApiStashRecord {
    fn from(record: StashRecord) -> Self {
        match record {
            StashRecord::Stashed {
                id,
                position,
                content,
            } => Self::Stashed {
                id: id.into(),
                position,
                content: content.into_iter().map(Into::into).collect(),
            },
            StashRecord::Deleted(id) => Self::Deleted { id: id.into() },
        }
    }
}

impl From<Message> for ApiMessage {
    fn from(message: Message) -> Self {
        Self {
            id: message.id.into(),
            mode: match message.mode {
                MessageMode::Steer => ApiMessageMode::Steer,
                MessageMode::Queue => ApiMessageMode::Queue,
            },
            content: message.content.into_iter().map(Into::into).collect(),
        }
    }
}

impl From<EventRecord> for ApiEvent {
    fn from(record: EventRecord) -> Self {
        match record {
            EventRecord::Settled(event) => event.into(),
            EventRecord::Deleted(cursor) => Self::Deleted {
                cursor: cursor.into(),
            },
        }
    }
}

// === Serialization ===

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde passes fields by reference"
)]
const fn is_zero(value: &u64) -> bool {
    *value == 0
}

fn serialize_id<S: Serializer>(id: &u128, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_str(id)
}

#[expect(clippy::ref_option, reason = "serde passes fields by reference")]
fn serialize_optional_id<S: Serializer>(
    id: &Option<u128>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match id {
        Some(id) => serializer.collect_str(id),
        None => serializer.serialize_none(),
    }
}

fn deserialize_id<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u128, D::Error> {
    String::deserialize(deserializer)?
        .parse()
        .map_err(serde::de::Error::custom)
}

fn deserialize_optional_id<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<u128>, D::Error> {
    deserialize_id(deserializer).map(Some)
}

fn deserialize_nullable_id<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<u128>, D::Error> {
    Option::<String>::deserialize(deserializer)?
        .map(|id| id.parse().map_err(serde::de::Error::custom))
        .transpose()
}

fn deserialize_some<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(deserializer).map(Some)
}

fn deserialize_number<'de, D: Deserializer<'de>, T: FromStr<Err: fmt::Display>>(
    deserializer: D,
) -> Result<T, D::Error> {
    String::deserialize(deserializer)?
        .parse()
        .map_err(serde::de::Error::custom)
}

fn deserialize_optional_number<'de, D: Deserializer<'de>, T: FromStr<Err: fmt::Display>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    deserialize_number(deserializer).map(Some)
}

fn deserialize_limit<'de, D: Deserializer<'de>>(deserializer: D) -> Result<NonZeroUsize, D::Error> {
    String::deserialize(deserializer)?
        .parse::<NonZeroUsize>()
        .map_err(serde::de::Error::custom)
}

const fn default_event_limit() -> NonZeroUsize {
    NonZeroUsize::new(100).expect("limit is positive")
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::assert_matches;
    use serde_json::json;

    #[test]
    fn deserialize_create_agent_converts_to_core_types() {
        let request: CreateAgentRequest = serde_json::from_value(json!({
            "id": "340282366920938463463374607431768211455",
            "role": "assistant",
            "parameters": {
                "language": "english",
            },
            "message": {
                "id": "2",
                "mode": "steer",
                "content": [
                    {
                        "type": "text",
                        "text": "Hello",
                    },
                ],
            },
        }))
        .unwrap();

        let (agent, message) = request.into_parts();
        let message = message.unwrap();

        assert_eq!(agent.id, u128::MAX.into());
        assert_eq!(agent.role.name.as_ref(), "assistant");
        assert_eq!(agent.role.config["language"], "english");
        assert!(agent.extensions.is_empty());
        assert_eq!(message.id, 2.into());
        assert_eq!(message.origin, MessageOrigin::Client);
        assert_eq!(message.mode, MessageMode::Steer);
        assert_eq!(message.content, vec![ContentBlock::Text("Hello".into())]);
    }

    #[test]
    fn deserialize_requests_preserves_optional_fields() {
        let request: CreateAgentRequest = serde_json::from_value(json!({
            "id": "1",
            "role": "assistant",
        }))
        .unwrap();
        let interrupt: InterruptAgentRequest = serde_json::from_value(json!({
            "include_async_tool_calls": false,
        }))
        .unwrap();

        assert!(request.parameters.is_empty());
        assert!(request.message.is_none());
        assert!(interrupt.message.is_none());
    }

    #[test]
    fn deserialize_interrupt_rejects_missing_include_async_tool_calls() {
        assert!(serde_json::from_value::<InterruptAgentRequest>(json!({})).is_err());
    }

    #[test]
    fn parse_events_query_applies_defaults() {
        let query = "".parse::<EventsQuery>().unwrap();

        assert_eq!(query.from, None);
        assert_eq!(query.until, None);
        assert_matches!(query.direction, ApiEventDirection::Forward);
        assert_eq!(query.limit.get(), 100);
    }

    #[test]
    fn parse_events_query_decodes_fields() {
        let query =
            "from=340282366920938463463374607431768211455&until=%32&direction=backward&limit=10"
                .parse::<EventsQuery>()
                .unwrap();

        assert_eq!(query.from, Some(u128::MAX));
        assert_eq!(query.until, Some(2));
        assert_matches!(query.direction, ApiEventDirection::Backward);
        assert_eq!(query.limit.get(), 10);
    }

    #[test]
    fn parse_events_query_rejects_invalid_fields() {
        for query in [
            "from=1&from=2",
            "direction=forward&direction=backward",
            "unknown=1",
            "from=invalid",
            "until=",
            "direction=invalid",
            "limit=0",
        ] {
            assert!(query.parse::<EventsQuery>().is_err(), "{query}");
        }
    }

    #[test]
    fn parse_usage_query_decodes_fields() {
        let query = "from=1&until=2&group_by=role%2Cmodel&interval=day&utc_offset=-300"
            .parse::<UsageReadQuery>()
            .unwrap();

        assert_eq!(
            UsageQuery::from(query),
            UsageQuery {
                from: 1.into(),
                until: 2.into(),
                group_by: BTreeSet::from([UsageDimension::Model, UsageDimension::Role]),
                interval: Some(UsageInterval::Day { utc_offset: -300 }),
            }
        );
    }

    #[test]
    fn parse_usage_query_rejects_invalid_fields() {
        for query in [
            "until=1",
            "from=1",
            "from=2&until=1",
            "from=-1&until=1",
            "from=0&until=1&group_by=",
            "from=0&until=1&group_by=agent",
            "from=0&until=1&group_by=role,role",
            "from=0&until=1&interval=week",
            "from=0&until=1&utc_offset=1081",
            "from=0&until=1&utc_offset=1.5",
            "from=0&until=1&unknown=1",
        ] {
            assert!(query.parse::<UsageReadQuery>().is_err(), "{query}");
        }
    }

    #[test]
    fn serialize_event_preserves_model_response_fields() {
        let event = Event {
            cursor: u128::MAX.into(),
            payload: EventPayload::ModelResponse(ModelResponse {
                output: vec![
                    ModelOutput::Text("Hello".into()),
                    ModelOutput::Opaque("private".into()),
                    ModelOutput::Reasoning(ModelReasoning {
                        content: None,
                        redacted_content: Some("opaque reasoning".into()),
                        attestation: Some("signature".into()),
                    }),
                    ModelOutput::ToolCall(ToolCall {
                        id: "call-1".into(),
                        tool: ToolKey::Tool("shell".into()),
                        is_async: true,
                        input: serde_json::from_value(json!({
                            "command": "pwd",
                        }))
                        .unwrap(),
                    }),
                    ModelOutput::ProviderToolCall(ModelProviderToolCall {
                        call_id: "search-1".into(),
                        name: "search".into(),
                        content: Some("Found results".into()),
                        payload: "opaque call".into(),
                    }),
                ],
                usage: ModelUsage {
                    input: 100,
                    output: 20,
                    cache_read: 80,
                    cache_write: 0,
                    context: 105,
                },
                provenance: ModelProvenance {
                    provider_id: "provider".into(),
                    model_id: "model".into(),
                },
                continuation_token: Some("continuation".into()),
            }),
        };

        let value = serde_json::to_value(ApiEvent::from(event)).unwrap();

        assert_eq!(
            value,
            json!({
                "cursor": "340282366920938463463374607431768211455",
                "status": "settled",
                "payload": {
                    "type": "model_response",
                    "output": [
                        {
                            "type": "text",
                            "text": "Hello",
                        },
                        {
                            "type": "reasoning",
                            "content": null,
                            "redacted_content": "opaque reasoning",
                            "attestation": "signature",
                        },
                        {
                            "type": "tool_call",
                            "id": "call-1",
                            "tool": "shell",
                            "is_async": true,
                            "input": {
                                "command": "pwd",
                            },
                        },
                        {
                            "type": "provider_tool_call",
                            "call_id": "search-1",
                            "name": "search",
                            "content": "Found results",
                            "payload": "opaque call",
                        },
                    ],
                    "usage": {
                        "input": 100,
                        "output": 20,
                        "cache_read": 80,
                        "cache_write": 0,
                        "context": 105,
                    },
                    "provenance": {
                        "provider_id": "provider",
                        "model_id": "model",
                    },
                    "continuation_token": "continuation",
                },
            })
        );
    }

    #[test]
    fn serialize_input_reports_its_origin() {
        let input = |origin| {
            serde_json::to_value(ApiEventPayload::from(EventPayload::Input(
                1.into(),
                origin,
                vec![ContentBlock::Text("Hello".into())],
            )))
            .unwrap()
        };

        assert_eq!(
            input(MessageOrigin::Client),
            json!({
                "type": "input",
                "message_id": "1",
                "origin": {
                    "type": "client",
                },
                "content": [
                    {
                        "type": "text",
                        "text": "Hello",
                    },
                ],
            })
        );
        assert_eq!(
            input(MessageOrigin::ToolCall("call_1".into()))["origin"],
            json!({
                "type": "tool_call",
                "call_id": "call_1",
            })
        );
    }

    #[test]
    fn serialize_user_model_input_reports_its_origin() {
        let input = |origin| {
            serde_json::to_value(ApiModelInput::from(ModelInput::User(
                origin,
                vec![ContentBlock::Text("Hello".into())],
            )))
            .unwrap()
        };

        assert_eq!(
            input(MessageOrigin::Client),
            json!({
                "type": "user",
                "origin": {
                    "type": "client",
                },
                "content": [
                    {
                        "type": "text",
                        "text": "Hello",
                    },
                ],
            })
        );
        assert_eq!(
            input(MessageOrigin::ToolCall("call_1".into()))["origin"],
            json!({
                "type": "tool_call",
                "call_id": "call_1",
            })
        );
    }

    #[test]
    fn serialize_tool_calls_name_a_toolkit_only_for_toolkit_tools() {
        let call = |tool| {
            serde_json::to_value(ApiToolCall::from(ToolCall {
                id: "call".into(),
                tool,
                is_async: false,
                input: JsonObject::new(),
            }))
            .unwrap()
        };
        let reason = |tool| {
            serde_json::to_value(ApiStallReason::from(StallReason::UnknownToolError { tool }))
                .unwrap()
        };
        let toolkit_tool = || ToolKey::Toolkit("linear".into(), "create_issue".into());

        assert_eq!(
            call(ToolKey::Tool("read".into())),
            json!({
                "id": "call",
                "tool": "read",
                "is_async": false,
                "input": {},
            })
        );
        assert_eq!(
            call(toolkit_tool()),
            json!({
                "id": "call",
                "toolkit": "linear",
                "tool": "create_issue",
                "is_async": false,
                "input": {},
            })
        );
        assert_eq!(
            reason(ToolKey::Tool("read".into())),
            json!({
                "kind": "unknown_tool_error",
                "alias": "read",
            })
        );
        assert_eq!(
            reason(toolkit_tool()),
            json!({
                "kind": "unknown_tool_error",
                "toolkit": "linear",
                "alias": "create_issue",
            })
        );
    }

    #[test]
    fn serialize_tool_output_omits_only_absent_structured_content() {
        let output = |structured_content| {
            serde_json::to_value(ApiToolOutput::from(ToolOutput {
                content: vec![],
                structured_content,
                is_error: false,
            }))
            .unwrap()
        };

        for value in [
            json!({
                "ok": true,
            }),
            json!(["a", "b"]),
            json!("done"),
            json!(1.5),
            json!(false),
            JsonValue::Null,
        ] {
            assert_eq!(
                output(Some(value.clone())),
                json!({
                    "content": [],
                    "structured_content": value,
                    "is_error": false,
                })
            );
        }
        assert_eq!(
            output(None),
            json!({
                "content": [],
                "is_error": false,
            })
        );
    }

    #[test]
    fn serialize_event_preserves_compaction_inputs_and_pending_tools() {
        let provenance = ModelProvenance {
            provider_id: "provider".into(),
            model_id: "model".into(),
        };
        let result = ToolResult {
            call_id: "call-1".into(),
            output: ToolOutput {
                content: vec![ContentBlock::Text("result".into())],
                structured_content: Some(json!({
                    "success": false,
                })),
                is_error: true,
            },
        };
        let event = Event {
            cursor: 20.into(),
            payload: EventPayload::Compaction(Compaction {
                last_event: 19.into(),
                input: vec![
                    ModelInput::User(
                        MessageOrigin::Client,
                        vec![ContentBlock::Text("request".into())],
                    ),
                    ModelInput::Assistant(
                        provenance.clone(),
                        vec![ModelOutput::Text("response".into())],
                    ),
                    ModelInput::ToolResult(result.clone()),
                    ModelInput::Compaction(
                        provenance,
                        ModelCompaction {
                            content: Some("summary".into()),
                            redacted_content: Some("opaque context".into()),
                            attestation: Some("signature".into()),
                        },
                    ),
                ],
                pending_tool_calls: vec![ToolCall {
                    id: "call-2".into(),
                    tool: ToolKey::Tool("shell".into()),
                    is_async: true,
                    input: JsonObject::new(),
                }],
                usage: ModelUsage {
                    input: 100,
                    output: 20,
                    cache_read: 0,
                    cache_write: 0,
                    context: 120,
                },
            }),
        };

        let value = serde_json::to_value(ApiEvent::from(event)).unwrap();
        let payload = &value["payload"];

        assert_eq!(payload["type"], "compaction");
        assert_eq!(payload["last_event"], "19");
        assert_eq!(payload["input"][0]["content"][0]["text"], "request");
        assert_eq!(payload["input"][1]["output"][0]["text"], "response");
        assert_eq!(payload["input"][1]["provenance"]["model_id"], "model");
        assert_eq!(
            payload["input"][2]["output"]["structured_content"]["success"],
            false
        );
        assert_eq!(payload["input"][2]["output"]["is_error"], true);
        assert_eq!(payload["input"][3]["content"], "summary");
        assert_eq!(payload["input"][3]["redacted_content"], "opaque context");
        assert_eq!(payload["input"][3]["attestation"], "signature");
        assert_eq!(payload["pending_tool_calls"][0]["id"], "call-2");
        assert_eq!(payload["pending_tool_calls"][0]["is_async"], true);
        assert_eq!(payload["usage"]["input"], 100);

        let event = Event {
            cursor: 21.into(),
            payload: EventPayload::ToolResult(result),
        };
        let value = serde_json::to_value(ApiEvent::from(event)).unwrap();
        assert_eq!(value["payload"], payload["input"][2]);

        for (turn_end, name) in [
            (TurnEnd::Completed, "completed"),
            (TurnEnd::ToolRequested, "tool_requested"),
            (TurnEnd::Interrupted, "interrupted"),
        ] {
            let event = Event {
                cursor: 22.into(),
                payload: EventPayload::TurnEnd(turn_end.clone()),
            };
            let value = serde_json::to_value(ApiEvent::from(event)).unwrap();

            let input =
                serde_json::to_value(ApiModelInput::from(ModelInput::TurnEnd(turn_end))).unwrap();
            assert_eq!(input, value["payload"]);
            assert_eq!(
                value["payload"],
                json!({
                    "type": "turn_end",
                    "reason": name,
                })
            );
        }
    }
}
