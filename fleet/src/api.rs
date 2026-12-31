use crate::api_types::{
    AgentsReadQuery, AgentsSubscriptionQuery, ApiAgentsPage, ApiMessageIndex, ApiStashRecord,
    ApiUsageTotal, EditMessageRequest, MessageIndexReadQuery, MoveMessageRequest,
    PluginPreviewRequest, PluginRequest, ProviderPreviewRequest, ResumeAgentRequest,
    SaveStashRequest, SendStashedRequest, SetInboxRequest, SetPinnedRequest, SetTitleRequest,
    StashPendingRequest, UsageReadQuery,
};
use crate::conventions::Name;
use crate::roles::RoleRequest;
use crate::{
    ApiAgent, ApiAgentActivity, ApiEvent, ApiMessage, ApiMessageRecord, ApiRole, ApiRoleDefinition,
    ApiToolCallRecord, CreateAgentRequest, ErrorChain, ErrorDetails, ErrorResponse, EventsQuery,
    Fleet, FleetError, InterruptAgentRequest, InterruptToolCallsRequest, ProviderConfig,
    ProvidersError, SinceQuery,
};
use core::{convert::Infallible, error::Error, fmt, str::FromStr};
use fleet_core::{AgentId, ClientStoreErrorKind, Error as _, MessageId};
use fleet_kit::RoleVersion;
use fleet_kit::{QueriesErrorKind, QueryUpdate};
use fleet_store::{MessageScope, StashChange};
use futures_util::Stream;
use http_body_util::{
    BodyExt as _, Full, LengthLimitError, Limited, StreamBody, combinators::UnsyncBoxBody,
};
use hyper::{
    HeaderMap, Method, Request, Response, StatusCode,
    body::{Body, Bytes, Frame},
    header::{self, HeaderValue},
};
use serde::{Serialize, de::DeserializeOwned};

const MAX_BODY_BYTES: usize = 1_048_576;

pub type ResponseBody = UnsyncBoxBody<Bytes, Box<dyn Error + Send + Sync>>;

// === Routing ===

/// Handles an API request.
pub async fn handle<B>(
    fleet: Fleet,
    request: Request<B>,
) -> Result<Response<ResponseBody>, Infallible>
where
    B: Body<Data = Bytes>,
    B::Error: Into<Box<dyn Error + Send + Sync>>,
{
    let response = match route(&fleet, request).await {
        Ok(response) => response,
        Err(error) => error.into_response(),
    };

    Ok(response)
}

