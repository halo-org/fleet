use fleet_core::{JsonObject, ModelUsage, ModelsErrorKind, Recovery, Timestamp};
use http::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub effort: Option<String>,
    pub speed: Option<String>,
    pub tools: Option<Vec<ProviderTool>>,
}

#[derive(Serialize)]
pub struct Request {
    pub model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_cache_key: Option<String>,
    pub input: Vec<Value>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<Tool>,
    pub reasoning: Reasoning,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_tier: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_response_id: Option<String>,
    pub store: bool,
    pub stream: bool,
    pub include: [&'static str; 1],
}

#[derive(Serialize)]
#[serde(untagged)]
pub enum Reasoning {
    Fixed {
        #[serde(skip_serializing_if = "Option::is_none")]
        effort: Option<String>,
        summary: &'static str,
    },
    Persistent {
        experimental: Value,
        summary: &'static str,
    },
}

impl Reasoning {
    pub fn new(effort: Option<String>) -> Self {
        if effort.as_deref() == Some("persistent") {
            Self::Persistent {
                experimental: serde_json::json!({ "persistent": { "deadline": "24h" } }),
                summary: "auto",
            }
        } else {
            Self::Fixed {
                effort,
                summary: "auto",
            }
        }
    }

    pub const fn is_persistent(&self) -> bool {
        matches!(self, Self::Persistent { .. })
    }
}

#[derive(Serialize)]
#[serde(untagged)]
pub enum Tool {
    Function(FunctionTool),
    Provider(ProviderTool),
    Clock {
        r#type: &'static str,
    },
    VideoRead {
        r#type: &'static str,
        execution: &'static str,
    },
}

#[derive(Serialize)]
pub struct FunctionTool {
    pub r#type: &'static str,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub parameters: Value,
    pub strict: bool,
    #[serde(skip_serializing_if = "core::ops::Not::not")]
    pub r#async: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ProviderTool {
    WebSearch {
        #[serde(flatten)]
        config: JsonObject,
    },
}

#[derive(Serialize)]
pub struct CompactRequest<'a> {
    pub model: &'a str,
    pub input: &'a [Value],
    #[serde(skip_serializing_if = "<[Tool]>::is_empty")]
    pub tools: &'a [Tool],
    pub reasoning: &'a Reasoning,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_tier: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instructions: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_response_id: Option<&'a str>,
}

#[derive(Deserialize)]
pub struct CompactResponse {
    pub output: Vec<Value>,
    pub usage: Usage,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Compaction {
    pub version: u32,
    #[serde(default, skip_serializing_if = "core::ops::Not::not")]
    pub persistent: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retained_prompt: Option<String>,
    pub output: Vec<Value>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Output {
    Message {
        #[serde(default)]
        phase: Option<Phase>,
        content: Vec<Content>,
    },
    Reasoning {
        id: String,
        #[serde(default)]
        summary: Vec<Summary>,
        encrypted_content: Option<String>,
    },
    FunctionCall {
        call_id: String,
        name: String,
        arguments: String,
        status: Option<String>,
    },
    #[serde(rename = "video_read_call", alias = "video_metadata_call")]
    Video {
        id: String,
    },
    ClockCall {
        id: String,
        call_id: String,
    },
    #[serde(
        rename = "reasoning_deadline",
        alias = "current_time_reminder",
        alias = "clock_call_output"
    )]
    Timing {
        id: String,
    },
    WebSearchCall {
        id: String,
        status: String,
        action: Option<Value>,
    },
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Commentary,
    FinalAnswer,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Content {
    OutputText { text: String },
    Refusal { refusal: String },
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Summary {
    SummaryText { text: String },
}

#[derive(Deserialize)]
#[serde(tag = "type")]
pub enum Event {
    #[serde(rename = "response.output_item.added")]
    OutputAdded { output_index: u32, item: Value },
    #[serde(
        rename = "response.output_text.delta",
        alias = "response.refusal.delta"
    )]
    TextDelta { output_index: u32, delta: String },
    #[serde(rename = "response.reasoning_summary_text.delta")]
    ReasoningDelta { output_index: u32, delta: String },
    #[serde(rename = "response.function_call_arguments.delta")]
    ToolInputDelta { output_index: u32, delta: String },
    #[serde(rename = "response.output_item.done")]
    OutputDone { output_index: u32, item: Value },
    #[serde(rename = "response.completed")]
    Completed { response: Response },
    #[serde(rename = "response.incomplete")]
    Incomplete { response: Response },
    #[serde(rename = "response.failed")]
    Failed { response: Response },
    #[serde(rename = "error")]
    Error {
        #[serde(flatten)]
        detail: ApiError,
        error: Option<ApiError>,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Deserialize)]
