use super::{Service, api};
use crate::{Credentials, Http, OpenAiError};
use bytes::Bytes;
use core::pin::Pin;
use fleet_core::{AgentId, Error as _, ModelsErrorKind, Recovery, Timestamp};
use futures_util::{Stream, StreamExt as _, TryStreamExt as _};
use http::{HeaderMap, Request, Response, StatusCode, Uri, header};
use serde::{Deserialize, Serialize};

pub type Events = Pin<Box<dyn Stream<Item = Result<api::Event, OpenAiError>> + Send>>;

pub struct Client<H, C> {
    http: H,
    credentials: C,
    clock: Option<fn() -> Timestamp>,
    responses: Uri,
    compactions: Uri,
}

#[derive(Clone, Copy)]
pub enum Operation {
    Generate,
    Compact,
}

#[derive(Clone, Copy)]
pub struct RequestScope {
    pub operation: Operation,
    pub service: Service,
    pub agent_id: AgentId,
    pub continuation: bool,
    pub compaction: bool,
}

#[derive(Deserialize)]
struct ErrorResponse {
    #[serde(default)]
    error: api::ApiError,
    detail: Option<String>,
}

impl<H, C> Client<H, C> {
    pub fn new(http: H, credentials: C, base_url: &str) -> Result<Self, OpenAiError> {
        let base: Uri = base_url
            .parse()
            .map_err(|error| OpenAiError::source("invalid OpenAI base URL", error))?;
        if !matches!(base.scheme_str(), Some("https" | "http"))
            || base.host().is_none()
            || base.query().is_some()
            || base
                .authority()
                .is_some_and(|authority| authority.as_str().contains('@'))
        {
            return Err(OpenAiError::new(
                ModelsErrorKind::Other,
                "OpenAI base URL must be an HTTP URL without credentials or a query",
            ));
        }
        let base_url = base_url.trim_end_matches('/');
        let responses = format!("{base_url}/responses")
            .parse()
            .map_err(|error| OpenAiError::source("invalid OpenAI response URL", error))?;
        let compactions = format!("{base_url}/responses/compact")
            .parse()
            .map_err(|error| OpenAiError::source("invalid OpenAI compaction URL", error))?;

        Ok(Self {
            http,
            credentials,
            clock: None,
            responses,
            compactions,
        })
    }

    pub const fn with_clock(mut self, clock: fn() -> Timestamp) -> Self {
        self.clock = Some(clock);
        self
    }
}