#[expect(
    clippy::too_many_lines,
    clippy::cognitive_complexity,
    reason = "routes each API request in one place"
)]
async fn route<B>(fleet: &Fleet, request: Request<B>) -> Result<Response<ResponseBody>, ApiError>
where
    B: Body<Data = Bytes>,
    B::Error: Into<Box<dyn Error + Send + Sync>>,
{
    let (parts, body) = request.into_parts();
    let segments: Vec<_> = parts.uri.path().split('/').collect();

    if matches!(segments.get(1), Some(&"uploads" | &"blobs")) {
        return crate::blob_api::route(fleet, &parts, &segments, body).await;
    }

    if segments.get(1) == Some(&"connections") {
        return crate::authentication_api::route(fleet, &parts, &segments, body).await;
    }

    if segments.get(1) == Some(&"notifications") {
        return crate::notification_api::route(fleet, &parts, &segments, body).await;
    }

    if segments.get(1) == Some(&"skills") {
        return crate::skill_api::route(fleet, &parts, &segments, body).await;
    }

    match (&parts.method, segments.as_slice()) {
        (&Method::GET, ["", "plugins"]) => Ok(plugins(fleet)),
        (&Method::PUT, ["", "plugins", name]) => {
            put_plugin(fleet, parse_name(name, "plugin")?, &parts.headers, body).await
        }
        (&Method::DELETE, ["", "plugins", name]) => {
            delete_plugin(fleet, name, &parts.headers).await
        }
        (&Method::POST, ["", "plugin-previews"]) => {
            preview_plugin(fleet, &parts.headers, body).await
        }
        (&Method::POST, ["", "provider-previews"]) => {
            preview_provider(fleet, &parts.headers, body).await
        }
        (&Method::GET, ["", "workspaces"]) => workspaces(fleet).await,
        (&Method::GET, ["", "providers"]) => Ok(providers(fleet)),
        (&Method::PUT, ["", "providers", name]) => {
            put_provider(fleet, parse_name(name, "provider")?, &parts.headers, body).await
        }
        (&Method::DELETE, ["", "providers", name]) => {
            delete_provider(fleet, name, &parts.headers, parts.uri.query()).await
        }
        (&Method::GET, ["", "providers", name, "tools"]) => provider_tools(fleet, name).await,
        (_, ["", "plugins" | "providers", _]) => Err(ApiError::MethodNotAllowed("PUT, DELETE")),
        (&Method::GET, ["", "roles"]) => roles(fleet).await,
        (&Method::GET, ["", "roles", name]) => role(fleet, name).await,
        (&Method::PUT, ["", "roles", name]) => {
            put_role(fleet, parse_name(name, "role")?, &parts.headers, body).await
        }
        (&Method::DELETE, ["", "roles", name]) => delete_role(fleet, name, &parts.headers).await,
        (_, ["", "roles", _]) => Err(ApiError::MethodNotAllowed("GET, PUT, DELETE")),
        (&Method::GET, ["", "usage"]) => usage(fleet, parse_query(parts.uri.query())?).await,
        (&Method::POST, ["", "agents"]) => create_agent(fleet, &parts.headers, body).await,
        (&Method::GET, ["", "agents"]) => {
            let query: AgentsReadQuery = parse_query(parts.uri.query())?;
            let query = query
                .try_into()
                .map_err(|error: &str| ApiError::BadRequest(error.into()))?;
            let page = fleet.agents(query).await.map_err(ApiError::Fleet)?;
            Ok(read_response(
                page.revision,
                json_response(StatusCode::OK, &ApiAgentsPage::from(page)),
            ))
        }
        (&Method::GET, ["", "agents", "subscription"]) => {
            let query: AgentsSubscriptionQuery = parse_query(parts.uri.query())?;
            let scope = query
                .try_into()
                .map_err(|error: &str| ApiError::BadRequest(error.into()))?;
            agents_subscription(fleet, scope, &parts.headers).await
        }
        (_, ["", "agents", "subscription"]) => Err(ApiError::MethodNotAllowed("GET")),
        (&Method::PUT, ["", "agents", agent_id, "title"]) => {
            set_title(fleet, parse_id(agent_id)?, &parts.headers, body).await
        }
        (&Method::PUT, ["", "agents", agent_id, "pinned"]) => {
            set_pinned(fleet, parse_id(agent_id)?, &parts.headers, body).await
        }
        (&Method::PUT, ["", "agents", agent_id, "inbox"]) => {
            set_inbox(fleet, parse_id(agent_id)?, &parts.headers, body).await
        }
        (&Method::POST, ["", "agents", agent_id, "messages"]) => {
            send_message(fleet, parse_id(agent_id)?, &parts.headers, body).await
        }
        (&Method::PUT, ["", "agents", agent_id, "messages", message_id, "content"]) => {
            let message_id = parse_id(message_id)?;
            edit_message(fleet, parse_id(agent_id)?, message_id, &parts.headers, body).await
        }
        (&Method::DELETE, ["", "agents", agent_id, "messages", message_id]) => {
            let message_id = parse_id(message_id)?;
            withdraw_message(fleet, parse_id(agent_id)?, message_id, &parts.headers).await
        }
        (&Method::POST, ["", "agents", agent_id, "messages", message_id, "moves"]) => {
            let message_id = parse_id(message_id)?;
            move_message(fleet, parse_id(agent_id)?, message_id, &parts.headers, body).await
        }
        (&Method::POST, ["", "agents", agent, "stash"]) => {
            let key = idempotency_key(&parts.headers)?;
            let request: SaveStashRequest = read_json(&parts.headers, body).await?;
            let change = StashChange::Save(
                request.id.into(),
                request.content.into_iter().map(Into::into).collect(),
            );
            change_stash(fleet, parse_id(agent)?, key, change).await
        }
        (&Method::PUT, ["", "agents", agent, "stash", id, "content"]) => {
            let key = idempotency_key(&parts.headers)?;
            let request: EditMessageRequest = read_json(&parts.headers, body).await?;
            let change = StashChange::Edit(
                parse_id(id)?,
                request.content.into_iter().map(Into::into).collect(),
            );
            change_stash(fleet, parse_id(agent)?, key, change).await
        }
        (&Method::DELETE, ["", "agents", agent, "stash", id]) => {
            let key = idempotency_key(&parts.headers)?;
            change_stash(
                fleet,
                parse_id(agent)?,
                key,
                StashChange::Delete(parse_id(id)?),
            )
            .await
        }
        (&Method::POST, ["", "agents", agent, "stash", id, "send"]) => {
            let key = idempotency_key(&parts.headers)?;
            let request: SendStashedRequest = read_json(&parts.headers, body).await?;
            let change = StashChange::Send {
                source: parse_id(id)?,
                destination: request.id.into(),
                mode: request.mode.into(),
            };
            change_stash(fleet, parse_id(agent)?, key, change).await
        }
        (&Method::POST, ["", "agents", agent, "messages", id, "stash"]) => {
            let key = idempotency_key(&parts.headers)?;
            let request: StashPendingRequest = read_json(&parts.headers, body).await?;
            let change = StashChange::FromQueue {
                source: parse_id(id)?,
                destination: request.id.into(),
            };
            change_stash(fleet, parse_id(agent)?, key, change).await
        }
        (&Method::POST, ["", "agents", agent_id, "interrupts"]) => {
            interrupt_agent(fleet, parse_id(agent_id)?, &parts.headers, body).await
        }
        (&Method::POST, ["", "agents", agent_id, "tool-calls", "interrupts"]) => {
            interrupt_tool_calls(fleet, parse_id(agent_id)?, &parts.headers, body).await
        }
        (&Method::POST, ["", "agents", agent_id, "resumes"]) => {
            resume_agent(fleet, parse_id(agent_id)?, &parts.headers, body).await
        }
        (&Method::GET, ["", "agents", agent_id]) => {
            agent(fleet, parse_id(agent_id)?, parse_query(parts.uri.query())?).await
        }
        (&Method::DELETE, ["", "agents", agent_id]) => {
            fleet
                .delete_agent(parse_id(agent_id)?)
                .await
                .map_err(ApiError::Fleet)?;
            Ok(empty_response(StatusCode::NO_CONTENT))
        }
        (&Method::GET, ["", "agents", agent_id, "messages"]) => {
            messages(fleet, parse_id(agent_id)?, parse_query(parts.uri.query())?).await
        }
        (&Method::GET, ["", "agents", agent_id, "stash"]) => {
            stash(fleet, parse_id(agent_id)?, parse_query(parts.uri.query())?).await
        }
        (&Method::GET, ["", "agents", agent_id, "activity"]) => {
            activity(fleet, parse_id(agent_id)?, parse_query(parts.uri.query())?).await
        }
        (&Method::GET, ["", "agents", agent_id, "tool-calls"]) => {
            tool_calls(fleet, parse_id(agent_id)?, parse_query(parts.uri.query())?).await
        }
        (&Method::GET, ["", "agents", agent_id, "preview", "subscription"]) => {
            if parts.uri.query().is_some_and(|query| !query.is_empty()) {
                return Err(ApiError::BadRequest(
                    "Subscription does not accept query parameters".into(),
                ));
            }
            preview_subscription(fleet, parse_id(agent_id)?, &parts.headers).await
        }
        (&Method::GET, ["", "agents", agent_id, "subscription"]) => {
            if parts.uri.query().is_some_and(|query| !query.is_empty()) {
                return Err(ApiError::BadRequest(
                    "Subscription does not accept query parameters".into(),
                ));
            }
            subscription(fleet, parse_id(agent_id)?, &parts.headers).await
        }
        (&Method::GET, ["", "agents", agent_id, "message-index"]) => {
            message_index(fleet, parse_id(agent_id)?, parse_query(parts.uri.query())?).await
        }
        (&Method::GET, ["", "agents", agent_id, "events"]) => {
            events(fleet, parse_id(agent_id)?, parse_query(parts.uri.query())?).await
        }
        (_, ["", "agents"] | ["", "agents", _, "messages" | "stash"]) => {
            Err(ApiError::MethodNotAllowed("GET, POST"))
        }
        (
            _,
            ["", "plugin-previews" | "provider-previews"]
            | ["", "agents", _, "interrupts" | "resumes"]
            | ["", "agents", _, "tool-calls", "interrupts"]
            | ["", "agents", _, "messages", _, "moves" | "stash"]
            | ["", "agents", _, "stash", _, "send"],
        ) => Err(ApiError::MethodNotAllowed("POST")),
        (_, ["", "agents", _, "messages" | "stash", _]) => {
            Err(ApiError::MethodNotAllowed("DELETE"))
        }
        (
            _,
            ["", "agents", _, "title" | "pinned" | "inbox"]
            | ["", "agents", _, "messages" | "stash", _, "content"],
        ) => Err(ApiError::MethodNotAllowed("PUT")),
        (_, ["", "agents", _]) => Err(ApiError::MethodNotAllowed("GET, DELETE")),
        (
            _,
            [
                "",
                "plugins" | "providers" | "workspaces" | "roles" | "usage",
            ]
            | ["", "providers", _, "tools"]
            | [
                "",
                "agents",
                _,
                "events" | "message-index" | "activity" | "tool-calls" | "subscription",
            ]
            | ["", "agents", _, "preview", "subscription"],
        ) => Err(ApiError::MethodNotAllowed("GET")),
        _ => Err(ApiError::NotFound),
    }
}

// === Handlers ===