pub struct Response {
    pub id: Option<String>,
    pub usage: Option<Usage>,
    pub error: Option<ApiError>,
    pub incomplete_details: Option<IncompleteDetails>,
}

#[derive(Deserialize)]
pub struct IncompleteDetails {
    pub reason: String,
}

#[derive(Default, Deserialize)]
pub struct ApiError {
    pub r#type: Option<Value>,
    pub code: Option<String>,
    pub message: Option<String>,
    pub param: Option<String>,
    pub resets_at: Option<Value>,
}

impl ApiError {
    pub fn kind(&self, has_continuation: bool, has_compaction: bool) -> ModelsErrorKind {
        match self.code.as_deref() {
            Some("context_length_exceeded" | "context_window_exceeded") => {
                ModelsErrorKind::ContextTooLong
            }
            Some("previous_response_not_found" | "response_not_found") if has_continuation => {
                ModelsErrorKind::InvalidContinuation
            }
            Some("invalid_encrypted_content" | "invalid_compaction") if has_compaction => {
                ModelsErrorKind::InvalidCompaction
            }
            None | Some("validation_error")
                if has_continuation
                    && self.message.as_deref().is_some_and(|message| {
                        message.starts_with("No tool call found for function call output")
                    }) =>
            {
                ModelsErrorKind::InvalidContinuation
            }
            _ if has_continuation && self.param.as_deref() == Some("previous_response_id") => {
                ModelsErrorKind::InvalidContinuation
            }
            _ => ModelsErrorKind::Other,
        }
    }

    pub fn subscription_recovery(&self, recovery: Recovery) -> Recovery {
        match self.code.as_deref() {
            Some("subscription_sharing_usage_limit_exceeded") if recovery == Recovery::Unknown => {
                Recovery::Never
            }
            Some(
                "subscription_sharing_user_not_eligible"
                | "subscription_sharing_unsupported_capability"
                | "subscription_sharing_route_not_supported"
                | "chatpass_v2_scope_not_authorized"
                | "chatpass_v2_invalid_authorization_context",
            ) => Recovery::Never,
            _ => recovery,
        }
    }

    /// Returns how retrying relates to a provider limit.
    ///
    /// `status` is `None` for errors in a response stream, and `limit_reached` is the
    /// `x-codex-rate-limit-reached-type` header. Errors without a specific recovery
    /// return `None`.
    pub fn recovery(
        &self,
        status: Option<StatusCode>,
        limit_reached: Option<&str>,
        now: Option<Timestamp>,
    ) -> Option<Recovery> {
        let r#type = self.r#type.as_ref().and_then(Value::as_str);
        let named = |name| self.code.as_deref() == Some(name) || r#type == Some(name);
        if [
            "reasoning_deadline_exceeded",
            "insufficient_quota",
            "credit_balance_exhausted",
            "billing_hard_limit_reached",
            "organization_spend_limit_exceeded",
            "project_spend_limit_exceeded",
            "api_key_spend_limit_exceeded",
            "organization_usage_limit_exceeded",
            "usage_not_included",
        ]
        .into_iter()
        .any(named)
        {
            return Some(Recovery::Never);
        }
        if r#type != Some("usage_limit_reached")
            || status.is_some_and(|status| status != StatusCode::TOO_MANY_REQUESTS)
        {
            return None;
        }
        if matches!(
            limit_reached.map(str::trim),
            Some(
                "workspace_owner_credits_depleted"
                    | "workspace_member_credits_depleted"
                    | "workspace_owner_usage_limit_reached"
                    | "workspace_member_usage_limit_reached"
            )
        ) {
            return Some(Recovery::Never);
        }
        let now = u64::from(now?);
        let resets_at = self.resets_at.as_ref()?.as_u64()?.checked_mul(1_000)?;
        (resets_at > now).then_some(Recovery::At(resets_at.into()))
    }
}

#[derive(Deserialize)]
pub struct Usage {
    pub input_tokens: u32,
    pub output_tokens: u32,
    #[serde(default)]
    pub input_tokens_details: InputTokensDetails,
}

#[derive(Default, Deserialize)]
pub struct InputTokensDetails {
    #[serde(default)]
    pub cached_tokens: u32,
    #[serde(default)]
    pub cache_write_tokens: u32,
}

impl From<Usage> for ModelUsage {
    fn from(usage: Usage) -> Self {
        Self {
            input: usage.input_tokens,
            output: usage.output_tokens,
            cache_read: usage.input_tokens_details.cached_tokens,
            cache_write: usage.input_tokens_details.cache_write_tokens,
            context: usage.input_tokens.saturating_add(usage.output_tokens),
        }
    }
}