impl<H, C> Client<H, C>
where
    H: Http + Sync,
    C: Credentials + Sync,
{
    pub async fn events(
        &self,
        request: &(impl Serialize + Sync),
        scope: RequestScope,
    ) -> Result<Events, OpenAiError> {
        let response = self.post(&self.responses, request, true, scope).await?;
        let request_id = request_id(&response);
        let clock = self.clock;
        let events = sse_stream::SseStream::from_bytes_stream(response.into_body());
        let events = events
            .map_err(|error| match error {
                sse_stream::Error::Body(source) => {
                    OpenAiError::source("failed to read model response body", source)
                }
                error => OpenAiError::source("failed to read model response", error),
            })
            .try_filter_map(|event| async move {
                let Some(data) = event
                    .data
                    .filter(|data| !data.is_empty() && data != "[DONE]")
                else {
                    return Ok(None);
                };
                serde_json::from_str::<api::Event>(&data)
                    .map(Some)
                    .map_err(|error| OpenAiError::source("failed to decode model response", error))
            });
        let events = events.map(move |result| {
            result.and_then(|event| {
                let (detail, usage) = match event {
                    api::Event::Error { detail, error } => (error.unwrap_or(detail), None),
                    api::Event::Failed { response } => {
                        (response.error.unwrap_or_default(), response.usage)
                    }
                    api::Event::Incomplete { response }
                        if matches!(scope.service, Service::ChatGpt) =>
                    {
                        let detail = response.error.unwrap_or_else(|| api::ApiError {
                            message: Some("model response stopped before completion".into()),
                            ..Default::default()
                        });
                        (detail, response.usage)
                    }
                    event => return Ok(event),
                };
                let recovery = detail
                    .recovery(None, None, clock.map(|now| now()))
                    .unwrap_or(Recovery::Unknown);
                Err(api_error(
                    detail,
                    None,
                    request_id.clone(),
                    usage,
                    scope,
                    recovery,
                ))
            })
        });
        Ok(Box::pin(events))
    }

    pub async fn compact(
        &self,
        request: &api::CompactRequest<'_>,
        scope: RequestScope,
    ) -> Result<api::CompactResponse, OpenAiError> {
        let response = self.post(&self.compactions, request, false, scope).await?;
        let body = read_body(response.into_body(), usize::MAX).await?;
        serde_json::from_slice(&body)
            .map_err(|error| OpenAiError::source("failed to decode compaction", error))
    }

    async fn post(
        &self,
        url: &Uri,
        body: &(impl Serialize + Sync),
        streaming: bool,
        scope: RequestScope,
    ) -> Result<Response<H::Body>, OpenAiError> {
        let body = Bytes::from(
            serde_json::to_vec(body)
                .map_err(|error| OpenAiError::source("failed to encode model request", error))?,
        );
        let mut refreshed = false;

        loop {
            let mut credentials = self.credentials.get().await.map_err(|error| {
                OpenAiError::source("failed to obtain model credentials", error)
            })?;
            if matches!(scope.service, Service::ChatGpt) {
                let authorization = credentials.remove(header::AUTHORIZATION).ok_or_else(|| {
                    OpenAiError::new(ModelsErrorKind::Other, "missing ChatGPT authorization")
                })?;
                credentials.clear();
                credentials.insert(header::AUTHORIZATION, authorization);
            }
            let mut request = Request::new(body.clone());
            *request.method_mut() = http::Method::POST;
            *request.uri_mut() = url.clone();
            *request.headers_mut() = request_headers(credentials.clone(), scope, streaming)?;
            let response = self
                .http
                .send(request)
                .await
                .map_err(|error| OpenAiError::source("failed to send model request", error))?;

            if response.status().is_success() {
                return Ok(response);
            }

            let status = response.status();
            let request_id = request_id(&response);
            let challenge = challenge(response.headers());
            let limit_reached = response
                .headers()
                .get("x-codex-rate-limit-reached-type")
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);
            let recovery = self.recovery(status, response.headers());
            let error = match read_body(response.into_body(), 65_536).await {
                Ok(body) => {
                    let mut detail = serde_json::from_slice::<ErrorResponse>(&body)
                        .map(|response| api::ApiError {
                            message: response.error.message.or(response.detail),
                            ..response.error
                        })
                        .unwrap_or_default();
                    if detail.message.is_none() && !body.is_empty() {
                        detail.message = Some(String::from_utf8_lossy(&body).into_owned());
                    }
                    let recovery = detail
                        .recovery(
                            Some(status),
                            limit_reached.as_deref(),
                            self.clock.map(|now| now()),
                        )
                        .unwrap_or(recovery);
                    api_error(detail, Some(status), request_id, None, scope, recovery)
                }
                Err(error) => error.with_recovery(recovery),
            };
            if matches!(scope.operation, Operation::Generate) && error.refusal().is_some() {
                return Err(error);
            }
            if matches!(scope.service, Service::ChatGpt) && error.recovery() == Recovery::Never {
                return Err(error);
            }
            if rejected(status, challenge.as_deref())
                && !refreshed
                && self
                    .credentials
                    .refresh(&credentials, challenge.as_deref())
                    .await
                    .map_err(|error| {
                        OpenAiError::source("failed to refresh model credentials", error)
                    })?
            {
                refreshed = true;
                continue;
            }
            return Err(error);
        }
    }

    /// Returns when a rate limited or unavailable request may be retried.
    fn recovery(&self, status: StatusCode, headers: &HeaderMap) -> Recovery {
        let retry_after = headers
            .get(header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok());
        match (status, retry_after, self.clock) {
            (
                StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE,
                Some(retry_after),
                Some(now),
            ) => crate::retry_after(retry_after, now()).map_or(Recovery::Unknown, Recovery::At),
            _ => Recovery::Unknown,
        }
    }
}