fn plugins(fleet: &Fleet) -> Response<ResponseBody> {
    let plugins = fleet
        .providers()
        .map(crate::registry::plugins)
        .unwrap_or_default();
    let mut response = json_response(StatusCode::OK, &plugins);
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

async fn preview_plugin<B>(
    fleet: &Fleet,
    headers: &HeaderMap,
    body: B,
) -> Result<Response<ResponseBody>, ApiError>
where
    B: Body<Data = Bytes>,
    B::Error: Into<Box<dyn Error + Send + Sync>>,
{
    let providers = fleet.providers().ok_or(ApiError::NotFound)?;
    let request: PluginPreviewRequest = read_json(headers, body).await?;
    let preview = crate::registry::preview_plugin(providers, request).await?;
    Ok(json_response(StatusCode::OK, &preview))
}

async fn put_plugin<B>(
    fleet: &Fleet,
    name: Name,
    headers: &HeaderMap,
    body: B,
) -> Result<Response<ResponseBody>, ApiError>
where
    B: Body<Data = Bytes>,
    B::Error: Into<Box<dyn Error + Send + Sync>>,
{
    let providers = fleet.providers().ok_or(ApiError::NotFound)?;
    let expected = expected_version_or_none(headers, "plugin")?;
    let request: PluginRequest = read_json(headers, body).await?;
    let location = format!("/plugins/{name}");
    crate::registry::put_plugin(providers, name, request, expected).await?;
    Ok(match expected {
        Some(_) => empty_response(StatusCode::NO_CONTENT),
        None => created_response(&location),
    })
}

async fn delete_plugin(
    fleet: &Fleet,
    name: &str,
    headers: &HeaderMap,
) -> Result<Response<ResponseBody>, ApiError> {
    let providers = fleet.providers().ok_or(ApiError::NotFound)?;
    let expected = expected_version(headers, "plugin")?;
    crate::registry::delete_plugin(providers, name, expected).await?;
    Ok(empty_response(StatusCode::NO_CONTENT))
}

async fn preview_provider<B>(
    fleet: &Fleet,
    headers: &HeaderMap,
    body: B,
) -> Result<Response<ResponseBody>, ApiError>
where
    B: Body<Data = Bytes>,
    B::Error: Into<Box<dyn Error + Send + Sync>>,
{
    let providers = fleet.providers().ok_or(ApiError::NotFound)?;
    let request: ProviderPreviewRequest = read_json(headers, body).await?;
    let preview = crate::registry::preview_provider(providers, request).await?;
    Ok(json_response(StatusCode::OK, &preview))
}

async fn workspaces(fleet: &Fleet) -> Result<Response<ResponseBody>, ApiError> {
    let providers = fleet.providers().ok_or(ApiError::NotFound)?;
    let workspaces: Vec<_> = providers.workspaces().await.into_iter().map(|workspace| {
        serde_json::json!({ "name": workspace.name, "extensions": workspace.extensions })
    }).collect();
    Ok(json_response(StatusCode::OK, &workspaces))
}

fn providers(fleet: &Fleet) -> Response<ResponseBody> {
    let providers = fleet
        .providers()
        .map(crate::registry::providers)
        .unwrap_or_default();
    let mut response = json_response(StatusCode::OK, &providers);
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

async fn put_provider<B>(
    fleet: &Fleet,
    name: Name,
    headers: &HeaderMap,
    body: B,
) -> Result<Response<ResponseBody>, ApiError>
where
    B: Body<Data = Bytes>,
    B::Error: Into<Box<dyn Error + Send + Sync>>,
{
    let providers = fleet.providers().ok_or(ApiError::NotFound)?;
    let expected = expected_version_or_none(headers, "provider")?;
    let provider: ProviderConfig = read_json(headers, body).await?;
    let location = format!("/providers/{name}");
    crate::registry::put_provider(providers, name, provider, expected).await?;
    Ok(match expected {
        Some(_) => empty_response(StatusCode::NO_CONTENT),
        None => created_response(&location),
    })
}

async fn delete_provider(
    fleet: &Fleet,
    name: &str,
    headers: &HeaderMap,
    query: Option<&str>,
) -> Result<Response<ResponseBody>, ApiError> {
    let providers = fleet.providers().ok_or(ApiError::NotFound)?;
    let expected = expected_version(headers, "provider")?;
    let cleanup = match query {
        None | Some("") => crate::WorkspaceCleanup::Release,
        Some("abandon_workspace=true") => crate::WorkspaceCleanup::Abandon,
        Some(_) => {
            return Err(ApiError::BadRequest(
                "invalid provider deletion query".into(),
            ));
        }
    };
    crate::registry::delete_provider(providers, name, expected, cleanup).await?;
    Ok(empty_response(StatusCode::NO_CONTENT))
}

async fn provider_tools(fleet: &Fleet, name: &str) -> Result<Response<ResponseBody>, ApiError> {
    let providers = fleet.providers().ok_or(ApiError::NotFound)?;
    let tools = crate::registry::provider_tools(providers, name).await?;
    let mut response = json_response(StatusCode::OK, &tools);
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

async fn roles(fleet: &Fleet) -> Result<Response<ResponseBody>, ApiError> {
    let roles = fleet
        .roles()
        .await
        .map_err(ApiError::Fleet)?
        .into_iter()
        .map(|stored| {
            let name = stored.role.name.clone();
            ApiRole::try_from(stored.role)
                .map_err(|error| ApiError::InvalidRole(format!("Role {name} is invalid: {error}")))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut response = json_response(StatusCode::OK, &roles);
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

async fn role(fleet: &Fleet, name: &str) -> Result<Response<ResponseBody>, ApiError> {
    let role = fleet
        .role(&name.into())
        .await
        .map_err(ApiError::Fleet)?
        .ok_or(ApiError::RoleNotFound)?;
    let role = ApiRoleDefinition::try_from(role)
        .map_err(|error| ApiError::InvalidRole(format!("Role {name} is invalid: {error}")))?;
    let mut response = json_response(StatusCode::OK, &role);
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

async fn put_role<B>(
    fleet: &Fleet,
    name: Name,
    headers: &HeaderMap,
    body: B,
) -> Result<Response<ResponseBody>, ApiError>
where
    B: Body<Data = Bytes>,
    B::Error: Into<Box<dyn Error + Send + Sync>>,
{
    let key = idempotency_key(headers)?;
    let expected = expected_version_or_none(headers, "role")?.map(RoleVersion::from);
    let request: RoleRequest = read_json(headers, body).await?;
    let location = format!("/roles/{name}");
    let role = request
        .into_role(name)
        .map_err(|error| ApiError::BadRequest(format!("Invalid role: {error}")))?;
    fleet
        .put_role(key, role, expected)
        .await
        .map_err(ApiError::Fleet)?;
    Ok(match expected {
        Some(_) => empty_response(StatusCode::NO_CONTENT),
        None => created_response(&location),
    })
}

async fn delete_role(
    fleet: &Fleet,
    name: &str,
    headers: &HeaderMap,
) -> Result<Response<ResponseBody>, ApiError> {
    let key = idempotency_key(headers)?;
    let expected = expected_version(headers, "role")?.into();
    fleet
        .delete_role(key, name.into(), expected)
        .await
        .map_err(ApiError::Fleet)?;
    Ok(empty_response(StatusCode::NO_CONTENT))
}

async fn usage(fleet: &Fleet, query: UsageReadQuery) -> Result<Response<ResponseBody>, ApiError> {
    let totals = fleet
        .usage(&query.into())
        .await
        .map_err(ApiError::Fleet)?
        .into_iter()
        .map(ApiUsageTotal::from)
        .collect::<Vec<_>>();
    let mut response = json_response(StatusCode::OK, &totals);
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

async fn agents_subscription(
    fleet: &Fleet,
    scope: fleet_kit::AgentsScope,
    headers: &HeaderMap,
) -> Result<Response<ResponseBody>, ApiError> {
    let mut values = headers.get_all("last-event-id").iter();
    let value = values
        .next()
        .and_then(|value| value.to_str().ok())
        .ok_or_else(|| {
            ApiError::BadRequest("Last-Event-ID from a collection read is required".into())
        })?;
    if values.next().is_some() {
        return Err(ApiError::BadRequest("Last-Event-ID must occur once".into()));
    }
    let after = fleet_kit::CollectionRevision(parse_id::<u128>(value)?);
    if after > fleet.collection_revision().await.map_err(ApiError::Fleet)? {
        return Err(ApiError::Fleet(FleetError::Query(
            fleet_store::StoreError::InvalidRevision,
        )));
    }
    Ok(subscription_response(crate::subscription::agents(
        fleet.clone(),
        scope,
        after,
    )))
}

pub fn expected_version(headers: &HeaderMap, resource: &str) -> Result<u128, ApiError> {
    let mut values = headers.get_all(header::IF_MATCH).iter();
    let expected = values
        .next()
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix('"'))
        .and_then(|value| value.strip_suffix('"'))
        .ok_or_else(|| {
            ApiError::BadRequest(format!(
                "If-Match must contain the quoted {resource} version"
            ))
        })?;
    if values.next().is_some() {
        return Err(ApiError::BadRequest("If-Match must occur once".into()));
    }
    parse_id(expected)
}

/// Returns the version in If-Match, or `None` for If-None-Match: * to create.
pub fn expected_version_or_none(
    headers: &HeaderMap,
    resource: &str,
) -> Result<Option<u128>, ApiError> {
    let mut values = headers.get_all(header::IF_NONE_MATCH).iter();
    match (
        values.next(),
        values.next(),
        headers.contains_key(header::IF_MATCH),
    ) {
        (None, _, true) => Ok(Some(expected_version(headers, resource)?)),
        (Some(value), None, false) if value == "*" => Ok(None),
        _ => Err(ApiError::BadRequest(format!(
            "Use If-Match with the quoted {resource} version, or If-None-Match: * to create"
        ))),
    }
}

async fn set_title<B>(
    fleet: &Fleet,
    agent_id: AgentId,
    headers: &HeaderMap,
    body: B,
) -> Result<Response<ResponseBody>, ApiError>
where
    B: Body<Data = Bytes>,
    B::Error: Into<Box<dyn Error + Send + Sync>>,
{
    let key = idempotency_key(headers)?;
    let expected = expected_version(headers, "metadata")?.into();
    let request: SetTitleRequest = read_json(headers, body).await?;
    fleet
        .set_title(key, agent_id, expected, request.title.map(Into::into))
        .await
        .map_err(ApiError::Fleet)?;
    Ok(empty_response(StatusCode::NO_CONTENT))
}

async fn set_pinned<B>(
    fleet: &Fleet,
    agent_id: AgentId,
    headers: &HeaderMap,
    body: B,
) -> Result<Response<ResponseBody>, ApiError>
where
    B: Body<Data = Bytes>,
    B::Error: Into<Box<dyn Error + Send + Sync>>,
{
    let key = idempotency_key(headers)?;
    let expected = expected_version(headers, "metadata")?.into();
    let request: SetPinnedRequest = read_json(headers, body).await?;
    fleet
        .set_pinned(key, agent_id, expected, request.pinned)
        .await
        .map_err(ApiError::Fleet)?;
    Ok(empty_response(StatusCode::NO_CONTENT))
}

async fn set_inbox<B>(
    fleet: &Fleet,
    agent_id: AgentId,
    headers: &HeaderMap,
    body: B,
) -> Result<Response<ResponseBody>, ApiError>
where
    B: Body<Data = Bytes>,
    B::Error: Into<Box<dyn Error + Send + Sync>>,
{
    let key = idempotency_key(headers)?;
    let expected = fleet_kit::CollectionRevision(expected_version(headers, "summary")?);
    let request: SetInboxRequest = read_json(headers, body).await?;
    fleet
        .set_inbox(key, agent_id, expected, request.into())
        .await
        .map_err(ApiError::Fleet)?;
    Ok(empty_response(StatusCode::NO_CONTENT))
}

async fn create_agent<B>(
    fleet: &Fleet,
    headers: &HeaderMap,
    body: B,
) -> Result<Response<ResponseBody>, ApiError>
where
    B: Body<Data = Bytes>,
    B::Error: Into<Box<dyn Error + Send + Sync>>,
{
    let idempotency_key = idempotency_key(headers)?;
    let request: CreateAgentRequest = read_json(headers, body).await?;
    let (agent, message) = request.into_parts();
    let agent_id = agent.id;

    fleet
        .create_agent(idempotency_key, agent, message)
        .await
        .map_err(ApiError::Fleet)?;

    Ok(created_response(&format!("/agents/{agent_id}")))
}

async fn send_message<B>(
    fleet: &Fleet,
    agent_id: AgentId,
    headers: &HeaderMap,
    body: B,
) -> Result<Response<ResponseBody>, ApiError>
where
    B: Body<Data = Bytes>,
    B::Error: Into<Box<dyn Error + Send + Sync>>,
{
    let idempotency_key = idempotency_key(headers)?;
    let request: ApiMessage = read_json(headers, body).await?;
    let message_id = request.id;

    fleet
        .send_message(idempotency_key, agent_id, request.into())
        .await
        .map_err(ApiError::Fleet)?;

    Ok(created_response(&format!(
        "/agents/{agent_id}/messages/{message_id}",
    )))
}

async fn change_stash(
    fleet: &Fleet,
    agent_id: AgentId,
    key: String,
    change: StashChange,
) -> Result<Response<ResponseBody>, ApiError> {
    fleet
        .change_stash(key, agent_id, change)
        .await
        .map_err(ApiError::Fleet)?;
    Ok(empty_response(StatusCode::NO_CONTENT))
}

async fn edit_message<B>(
    fleet: &Fleet,
    agent_id: AgentId,
    message_id: MessageId,
    headers: &HeaderMap,
    body: B,
) -> Result<Response<ResponseBody>, ApiError>
where
    B: Body<Data = Bytes>,
    B::Error: Into<Box<dyn Error + Send + Sync>>,
{
    let idempotency_key = idempotency_key(headers)?;
    let request: EditMessageRequest = read_json(headers, body).await?;

    fleet
        .edit_message(
            idempotency_key,
            agent_id,
            message_id,
            request.content.into_iter().map(Into::into).collect(),
        )
        .await
        .map_err(ApiError::Fleet)?;

    Ok(empty_response(StatusCode::NO_CONTENT))
}

async fn withdraw_message(
    fleet: &Fleet,
    agent_id: AgentId,
    message_id: MessageId,
    headers: &HeaderMap,
) -> Result<Response<ResponseBody>, ApiError> {
    let idempotency_key = idempotency_key(headers)?;

    fleet
        .withdraw_message(idempotency_key, agent_id, message_id)
        .await
        .map_err(ApiError::Fleet)?;

    Ok(empty_response(StatusCode::NO_CONTENT))
}

async fn move_message<B>(
    fleet: &Fleet,
    agent_id: AgentId,
    message_id: MessageId,
    headers: &HeaderMap,
    body: B,
) -> Result<Response<ResponseBody>, ApiError>
where
    B: Body<Data = Bytes>,
    B::Error: Into<Box<dyn Error + Send + Sync>>,
{
    let idempotency_key = idempotency_key(headers)?;
    let request: MoveMessageRequest = read_json(headers, body).await?;
    if request.before == Some(message_id.into()) {
        return Err(ApiError::BadRequest(
            "A message cannot move before itself".into(),
        ));
    }

    fleet
        .move_message(
            idempotency_key,
            agent_id,
            message_id,
            request.before.map(Into::into),
        )
        .await
        .map_err(ApiError::Fleet)?;

    Ok(empty_response(StatusCode::NO_CONTENT))
}

async fn interrupt_agent<B>(
    fleet: &Fleet,
    agent_id: AgentId,
    headers: &HeaderMap,
    body: B,
) -> Result<Response<ResponseBody>, ApiError>
where
    B: Body<Data = Bytes>,
    B::Error: Into<Box<dyn Error + Send + Sync>>,
{
    let idempotency_key = idempotency_key(headers)?;
    let request: InterruptAgentRequest = read_json(headers, body).await?;

    fleet
        .interrupt_agent(
            idempotency_key,
            agent_id,
            request.include_async_tool_calls,
            request.message.map(Into::into),
        )
        .await
        .map_err(ApiError::Fleet)?;

    Ok(empty_response(StatusCode::ACCEPTED))
}

async fn interrupt_tool_calls<B>(
    fleet: &Fleet,
    agent_id: AgentId,
    headers: &HeaderMap,
    body: B,
) -> Result<Response<ResponseBody>, ApiError>
where
    B: Body<Data = Bytes>,
    B::Error: Into<Box<dyn Error + Send + Sync>>,
{
    let idempotency_key = idempotency_key(headers)?;
    let request: InterruptToolCallsRequest = read_json(headers, body).await?;

    fleet
        .interrupt_tool_calls(
            idempotency_key,
            agent_id,
            request.call_ids.into_iter().map(Into::into).collect(),
        )
        .await
        .map_err(ApiError::Fleet)?;

    Ok(empty_response(StatusCode::ACCEPTED))
}

async fn resume_agent<B>(
    fleet: &Fleet,
    agent_id: AgentId,
    headers: &HeaderMap,
    body: B,
) -> Result<Response<ResponseBody>, ApiError>
where
    B: Body<Data = Bytes>,
    B::Error: Into<Box<dyn Error + Send + Sync>>,
{
    let idempotency_key = idempotency_key(headers)?;
    let ResumeAgentRequest {} = read_json(headers, body).await?;

    fleet
        .resume_subtree(idempotency_key, agent_id)
        .await
        .map_err(ApiError::Fleet)?;

    Ok(empty_response(StatusCode::ACCEPTED))
}

async fn agent(
    fleet: &Fleet,
    agent_id: AgentId,
    query: SinceQuery,
) -> Result<Response<ResponseBody>, ApiError> {
    let response = fleet
        .agent(agent_id, query.since.map(Into::into))
        .await
        .map_err(ApiError::Fleet)?;
    let body = match response.value {
        QueryUpdate::Unchanged => empty_response(StatusCode::NO_CONTENT),
        QueryUpdate::Changed(agent) => json_response(StatusCode::OK, &ApiAgent::from(agent)),
    };
    Ok(read_response(response.revision, body))
}

async fn messages(
    fleet: &Fleet,
    agent_id: AgentId,
    query: SinceQuery,
) -> Result<Response<ResponseBody>, ApiError> {
    let response = fleet
        .messages(agent_id, query.since.map(Into::into))
        .await
        .map_err(ApiError::Fleet)?;
    let messages = response
        .value
        .into_iter()
        .map(ApiMessageRecord::from)
        .collect::<Vec<_>>();
    Ok(read_response(
        response.revision,
        json_response(StatusCode::OK, &messages),
    ))
}

async fn stash(
    fleet: &Fleet,
    agent_id: AgentId,
    query: SinceQuery,
) -> Result<Response<ResponseBody>, ApiError> {
    let response = fleet
        .stash(agent_id, query.since.map(Into::into))
        .await
        .map_err(ApiError::Fleet)?;
    let stash = response
        .value
        .into_iter()
        .map(ApiStashRecord::from)
        .collect::<Vec<_>>();
    Ok(read_response(
        response.revision,
        json_response(StatusCode::OK, &stash),
    ))
}

async fn activity(
    fleet: &Fleet,
    agent_id: AgentId,
    query: SinceQuery,
) -> Result<Response<ResponseBody>, ApiError> {
    let response = fleet
        .activity(agent_id, query.since.map(Into::into))
        .await
        .map_err(ApiError::Fleet)?;
    let body = match response.value {
        QueryUpdate::Unchanged => empty_response(StatusCode::NO_CONTENT),
        QueryUpdate::Changed(activity) => {
            json_response(StatusCode::OK, &ApiAgentActivity::from(activity))
        }
    };
    Ok(read_response(response.revision, body))
}

async fn tool_calls(
    fleet: &Fleet,
    agent_id: AgentId,
    query: SinceQuery,
) -> Result<Response<ResponseBody>, ApiError> {
    let response = fleet
        .tool_calls(agent_id, query.since.map(Into::into))
        .await
        .map_err(ApiError::Fleet)?;
    let tool_calls = response
        .value
        .into_iter()
        .map(ApiToolCallRecord::from)
        .collect::<Vec<_>>();
    Ok(read_response(
        response.revision,
        json_response(StatusCode::OK, &tool_calls),
    ))
}

async fn message_index(
    fleet: &Fleet,
    agent_id: AgentId,
    query: MessageIndexReadQuery,
) -> Result<Response<ResponseBody>, ApiError> {
    let (scope, query) = query
        .into_parts()
        .map_err(|error| ApiError::BadRequest(error.into()))?;
    let response = fleet
        .message_index(agent_id, scope.unwrap_or(MessageScope::User), query)
        .await
        .map_err(ApiError::Fleet)?;
    Ok(read_response(
        response.revision,
        json_response(StatusCode::OK, &ApiMessageIndex::new(response.value, scope)),
    ))
}

async fn events(
    fleet: &Fleet,
    agent_id: AgentId,
    query: EventsQuery,
) -> Result<Response<ResponseBody>, ApiError> {
    let response = fleet
        .events(agent_id, query.into())
        .await
        .map_err(ApiError::Fleet)?;
    let page = response.value;
    let events = page
        .events
        .into_iter()
        .map(|record| ApiEvent::in_page(record, &page.subagents))
        .collect::<Vec<_>>();
    Ok(read_response(
        response.revision,
        json_response(StatusCode::OK, &events),
    ))
}

async fn subscription(
    fleet: &Fleet,
    agent_id: AgentId,
    headers: &HeaderMap,
) -> Result<Response<ResponseBody>, ApiError> {
    let mut values = headers.get_all("last-event-id").iter();
    let value = values
        .next()
        .map(HeaderValue::to_str)
        .transpose()
        .map_err(|_| ApiError::BadRequest("Last-Event-ID must be a decimal string".into()))?
        .unwrap_or("0");
    if values.next().is_some() {
        return Err(ApiError::BadRequest("Last-Event-ID must occur once".into()));
    }
    let after = parse_id(value)?;
    fleet
        .agent(agent_id, Some(after))
        .await
        .map_err(ApiError::Fleet)?;

    let stream = crate::subscription::stream(fleet.clone(), agent_id, after);
    Ok(subscription_response(stream))
}

async fn preview_subscription(
    fleet: &Fleet,
    agent_id: AgentId,
    headers: &HeaderMap,
) -> Result<Response<ResponseBody>, ApiError> {
    if headers.contains_key("last-event-id") {
        return Err(ApiError::BadRequest(
            "Preview subscriptions do not accept Last-Event-ID".into(),
        ));
    }
    fleet.agent(agent_id, None).await.map_err(ApiError::Fleet)?;

    let stream = crate::subscription::previews(fleet.clone(), agent_id);
    Ok(subscription_response(stream))
}

fn subscription_response(
    stream: impl Stream<Item = Result<Frame<Bytes>, FleetError>> + Send + 'static,
) -> Response<ResponseBody> {
    let body = StreamBody::new(stream).map_err(Into::into).boxed_unsync();
    let mut response = Response::new(body);
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-cache, no-transform"),
    );
    response
}

// === Request parsing ===

fn parse_query<T: FromStr>(query: Option<&str>) -> Result<T, ApiError>
where
    T::Err: fmt::Display,
{
    query
        .unwrap_or_default()
        .parse::<T>()
        .map_err(|error| ApiError::BadRequest(error.to_string()))
}

/// Parses the name of a plugin, provider or role to write.
pub fn parse_name(value: &str, resource: &str) -> Result<Name, ApiError> {
    value
        .parse()
        .map_err(|error| ApiError::BadRequest(format!("Invalid {resource} name: {error}")))
}

pub fn parse_id<T: From<u128>>(value: &str) -> Result<T, ApiError> {
    value.parse::<u128>().map(T::from).map_err(|_| {
        ApiError::BadRequest(
            "ID must be a decimal string containing a 128-bit unsigned integer".into(),
        )
    })
}

pub fn idempotency_key(headers: &HeaderMap) -> Result<String, ApiError> {
    let mut values = headers.get_all("idempotency-key").iter();
    let value = values
        .next()
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| ApiError::BadRequest("Idempotency-Key is required".into()))?;

    if values.next().is_some() {
        return Err(ApiError::BadRequest(
            "Idempotency-Key must occur once".into(),
        ));
    }

    Ok(value.to_owned())
}

pub async fn read_json<T: DeserializeOwned, B>(headers: &HeaderMap, body: B) -> Result<T, ApiError>
where
    B: Body<Data = Bytes>,
    B::Error: Into<Box<dyn Error + Send + Sync>>,
{
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next());

    if !content_type.is_some_and(|value| value.trim().eq_ignore_ascii_case("application/json"))
        || headers.contains_key(header::CONTENT_ENCODING)
    {
        return Err(ApiError::UnsupportedMediaType);
    }

    let body = read_body(body, MAX_BODY_BYTES).await?;
    serde_json::from_slice(&body).map_err(|error| ApiError::BadRequest(error.to_string()))
}

/// Reads a request body of at most `limit` bytes.
pub async fn read_body<B>(body: B, limit: usize) -> Result<Bytes, ApiError>
where
    B: Body<Data = Bytes>,
    B::Error: Into<Box<dyn Error + Send + Sync>>,
{
    Ok(Limited::new(body, limit)
        .collect()
        .await
        .map_err(|error| {
            if error.is::<LengthLimitError>() {
                ApiError::BodyTooLarge
            } else {
                ApiError::BadRequest("Could not read request body".into())
            }
        })?
        .to_bytes())
}

// === Responses ===

fn read_response(
    revision: impl fmt::Display,
    mut response: Response<ResponseBody>,
) -> Response<ResponseBody> {
    response.headers_mut().insert(
        "read-revision",
        revision
            .to_string()
            .parse()
            .expect("revision is a valid header"),
    );
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

pub fn empty_response(status: StatusCode) -> Response<ResponseBody> {
    let mut response = Response::new(ResponseBody::default());
    *response.status_mut() = status;
    response
}

pub fn created_response(location: &str) -> Response<ResponseBody> {
    let mut response = empty_response(StatusCode::CREATED);
    response.headers_mut().insert(
        header::LOCATION,
        location
            .parse()
            .expect("resource location is a valid header"),
    );
    response
}

pub fn json_response(status: StatusCode, value: &impl Serialize) -> Response<ResponseBody> {
    let bytes = serde_json::to_vec(value).expect("response is serializable");
    let body = Full::new(Bytes::from(bytes))
        .map_err(Into::into)
        .boxed_unsync();
    let mut response = Response::new(body);
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    response
}

// === Errors ===

pub enum ApiError {
    BadRequest(String),
    Unauthorized,
    CrossOrigin,
    NotFound,
    RoleNotFound,
    InvalidRole(String),
    SkillNotFound,
    SkillFileNotFound,
    MethodNotAllowed(&'static str),
    UnsupportedMediaType,
    BodyTooLarge,
    Fleet(FleetError),
    Blob(fleet_store::StoreError),
    Authentication(crate::AuthenticationError),
    PreconditionFailed,
    ProviderChanged(String),
    ProviderNotFound,
    ProviderFailed(String),
    Providers(ProvidersError),
}

impl ApiError {
    #[expect(
        clippy::too_many_lines,
        reason = "HTTP status mappings are kept together"
    )]
    pub fn details(&self) -> (StatusCode, &'static str, &str) {
        match self {
            Self::Authentication(error) => crate::authentication_api::error_details(error),
            Self::Providers(_) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "Internal server error",
            ),
            Self::BadRequest(message)
            | Self::Fleet(FleetError::Store(fleet_store::StoreError::InvalidSkill(message))) => {
                (StatusCode::BAD_REQUEST, "invalid_request", message.as_str())
            }
            Self::Unauthorized => (
                StatusCode::UNAUTHORIZED,
                "sign_in_required",
                "A valid admin token is required",
            ),
            Self::CrossOrigin => (StatusCode::FORBIDDEN, "cross_origin", "Origin not allowed"),
            Self::NotFound => (StatusCode::NOT_FOUND, "not_found", "Route not found"),
            Self::RoleNotFound => (StatusCode::NOT_FOUND, "role_not_found", "Role not found"),
            Self::InvalidRole(message) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "invalid_role",
                message.as_str(),
            ),
            Self::SkillNotFound => (StatusCode::NOT_FOUND, "skill_not_found", "Skill not found"),
            Self::SkillFileNotFound => (
                StatusCode::NOT_FOUND,
                "skill_file_not_found",
                "Skill or file not found",
            ),
            Self::MethodNotAllowed(_) => (
                StatusCode::METHOD_NOT_ALLOWED,
                "method_not_allowed",
                "Method not allowed",
            ),
            Self::UnsupportedMediaType => (
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "unsupported_media_type",
                "Request body must be unencoded application/json",
            ),
            Self::BodyTooLarge => (
                StatusCode::PAYLOAD_TOO_LARGE,
                "body_too_large",
                "Request body exceeds the size limit",
            ),
            Self::Fleet(FleetError::ShuttingDown) => (
                StatusCode::SERVICE_UNAVAILABLE,
                "shutting_down",
                "Server is shutting down",
            ),
            Self::Fleet(FleetError::Store(fleet_store::StoreError::MessageNotStashed)) => (
                StatusCode::CONFLICT,
                "message_not_stashed",
                "Message is not stashed",
            ),
            Self::Fleet(
                FleetError::Store(fleet_store::StoreError::AgentDenied)
                | FleetError::Query(fleet_store::StoreError::AgentDenied),
            ) => (
                StatusCode::FORBIDDEN,
                "agent_denied",
                "Managed agents require a driving tool call",
            ),
            Self::Fleet(FleetError::Store(fleet_store::StoreError::MessageNotPending)) => (
                StatusCode::CONFLICT,
                "message_not_pending",
                "Message is not pending",
            ),
            Self::PreconditionFailed
            | Self::Fleet(FleetError::Store(fleet_store::StoreError::PreconditionFailed)) => (
                StatusCode::PRECONDITION_FAILED,
                "precondition_failed",
                "Resource changed",
            ),
            Self::ProviderChanged(message) => (
                StatusCode::PRECONDITION_FAILED,
                "precondition_failed",
                message.as_str(),
            ),
            Self::ProviderNotFound => (
                StatusCode::NOT_FOUND,
                "provider_not_found",
                "Provider not found",
            ),
            Self::ProviderFailed(message) => {
                (StatusCode::BAD_GATEWAY, "provider_failed", message.as_str())
            }
            Self::Blob(error)
            | Self::Fleet(FleetError::Store(
                error @ (fleet_store::StoreError::BlobNotFound
                | fleet_store::StoreError::InvalidBlob
                | fleet_store::StoreError::BlobTooLarge
                | fleet_store::StoreError::BlobDenied
                | fleet_store::StoreError::UploadNotFound
                | fleet_store::StoreError::UploadConflict),
            )) => crate::blob_api::error_details(error),
            Self::Fleet(FleetError::Store(error)) => match error.kind() {
                ClientStoreErrorKind::Conflict => (
                    StatusCode::CONFLICT,
                    "conflict",
                    "Request conflicts with the current state",
                ),
                ClientStoreErrorKind::IdempotencyConflict => (
                    StatusCode::CONFLICT,
                    "idempotency_conflict",
                    "Idempotency key was used for a different request",
                ),
                ClientStoreErrorKind::AgentNotFound => {
                    (StatusCode::NOT_FOUND, "agent_not_found", "Agent not found")
                }
                ClientStoreErrorKind::Other => (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal_error",
                    "Internal server error",
                ),
            },
            Self::Fleet(FleetError::Query(error)) => match error.kind() {
                QueriesErrorKind::AgentNotFound => {
                    (StatusCode::NOT_FOUND, "agent_not_found", "Agent not found")
                }
                QueriesErrorKind::MessageNotFound => (
                    StatusCode::NOT_FOUND,
                    "message_not_found",
                    "Message not found",
                ),
                QueriesErrorKind::InvalidRevision => (
                    StatusCode::BAD_REQUEST,
                    "invalid_revision",
                    "Revision is ahead of the stored state",
                ),
                QueriesErrorKind::RevisionExpired => (
                    StatusCode::GONE,
                    "revision_expired",
                    "Changes after the revision are no longer available",
                ),
                QueriesErrorKind::Other => (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal_error",
                    "Internal server error",
                ),
            },
        }
    }

    pub fn into_response(self) -> Response<ResponseBody> {
        let (status, code, message) = self.details();

        if status == StatusCode::INTERNAL_SERVER_ERROR {
            self.log();
        }

        let mut response = json_response(
            status,
            &ErrorResponse {
                error: ErrorDetails { code, message },
            },
        );

        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));

        if let Self::MethodNotAllowed(method) = self {
            response
                .headers_mut()
                .insert(header::ALLOW, HeaderValue::from_static(method));
        }

        if matches!(self, Self::Unauthorized) {
            response
                .headers_mut()
                .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        }

        response
    }

    pub fn log(&self) {
        match self {
            Self::Fleet(error) => eprintln!("HTTP request failed: {}", ErrorChain(error)),
            Self::Blob(error) => eprintln!("Blob request failed: {}", ErrorChain(error)),
            Self::Providers(error) => eprintln!("Provider request failed: {}", ErrorChain(error)),
            _ => {}
        }
    }
}