fn request_headers(
    mut headers: HeaderMap,
    scope: RequestScope,
    streaming: bool,
) -> Result<HeaderMap, OpenAiError> {
    match scope.service {
        Service::Api => {}
        Service::ChatGpt => {
            headers.insert("session-id", session_id(scope.agent_id)?);
        }
        Service::Codex => {
            let session = session_id(scope.agent_id)?;
            headers.insert("session-id", session.clone());
            headers.insert("thread-id", session.clone());
            headers.insert("x-client-request-id", session);
            headers.insert("originator", header::HeaderValue::from_static("fleet"));
            headers.insert(
                "x-codex-beta-features",
                header::HeaderValue::from_static("remote_compaction_v2"),
            );
        }
    }
    headers.insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/json"),
    );
    headers.insert(
        header::ACCEPT,
        header::HeaderValue::from_static(if streaming {
            "text/event-stream"
        } else {
            "application/json"
        }),
    );
    Ok(headers)
}

fn session_id(agent: AgentId) -> Result<header::HeaderValue, OpenAiError> {
    header::HeaderValue::from_str(&agent.to_string())
        .map_err(|error| OpenAiError::source("invalid session ID", error))
}

fn api_error(
    detail: api::ApiError,
    status: Option<StatusCode>,
    request_id: Option<String>,
    usage: Option<api::Usage>,
    scope: RequestScope,
    recovery: Recovery,
) -> OpenAiError {
    let kind = detail.kind(scope.continuation, scope.compaction);
    let recovery = match scope.service {
        Service::ChatGpt => detail.subscription_recovery(recovery),
        Service::Api | Service::Codex => recovery,
    };
    let message = match (scope.service, detail.param, detail.message) {
        (Service::ChatGpt, Some(param), Some(message)) => Some(format!("{param}: {message}")),
        (Service::ChatGpt, Some(param), None) => Some(format!("parameter {param}")),
        (_, _, message) => message,
    };
    OpenAiError::api(
        status,
        detail.code,
        message,
        request_id,
        usage.map(Into::into),
        kind,
        recovery,
    )
}

/// Returns whether a response rejected the request's credentials.
///
/// A 403 does so only when it asks for a Bearer token, as when the token lacks scopes.
fn rejected(status: StatusCode, challenge: Option<&str>) -> bool {
    status == StatusCode::UNAUTHORIZED
        || status == StatusCode::FORBIDDEN && challenge.is_some_and(bearer)
}

/// Returns whether a `WWW-Authenticate` value has a Bearer challenge.
///
/// Its items are separated by commas outside quoted strings. A challenge starts with a scheme,
/// while parameters contain `=`.
fn bearer(challenge: &str) -> bool {
    let mut items = Vec::new();
    let (mut start, mut quoted, mut escaped) = (0, false, false);
    for (index, character) in challenge.char_indices() {
        match character {
            _ if escaped => escaped = false,
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            ',' if !quoted => {
                items.push(challenge.get(start..index).unwrap_or_default());
                start = index.saturating_add(1);
            }
            _ => {}
        }
    }
    items.push(challenge.get(start..).unwrap_or_default());
    items.into_iter().any(|item| {
        item.trim_start_matches([' ', '\t'])
            .split([' ', '\t'])
            .next()
            .is_some_and(|scheme| scheme.eq_ignore_ascii_case("bearer"))
    })
}

/// Joins a response's `WWW-Authenticate` values unless one is not UTF-8.
fn challenge(headers: &HeaderMap) -> Option<String> {
    let values = headers
        .get_all(header::WWW_AUTHENTICATE)
        .iter()
        .map(|value| str::from_utf8(value.as_bytes()).ok())
        .collect::<Option<Vec<_>>>()?;
    (!values.is_empty()).then(|| values.join(", "))
}

fn request_id<T>(response: &Response<T>) -> Option<String> {
    response
        .headers()
        .get("x-request-id")
        .and_then(|id| id.to_str().ok())
        .map(str::to_owned)
}

async fn read_body<E: core::error::Error + Send + Sync + 'static>(
    body: impl Stream<Item = Result<Bytes, E>>,
    limit: usize,
) -> Result<Vec<u8>, OpenAiError> {
    let mut body = core::pin::pin!(body);
    let mut bytes = Vec::new();
    while let Some(chunk) = body.next().await {
        let mut chunk = chunk
            .map_err(|error| OpenAiError::source("failed to read model response body", error))?;
        chunk.truncate(limit.saturating_sub(bytes.len()));
        bytes.extend_from_slice(&chunk);
        if bytes.len() == limit {
            break;
        }
    }
    Ok(bytes)
}