impl From<ProvidersError> for ApiError {
    fn from(error: ProvidersError) -> Self {
        match error {
            ProvidersError::ShuttingDown => Self::Fleet(FleetError::ShuttingDown),
            ProvidersError::PreconditionFailed => Self::PreconditionFailed,
            ProvidersError::ProviderChanged(name) => {
                Self::ProviderChanged(format!("Provider {name} changed"))
            }
            ProvidersError::Load(source) => Self::BadRequest(format!(
                "Could not load provider: {}",
                ErrorChain(source.as_ref())
            )),
            error @ ProvidersError::Release(_) => {
                Self::ProviderFailed(ErrorChain(&error).to_string())
            }
            error @ (ProvidersError::Store(..) | ProvidersError::Authentication(_)) => {
                Self::Providers(error)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fleet_core::{
        Agent, AgentId, ClientStore as _, Compaction, Configured, ContentBlock, JsonObject,
        MessageMode, MessageOrigin, ModelInput, ModelOutput, ModelProvenance, ModelResponse,
        ModelUsage, RuntimeStore as _, ToolCall, ToolKey,
    };
    use fleet_store::Store;
    use http_body_util::Empty;
    use serde_json::{Value, json};

    async fn get(fleet: &Fleet, path: &str) -> (StatusCode, Value) {
        let request = Request::get(path).body(Empty::<Bytes>::new()).unwrap();
        let response = handle(fleet.clone(), request).await.unwrap();
        let status = response.status();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&body).unwrap())
    }

    async fn respond(store: &Store) -> AgentId {
        respond_with(store, "Hello", vec![ModelOutput::Text("Done".into())]).await
    }

    async fn respond_with(store: &Store, input: &str, output: Vec<ModelOutput>) -> AgentId {
        let agent = Agent {
            id: 1.into(),
            role: Configured {
                name: "coder".into(),
                config: JsonObject::new(),
            },
            extensions: JsonObject::new(),
        };
        let message = fleet_core::Message {
            id: 1.into(),
            origin: MessageOrigin::Client,
            mode: MessageMode::Queue,
            content: vec![ContentBlock::Text(input.into())],
        };
        let response = ModelResponse {
            output,
            usage: ModelUsage {
                input: 10,
                output: 2,
                cache_read: 6,
                cache_write: 1,
                context: 12,
            },
            provenance: ModelProvenance {
                provider_id: "openai".into(),
                model_id: "gpt-5".into(),
            },
            continuation_token: None,
        };
        store
            .create_agent("create", &agent, Some(&message))
            .await
            .unwrap();
        store.consume_messages(agent.id, None, true).await.unwrap();
        store
            .append_model_response(agent.id, 0.into(), true, &response)
            .await
            .unwrap();
        agent.id
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    #[test]
    fn message_index_pages_settled_inputs_by_position_or_event_cursor() {
        let store = Store::memory().unwrap();
        let fleet = Fleet::new(store.clone(), None);
        runtime().block_on(async {
            let agent = respond(&store).await;
            for (id, text, mode) in [
                (20, "Second", MessageMode::Steer),
                (8, "Third", MessageMode::Steer),
                (7, "Fourth", MessageMode::Steer),
                (9, "Pending", MessageMode::Queue),
            ] {
                let message = fleet_core::Message {
                    id: id.into(),
                    origin: MessageOrigin::Client,
                    mode,
                    content: vec![ContentBlock::Text(text.into())],
                };
                store.send_message(text, agent, &message).await.unwrap();
            }
            store
                .consume_messages(agent, Some(2.into()), false)
                .await
                .unwrap();

            let (_, page) = get(&fleet, "/agents/1/message-index?around=3&limit=3").await;
            assert_eq!(
                page,
                json!({
                    "total": 4,
                    "messages": [
                        {"position": 1, "cursor": "0", "preview": "Hello"},
                        {"position": 2, "cursor": "3", "preview": "Second"},
                        {"position": 3, "cursor": "4", "preview": "Third"}
                    ]
                })
            );
            let (_, page) = get(&fleet, "/agents/1/message-index?around=2&limit=1").await;
            assert_eq!(page["messages"][0]["cursor"], "0");
            let (_, page) = get(&fleet, "/agents/1/message-index?limit=2").await;
            assert_eq!(
                page,
                json!({
                    "total": 4,
                    "messages": [
                        {"position": 3, "cursor": "4", "preview": "Third"},
                        {"position": 4, "cursor": "5", "preview": "Fourth"}
                    ]
                })
            );
            let (_, past) = get(&fleet, "/agents/1/message-index?offset=4").await;
            assert_eq!(past, json!({"total": 4, "messages": []}));

            let (_, events) = get(
                &fleet,
                "/agents/1/events?direction=forward&from=2&limit=100",
            )
            .await;
            assert_eq!(events[0]["cursor"], "3");
            assert_eq!(events[0]["payload"]["message_id"], "20");
        });
    }

    #[test]
    fn message_index_counts_response_runs_in_the_requested_scope() {
        let store = Store::memory().unwrap();
        let fleet = Fleet::new(store.clone(), None);
        let output = vec![
            ModelOutput::Text("Checking".into()),
            ModelOutput::ToolCall(ToolCall {
                id: "lookup".into(),
                tool: ToolKey::Tool("invoice".into()),
                is_async: true,
                input: JsonObject::new(),
            }),
            ModelOutput::Text("Invoice found".into()),
        ];
        runtime().block_on(async {
            respond_with(&store, "Invoice?", output).await;
            let read = async |query: &str| {
                let (status, body) = get(&fleet, &format!("/agents/1/message-index?{query}")).await;
                assert_eq!(status, StatusCode::OK);
                body
            };

            let page = read("author=all&around=1&limit=3").await;
            assert_eq!(page, json!({
                "total": 3,
                "messages": [
                    {"position": 1, "cursor": "0", "author": "user", "run": 0, "preview": "Invoice?"},
                    {"position": 2, "cursor": "1", "author": "agent", "run": 0, "preview": "Checking"},
                    {"position": 3, "cursor": "1", "author": "agent", "run": 1, "preview": "Invoice found"}
                ]
            }));
            let last = read("author=all&around=1&limit=1").await;
            assert_eq!(last["messages"][0], page["messages"][2]);
            let user = read("author=user").await;
            assert_eq!(user["messages"], json!([page["messages"][0]]));
            let agent = read("author=agent&offset=1").await;
            assert_eq!(agent, json!({
                "total": 2,
                "messages": [
                    {"position": 2, "cursor": "1", "author": "agent", "run": 1, "preview": "Invoice found"}
                ]
            }));

            let all = read("search=invoice&author=all").await;
            let agent = read("search=invoice&author=agent").await;
            let user = read("search=invoice").await;
            assert_eq!(all, json!({"positions": [1, 3]}));
            assert_eq!(agent, json!({"positions": [2]}));
            assert_eq!(user, json!({"positions": [1]}));
        });
    }

    #[test]
    fn message_index_groups_the_text_blocks_visible_in_events() {
        let store = Store::memory().unwrap();
        let fleet = Fleet::new(store.clone(), None);
        let output = vec![
            ModelOutput::Text("First".into()),
            ModelOutput::Opaque("private".into()),
            ModelOutput::Text("Second".into()),
        ];
        runtime().block_on(async {
            respond_with(&store, "Hello", output).await;
            let (_, page) = get(
                &fleet,
                "/agents/1/message-index?author=agent&around=1&limit=1",
            )
            .await;
            let (_, events) =
                get(&fleet, "/agents/1/events?direction=forward&from=0&limit=1").await;

            assert_eq!(
                events[0]["payload"]["output"],
                json!([
                    {"type": "text", "text": "First"},
                    {"type": "text", "text": "Second"}
                ])
            );
            assert_eq!(
                page,
                json!({
                    "total": 1,
                    "messages": [{
                        "position": 1,
                        "cursor": events[0]["cursor"],
                        "author": "agent",
                        "run": 0,
                        "preview": "First\n\nSecond"
                    }]
                })
            );
        });
    }

    #[test]
    fn message_index_searches_literal_text_and_highlights_without_filtering() {
        let store = Store::memory().unwrap();
        let fleet = Fleet::new(store.clone(), None);
        runtime().block_on(async {
            let agent = respond(&store).await;
            let message = fleet_core::Message {
                id: 2.into(),
                origin: MessageOrigin::Client,
                mode: MessageMode::Queue,
                content: vec![
                    ContentBlock::Text("ß🪻".repeat(300)),
                    ContentBlock::Text("Héllo +.* Maße Héllo +.* Maße".into()),
                ],
            };
            store.send_message("send", agent, &message).await.unwrap();
            store
                .consume_messages(agent, Some(2.into()), true)
                .await
                .unwrap();

            let (_, page) = get(&fleet, "/agents/1/message-index?offset=1").await;
            assert_eq!(page["messages"][0]["preview"], "ß🪻".repeat(256));
            let needle = "H%C3%89LLO+%2B.*+MA%E1%BA%9EE";
            let (_, page) = get(
                &fleet,
                &format!("/agents/1/message-index?highlight={needle}"),
            )
            .await;
            assert_eq!(page["messages"][0]["preview"], "Hello");
            let preview = page["messages"][1]["preview"].as_str().unwrap();
            assert!(preview.starts_with("… "));
            assert!(preview.ends_with("\nHéllo +.* Maße Héllo +.* Maße"));

            let (_, matches) =
                get(&fleet, &format!("/agents/1/message-index?search={needle}")).await;
            assert_eq!(matches, json!({"positions": [2]}));
            let (_, matches) = get(&fleet, "/agents/1/message-index?search=llo").await;
            assert_eq!(matches, json!({"positions": [1, 2]}));
            let (_, matches) = get(&fleet, "/agents/1/message-index?search=s").await;
            assert_eq!(matches, json!({"positions": []}));
            let (_, matches) = get(&fleet, "/agents/1/message-index?search=Done").await;
            assert_eq!(matches, json!({"positions": []}));
        });
    }

    #[test]
    fn message_index_reads_use_the_event_revision_and_are_not_cacheable() {
        let store = Store::memory().unwrap();
        let fleet = Fleet::new(store.clone(), None);
        runtime().block_on(async {
            let agent = respond(&store).await;
            let revision = fleet.agent(agent, None).await.unwrap().revision.to_string();
            for path in [
                "/agents/1/message-index",
                "/agents/1/message-index?search=hello",
                "/agents/1/message-index?author=all",
                "/agents/1/message-index?author=agent&search=done",
            ] {
                let request = Request::get(path).body(Empty::<Bytes>::new()).unwrap();
                let response = handle(fleet.clone(), request).await.unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                assert_eq!(response.headers()["read-revision"], revision);
                assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
            }
            store.delete_agent(agent).await.unwrap();
            let (status, body) = get(&fleet, "/agents/1/message-index").await;
            assert_eq!(status, StatusCode::NOT_FOUND);
            assert_eq!(body["error"]["code"], "agent_not_found");
        });
    }

    #[test]
    fn message_index_rejects_invalid_queries() {
        let fleet = Fleet::new(Store::memory().unwrap(), None);
        runtime().block_on(async {
            let text = "%F0%9F%8C%8D".repeat(128);
            for query in [
                "author=",
                "author=other&search=a",
                "author=user&author=all",
                "offset=-1",
                "limit=0",
                "around=abc",
                "offset=1&around=0",
                "search=a&limit=1",
                "search=a&search=b",
                "since=3",
                &format!("search={text}x"),
                &format!("highlight={text}x"),
            ] {
                let (status, _) = get(&fleet, &format!("/agents/1/message-index?{query}")).await;
                assert_eq!(status, StatusCode::BAD_REQUEST, "{query}");
            }
            let (status, _) = get(&fleet, &format!("/agents/1/message-index?search={text}")).await;
            assert_eq!(status, StatusCode::NOT_FOUND);
        });
    }

    #[test]
    fn usage_is_totalled_by_the_requested_groups() {
        let store = Store::memory().unwrap();
        let fleet = Fleet::new(store.clone(), None);
        let compaction = Compaction {
            last_event: 2.into(),
            input: vec![ModelInput::User(
                MessageOrigin::Client,
                vec![ContentBlock::Text("Summary".into())],
            )],
            pending_tool_calls: vec![],
            usage: ModelUsage {
                input: 100,
                output: 5,
                cache_read: 0,
                cache_write: 0,
                context: 105,
            },
        };

        runtime().block_on(async {
            let agent = respond(&store).await;
            store
                .append_compaction(agent, 2.into(), &compaction)
                .await
                .unwrap();

            let (status, body) = get(
                &fleet,
                "/usage?from=0&until=18446744073709551615&group_by=model,role,kind",
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(
                body,
                json!([
                    {
                        "model": null,
                        "role": "coder",
                        "kind": "compaction",
                        "input": 100,
                        "output": 5,
                        "cache_read": 0,
                        "cache_write": 0,
                        "requests": 1,
                    },
                    {
                        "model": {
                            "provider_id": "openai",
                            "model_id": "gpt-5",
                        },
                        "role": "coder",
                        "kind": "model_response",
                        "input": 10,
                        "output": 2,
                        "cache_read": 6,
                        "cache_write": 1,
                        "requests": 1,
                    },
                ])
            );

            let (status, body) = get(
                &fleet,
                "/usage?from=0&until=18446744073709551615&group_by=role",
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(
                body,
                json!([
                    {
                        "role": "coder",
                        "input": 110,
                        "output": 7,
                        "cache_read": 6,
                        "cache_write": 1,
                        "requests": 2,
                    },
                ])
            );
        });
    }

    #[test]
    fn usage_intervals_start_at_hours_and_local_midnight() {
        let store = Store::memory().unwrap();
        let fleet = Fleet::new(store.clone(), None);

        runtime().block_on(async {
            respond(&store).await;

            let (status, body) = get(
                &fleet,
                "/usage?from=0&until=18446744073709551615&interval=hour",
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            let hour = body[0]["start"].as_u64().unwrap();
            assert_eq!(hour % 3_600_000, 0);
            assert_eq!(body[0]["requests"], 1);

            let (status, body) = get(
                &fleet,
                "/usage?from=0&until=18446744073709551615&interval=day&utc_offset=330",
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            let day = body[0]["start"].as_u64().unwrap();
            assert_eq!((day + 330 * 60_000) % 86_400_000, 0);
            assert!((day..day + 86_400_000).contains(&hour));
        });
    }

    #[test]
    fn usage_rejects_invalid_requests() {
        let fleet = Fleet::new(Store::memory().unwrap(), None);

        runtime().block_on(async {
            let (status, body) = get(&fleet, "/usage?from=0&until=1&group_by=agent").await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(body["error"]["code"], "invalid_request");

            let request = Request::post("/usage").body(Empty::<Bytes>::new()).unwrap();
            let response = handle(fleet, request).await.unwrap();
            assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
            assert_eq!(response.headers()[header::ALLOW], "GET");
        });
    }
}
