//! Sends JSON-RPC requests to an MCP endpoint over HTTP.

use crate::{
    rpc::{self, Message, Reply, RpcError},
    sse::Decoder,
};
use bytes::Bytes;
use core::{
    fmt, mem,
    pin::pin,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};
use fleet_models::{Credentials, Http};
use futures_util::{
    Stream, StreamExt as _,
    future::{self, Either},
};
use http::{HeaderMap, HeaderName, HeaderValue, Method, Request, StatusCode, Uri, header};
use serde_json::{Map, Value};

/// The most bytes read from a response that is not successful.
const ERROR_LIMIT: usize = 64 * 1024;
/// The most characters of such a response kept in an error message.
const MESSAGE_LIMIT: usize = 1024;

/// Waits for time to pass.
pub trait Timer {
    /// Completes once the duration has elapsed.
    fn sleep(&self, duration: Duration) -> impl Future<Output = ()> + Send;
}

/// A client of one MCP endpoint.
pub struct Client<H, C, T> {
    http: H,
    credentials: C,
    timer: T,
    endpoint: Uri,
    timeout: Duration,
    ids: AtomicU64,
}

/// A request to send.
pub struct Call<'a> {
    /// The JSON-RPC method.
    pub method: &'static str,
    /// The value of the `Mcp-Name` header.
    pub name: Option<&'a str>,
    /// The parameters, without `_meta`.
    pub params: Map<String, Value>,
    /// Headers mirroring arguments.
    pub headers: &'a [(String, String)],
    /// The most bytes of the response to read.
    pub limit: usize,
    /// Whether the request declares the Tasks extension.
    pub tasks: bool,
}

/// A reply, the bytes read to receive it and the credential the request carried.
#[derive(Debug)]
pub struct Received {
    pub reply: Reply,
    pub size: usize,
    pub authorization: Option<HeaderValue>,
}

/// An error communicating with the server.
#[derive(Debug)]
pub enum Error {
    /// The server needs credentials that the connection does not have.
    SignIn,
    /// The server refused the request.
    Forbidden(String),
    /// The endpoint does not serve this revision of MCP.
    Unsupported(String),
    /// The server needs client capabilities this client does not support.
    Capabilities(Vec<String>),
    /// The server is overloaded or failing.
    Unavailable {
        status: StatusCode,
        retry_after: Option<String>,
        message: String,
    },
    /// The server rejected the request with another HTTP status.
    Status { status: StatusCode, message: String },
    /// A JSON-RPC error that the operation does not handle.
    Rpc(RpcError),
    /// The call may have run before, and the tool's definition does not allow running it again.
    UnsafeToRetry,
    /// The server rejected mirrored headers again after the tools were listed again.
    HeaderMismatch(RpcError),
    /// The tool list has more pages than the limit.
    TooManyPages(usize),
    /// A response exceeds the size limit.
    TooLarge(usize),
    /// The pages of the tool list exceed the size limit together.
    ListTooLarge(usize),
    /// The server did not answer within the time limit.
    Timeout(Duration),
    /// The response stream ended before the response.
    Ended,
    /// The server sent something that is not valid for this revision.
    Malformed(String),
    /// The request could not be sent.
    Send(Box<dyn core::error::Error + Send + Sync>),
    /// The response could not be read.
    Receive(Box<dyn core::error::Error + Send + Sync>),
    /// The credentials could not be obtained or reported.
    Credentials(Box<dyn core::error::Error + Send + Sync>),
    /// The request could not be built.
    Request(Box<dyn core::error::Error + Send + Sync>),
}

enum Exchange {
    Received(Reply, usize),
    Rejected {
        status: StatusCode,
        challenge: Option<String>,
        message: String,
    },
}

impl<H, C, T> Client<H, C, T> {
    /// Creates a client whose requests are numbered from `first_id`.
    pub const fn new(
        http: H,
        credentials: C,
        timer: T,
        endpoint: Uri,
        timeout: Duration,
        first_id: u64,
    ) -> Self {
        Self {
            http,
            credentials,
            timer,
            endpoint,
            timeout,
            ids: AtomicU64::new(first_id),
        }
    }
}

impl<H, C, T> Client<H, C, T>
where
    H: Http + Sync,
    C: Credentials + Sync,
    T: Timer + Sync,
{
    /// Waits for time to pass.
    pub async fn sleep(&self, duration: Duration) {
        self.timer.sleep(duration).await;
    }

    /// Sends a request and returns its reply.
    ///
    /// Each rejected credential is reported. The request is sent once more when the first
    /// report renews the credentials.
    pub async fn send(&self, call: &Call<'_>) -> Result<Received, Error> {
        let mut retried = false;
        loop {
            let credentials = self
                .credentials
                .get()
                .await
                .map_err(|error| Error::Credentials(Box::new(error)))?;
            let id = self.ids.fetch_add(1, Ordering::Relaxed);
            let request = request(&self.endpoint, call, id, &credentials)?;
            let exchange = pin!(self.exchange(request, id, call.limit));
            let timeout = pin!(self.timer.sleep(self.timeout));
            let exchange = match future::select(exchange, timeout).await {
                Either::Left((exchange, _)) => exchange?,
                Either::Right(((), _)) => return Err(Error::Timeout(self.timeout)),
            };
            let (status, challenge, message) = match exchange {
                Exchange::Received(reply, size) => {
                    return Ok(Received {
                        reply,
                        size,
                        authorization: credentials.get(header::AUTHORIZATION).cloned(),
                    });
                }
                Exchange::Rejected {
                    status,
                    challenge,
                    message,
                } => (status, challenge, message),
            };
            let renewed = self
                .credentials
                .refresh(&credentials, challenge.as_deref())
                .await
                .map_err(|error| Error::Credentials(Box::new(error)))?;
            if renewed && !mem::replace(&mut retried, true) {
                continue;
            }
            return Err(if status == StatusCode::UNAUTHORIZED {
                Error::SignIn
            } else {
                Error::Forbidden(message)
            });
        }
    }

    async fn exchange(
        &self,
        request: Request<Bytes>,
        id: u64,
        limit: usize,
    ) -> Result<Exchange, Error> {
        let response = self
            .http
            .send(request)
            .await
            .map_err(|error| Error::Send(Box::new(error)))?;
        let (parts, body) = response.into_parts();
        if parts.status.is_success() {
            return match media_type(&parts.headers).as_deref() {
                Some("application/json") => {
                    let body = read(body, limit).await?;
                    let message = serde_json::from_slice(&body).map_err(|error| {
                        Error::Malformed(format!("the response is not JSON: {error}"))
                    })?;
                    let reply = received(message, id)?.ok_or_else(|| {
                        Error::Malformed("the response does not answer the request".into())
                    })?;
                    Ok(Exchange::Received(reply, body.len()))
                }
                Some("text/event-stream") => events(body, id, limit).await,
                media_type => Err(Error::Unsupported(format!(
                    "it answered HTTP {} with {}",
                    parts.status,
                    media_type.unwrap_or("no content type"),
                ))),
            };
        }
        let challenge = challenge(&parts.headers);
        let retry_after = parts
            .headers
            .get(header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let body = read_prefix(body, ERROR_LIMIT).await;
        failure(parts.status, challenge, retry_after, &body, id)
    }
}

/// Builds the HTTP request for a call.
fn request(
    endpoint: &Uri,
    call: &Call<'_>,
    id: u64,
    credentials: &HeaderMap,
) -> Result<Request<Bytes>, Error> {
    let body = rpc::request(id, call.method, call.params.clone(), call.tasks).to_string();
    let length = HeaderValue::from(body.len());
    let mut request = Request::new(Bytes::from(body));
    *request.method_mut() = Method::POST;
    *request.uri_mut() = endpoint.clone();
    let headers = request.headers_mut();
    headers.clone_from(credentials);
    let fixed = [
        ("content-type", "application/json"),
        ("accept", "application/json, text/event-stream"),
        ("mcp-protocol-version", rpc::PROTOCOL_VERSION),
        ("mcp-method", call.method),
    ];
    for (name, value) in fixed {
        headers.insert(name, HeaderValue::from_static(value));
    }
    headers.insert(header::CONTENT_LENGTH, length);
    let name = call
        .name
        .map(|name| ("mcp-name", crate::headers::encode(name)));
    for (name, value) in name.into_iter().chain(
        call.headers
            .iter()
            .map(|(name, value)| (name.as_str(), value.clone())),
    ) {
        let name = HeaderName::try_from(name).map_err(|error| Error::Request(Box::new(error)))?;
        let value =
            HeaderValue::try_from(value).map_err(|error| Error::Request(Box::new(error)))?;
        headers.insert(name, value);
    }
    Ok(request)
}

/// Classifies a response that was not successful.
fn failure(
    status: StatusCode,
    challenge: Option<String>,
    retry_after: Option<String>,
    body: &[u8],
    id: u64,
) -> Result<Exchange, Error> {
    let error = serde_json::from_slice(body)
        .ok()
        .and_then(|message| rpc::message(message, id).ok())
        .and_then(|message| match message {
            Message::Reply(Reply::Error(error)) => Some(error),
            _ => None,
        });
    let message = error.as_ref().map_or_else(
        || {
            let text = String::from_utf8_lossy(body);
            let text = text.trim();
            match text.char_indices().nth(MESSAGE_LIMIT) {
                Some((end, _)) => format!("{}…", text.get(..end).unwrap_or(text)),
                None => text.to_owned(),
            }
        },
        ToString::to_string,
    );
    if rejected(status, challenge.as_deref()) {
        return Ok(Exchange::Rejected {
            status,
            challenge,
            message,
        });
    }
    match (status, error) {
        (StatusCode::FORBIDDEN, _) => Err(Error::Forbidden(message)),
        (
            StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_EARLY | StatusCode::TOO_MANY_REQUESTS,
            _,
        ) => Err(Error::Unavailable {
            status,
            retry_after,
            message,
        }),
        _ if status.is_server_error() => Err(Error::Unavailable {
            status,
            retry_after,
            message,
        }),
        (_, Some(error)) if status.is_client_error() => {
            Ok(Exchange::Received(Reply::Error(error), body.len()))
        }
        (
            StatusCode::BAD_REQUEST
            | StatusCode::NOT_FOUND
            | StatusCode::METHOD_NOT_ALLOWED
            | StatusCode::NOT_ACCEPTABLE
            | StatusCode::UNSUPPORTED_MEDIA_TYPE,
            _,
        ) => Err(Error::Unsupported(format!(
            "it answered HTTP {status} without a JSON-RPC error"
        ))),
        _ => Err(Error::Status { status, message }),
    }
}

/// Returns the reply a message carries, or none for a message to pass over.
fn received(message: Value, id: u64) -> Result<Option<Reply>, Error> {
    match rpc::message(message, id).map_err(|error| Error::Malformed(error.to_string()))? {
        Message::Reply(reply) => Ok(Some(reply)),
        Message::Notification | Message::Unrelated => Ok(None),
        Message::Request(method) => Err(Error::Unsupported(format!(
            "it sent a {method} request, which this revision does not allow"
        ))),
    }
}

/// Reads server-sent events until the reply to request `id`.
async fn events<E: core::error::Error + Send + Sync + 'static>(
    body: impl Stream<Item = Result<Bytes, E>>,
    id: u64,
    limit: usize,
) -> Result<Exchange, Error> {
    let mut body = pin!(body);
    let mut decoder = Decoder::default();
    let mut size = 0_usize;
    while let Some(chunk) = body.next().await {
        let chunk = chunk.map_err(|error| Error::Receive(Box::new(error)))?;
        size = size.saturating_add(chunk.len());
        if size > limit {
            return Err(Error::TooLarge(limit));
        }
        for data in decoder.decode(&chunk) {
            if data.is_empty() {
                continue;
            }
            let message = serde_json::from_str(&data).map_err(|error| {
                Error::Malformed(format!("an event is not a JSON-RPC message: {error}"))
            })?;
            if let Some(reply) = received(message, id)? {
                return Ok(Exchange::Received(reply, size));
            }
        }
    }
    Err(Error::Ended)
}

/// Reads a body, failing once it exceeds the limit.
async fn read<E: core::error::Error + Send + Sync + 'static>(
    body: impl Stream<Item = Result<Bytes, E>>,
    limit: usize,
) -> Result<Vec<u8>, Error> {
    let mut body = pin!(body);
    let mut bytes = Vec::new();
    while let Some(chunk) = body.next().await {
        let chunk = chunk.map_err(|error| Error::Receive(Box::new(error)))?;
        if chunk.len() > limit.saturating_sub(bytes.len()) {
            return Err(Error::TooLarge(limit));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

/// Reads at most `limit` bytes of a body, stopping early when it fails.
async fn read_prefix<E>(body: impl Stream<Item = Result<Bytes, E>>, limit: usize) -> Vec<u8> {
    let mut body = pin!(body);
    let mut bytes = Vec::new();
    while bytes.len() < limit {
        let Some(Ok(chunk)) = body.next().await else {
            break;
        };
        let end = chunk.len().min(limit.saturating_sub(bytes.len()));
        bytes.extend_from_slice(chunk.get(..end).unwrap_or_default());
    }
    bytes
}

/// Returns the media type of a response, in lowercase.
fn media_type(headers: &HeaderMap) -> Option<String> {
    let value = headers.get(header::CONTENT_TYPE)?.to_str().ok()?;
    let media_type = value.split(';').next().unwrap_or_default().trim();
    Some(media_type.to_ascii_lowercase())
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

impl Error {
    /// Returns the error for a JSON-RPC error that any method may receive.
    pub fn protocol(error: RpcError) -> Self {
        match error.code {
            rpc::METHOD_NOT_FOUND => Self::Unsupported(format!("{error}")),
            rpc::UNSUPPORTED_VERSION => {
                let versions = error.supported_versions();
                Self::Unsupported(if versions.is_empty() {
                    format!("{error}")
                } else {
                    format!("it supports {}", versions.join(", "))
                })
            }
            rpc::MISSING_CAPABILITY => Self::Capabilities(
                error
                    .required_capabilities()
                    .into_iter()
                    .map(str::to_owned)
                    .collect(),
            ),
            _ => Self::Rpc(error),
        }
    }

    /// Returns whether repeating the operation would fail the same way until a person acts.
    pub const fn is_rejection(&self) -> bool {
        match self {
            Self::SignIn
            | Self::Forbidden(_)
            | Self::Unsupported(_)
            | Self::Capabilities(_)
            | Self::Status { .. }
            | Self::HeaderMismatch(_)
            | Self::TooManyPages(_)
            | Self::TooLarge(_)
            | Self::ListTooLarge(_) => true,
            Self::Rpc(error) => matches!(
                error.code,
                rpc::PARSE_ERROR | rpc::INVALID_REQUEST | rpc::INVALID_PARAMS
            ),
            _ => false,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SignIn => write!(
                f,
                "the server requires signing in. Sign in to this provider's `{}` connection in Fleet",
                crate::authentication::CONNECTION,
            ),
            Self::Forbidden(message) => {
                f.write_str("the server refused the request")?;
                if !message.is_empty() {
                    write!(f, ": {message}")?;
                }
                Ok(())
            }
            Self::Unsupported(detail) => write!(
                f,
                "the server does not support MCP {} at this URL: {detail}",
                rpc::PROTOCOL_VERSION,
            ),
            Self::Capabilities(capabilities) => write!(
                f,
                "the server requires client capabilities Fleet does not support yet: {}",
                capabilities.join(", "),
            ),
            Self::Unavailable {
                status,
                retry_after,
                message,
            } => {
                write!(f, "the server answered HTTP {status}")?;
                if let Some(retry_after) = retry_after {
                    write!(f, " with Retry-After {retry_after}")?;
                }
                if !message.is_empty() {
                    write!(f, ": {message}")?;
                }
                Ok(())
            }
            Self::Status { status, message } => {
                write!(f, "the server answered HTTP {status}")?;
                if !message.is_empty() {
                    write!(f, ": {message}")?;
                }
                Ok(())
            }
            Self::Rpc(error) => write!(f, "the server answered with an error: {error}"),
            Self::UnsafeToRetry => f.write_str(
                "the call may already have run, and only tools whose trusted annotations mark them read-only or idempotent are run again",
            ),
            Self::HeaderMismatch(error) => write!(
                f,
                "the server rejected the mirrored headers again after the tools were listed again: {error}",
            ),
            Self::TooManyPages(limit) => write!(f, "the tool list has more than {limit} pages"),
            Self::TooLarge(limit) => write!(f, "the response exceeds {limit} bytes"),
            Self::ListTooLarge(limit) => write!(f, "the tool list exceeds {limit} bytes"),
            Self::Timeout(timeout) => write!(
                f,
                "the server did not respond within {} seconds",
                timeout.as_secs()
            ),
            Self::Ended => f.write_str("the response stream ended before the response"),
            Self::Malformed(detail) => write!(f, "the server sent an invalid response: {detail}"),
            Self::Send(_) => f.write_str("could not send the request"),
            Self::Receive(_) => f.write_str("could not read the response"),
            Self::Credentials(_) => f.write_str("could not get the connection's credentials"),
            Self::Request(_) => f.write_str("could not build the request"),
        }
    }
}

impl core::error::Error for Error {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::Send(error)
            | Self::Receive(error)
            | Self::Credentials(error)
            | Self::Request(error) => Some(error.as_ref()),
            _ => None,
        }
    }
}

#[cfg(test)]
pub mod testing {
    //! A scripted server for tests.

    use super::*;
    use futures_util::stream;
    use http::Response;
    use std::{
        io,
        sync::{Arc, Mutex},
    };

    /// Answers requests with scripted responses and records them and the waits of its clients.
    ///
    /// Requests beyond the script are never answered, so they reach the time limit. Waits end at
    /// once and are recorded when first polled, so the time limits of answered requests are not.
    #[derive(Clone, Default)]
    pub struct Script {
        pub responses: Arc<Mutex<Vec<Response<Body>>>>,
        pub requests: Arc<Mutex<Vec<Request<Bytes>>>>,
        pub rejected: Arc<Mutex<Vec<Report>>>,
        pub waits: Arc<Mutex<Vec<Duration>>>,
        pub renew: bool,
    }

    /// The token and challenge of a reported rejection.
    pub type Report = (Option<String>, Option<String>);

    /// The chunks of a scripted response body.
    pub type Body = Vec<io::Result<Bytes>>;

    impl Script {
        pub fn new(responses: impl IntoIterator<Item = Response<Body>>) -> Self {
            let mut responses = responses.into_iter().collect::<Vec<_>>();
            responses.reverse();
            Self {
                responses: Arc::new(Mutex::new(responses)),
                ..Self::default()
            }
        }

        pub fn client(&self) -> Client<Self, Self, Self> {
            Client::new(
                self.clone(),
                self.clone(),
                self.clone(),
                Uri::from_static("https://example.com/mcp?tenant=1"),
                Duration::from_secs(1),
                1,
            )
        }

        /// Returns the bodies of the requests sent.
        pub fn bodies(&self) -> Vec<Value> {
            self.requests
                .lock()
                .unwrap()
                .iter()
                .map(|request| serde_json::from_slice(request.body()).unwrap())
                .collect()
        }
    }

    /// Returns a JSON response.
    pub fn json(status: u16, body: &Value) -> Response<Body> {
        Response::builder()
            .status(status)
            .header("content-type", "application/json")
            .body(vec![Ok(Bytes::from(body.to_string()))])
            .unwrap()
    }

    /// Returns a successful JSON-RPC response to request `id`.
    pub fn result(id: u64, result: &Value) -> Response<Body> {
        json(
            200,
            &serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        )
    }

    /// Returns a JSON-RPC error response to request `id`.
    pub fn error(status: u16, id: u64, code: i64, message: &str) -> Response<Body> {
        let error = serde_json::json!({ "code": code, "message": message });
        json(
            status,
            &serde_json::json!({ "jsonrpc": "2.0", "id": id, "error": error }),
        )
    }

    impl Http for Script {
        type Error = io::Error;
        type Body = stream::Iter<std::vec::IntoIter<Result<Bytes, io::Error>>>;

        fn send(
            &self,
            request: Request<Bytes>,
        ) -> impl Future<Output = Result<http::Response<Self::Body>, Self::Error>> + Send {
            self.requests.lock().unwrap().push(request);
            let response = self.responses.lock().unwrap().pop();
            response.map_or_else(
                || Either::Right(future::pending()),
                |response| Either::Left(future::ready(Ok(response.map(stream::iter)))),
            )
        }
    }

    impl Credentials for Script {
        type Error = io::Error;

        fn get(&self) -> impl Future<Output = Result<HeaderMap, Self::Error>> + Send {
            let mut headers = HeaderMap::new();
            let token = format!("token-{}", self.rejected.lock().unwrap().len());
            headers.insert(
                header::AUTHORIZATION,
                HeaderValue::try_from(format!("Bearer {token}")).unwrap(),
            );
            future::ready(Ok(headers))
        }

        fn refresh(
            &self,
            rejected: &HeaderMap,
            challenge: Option<&str>,
        ) -> impl Future<Output = Result<bool, Self::Error>> + Send {
            let token = rejected
                .get(header::AUTHORIZATION)
                .map(|value| value.to_str().unwrap().to_owned());
            self.rejected
                .lock()
                .unwrap()
                .push((token, challenge.map(str::to_owned)));
            future::ready(Ok(self.renew))
        }
    }

    impl Timer for Script {
        fn sleep(&self, duration: Duration) -> impl Future<Output = ()> + Send {
            let waits = self.waits.clone();
            future::lazy(move |_| waits.lock().unwrap().push(duration))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{testing::*, *};
    use futures_util::FutureExt as _;
    use http::Response;
    use serde_json::json;
    use std::io;

    fn call(headers: &[(String, String)]) -> Call<'_> {
        Call {
            method: "tools/call",
            name: Some("café"),
            params: json!({ "name": "café", "arguments": {} })
                .as_object()
                .unwrap()
                .clone(),
            headers,
            limit: 1024,
            tasks: false,
        }
    }

    fn send(script: &Script, call: &Call<'_>) -> Result<Received, Error> {
        script.client().send(call).now_or_never().unwrap()
    }

    fn event_stream(chunks: &[&str]) -> Response<Body> {
        Response::builder()
            .header("content-type", "Text/Event-Stream; charset=utf-8")
            .body(
                chunks
                    .iter()
                    .map(|chunk| Ok(Bytes::from(chunk.to_string())))
                    .collect(),
            )
            .unwrap()
    }

    #[test]
    fn requests_carry_the_metadata_headers() {
        let script = Script::new([result(1, &json!({}))]);
        let mirrored = [("Mcp-Param-Region".to_owned(), "us-west1".to_owned())];

        send(&script, &call(&mirrored)).unwrap();

        let body = &script.bodies()[0];
        let request = script.requests.lock().unwrap().remove(0);
        assert_eq!(request.method(), Method::POST);
        assert_eq!(request.uri(), "https://example.com/mcp?tenant=1");
        let headers = request
            .headers()
            .iter()
            .map(|(name, value)| format!("{name}: {}", value.to_str().unwrap()))
            .collect::<Vec<_>>();
        assert_eq!(
            headers,
            [
                "authorization: Bearer token-0",
                "content-type: application/json",
                "accept: application/json, text/event-stream",
                "mcp-protocol-version: 2026-07-28",
                "mcp-method: tools/call",
                format!("content-length: {}", request.body().len()).as_str(),
                "mcp-name: =?base64?Y2Fmw6k=?=",
                "mcp-param-region: us-west1",
            ],
        );
        assert_eq!(body["params"]["name"], "café");
    }

    #[test]
    fn event_streams_end_at_the_reply() {
        let script = Script::new([event_stream(&[
            ": keep-alive\n\n",
            "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{}}\n\n",
            "data: {\"jsonrpc\":\"2.0\",\"id\":1,\n",
            "data: \"result\":{\"content\":[]}}\n\n",
            "data: not json\n\n",
        ])]);

        let received = send(&script, &call(&[])).unwrap();

        assert_eq!(
            received.reply,
            Reply::Result(json!({ "content": [] }).as_object().unwrap().clone()),
        );
    }

    #[test]
    fn event_streams_must_contain_the_reply() {
        let ended = Script::new([event_stream(&[
            "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/message\",\"params\":{}}\n\n",
            "data: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n",
        ])]);
        let invalid = Script::new([event_stream(&["data: {\n\n"])]);
        let request = Script::new([event_stream(&[
            "data: {\"jsonrpc\":\"2.0\",\"id\":0,\"method\":\"roots/list\"}\n\n",
        ])]);

        let ended = send(&ended, &call(&[])).unwrap_err();
        let invalid = send(&invalid, &call(&[])).unwrap_err();
        let request = send(&request, &call(&[])).unwrap_err();

        assert!(matches!(ended, Error::Ended), "{ended:?}");
        assert!(matches!(invalid, Error::Malformed(_)), "{invalid:?}");
        assert_eq!(
            request.to_string(),
            "the server does not support MCP 2026-07-28 at this URL: it sent a roots/list request, which this revision does not allow",
        );
    }

    #[test]
    fn responses_are_limited_in_size() {
        let large = json!({ "text": "a".repeat(2000) });
        let json = Script::new([result(1, &large)]);
        let stream = Script::new([event_stream(&[&": ".repeat(600), "\n\n"])]);

        let json = send(&json, &call(&[])).unwrap_err();
        let stream = send(&stream, &call(&[])).unwrap_err();

        assert!(matches!(json, Error::TooLarge(1024)), "{json:?}");
        assert!(matches!(stream, Error::TooLarge(1024)), "{stream:?}");
    }

    #[test]
    fn rejected_credentials_are_reported_and_retried_once() {
        let challenge =
            "Bearer resource_metadata=\"https://example.com/.well-known/oauth-protected-resource\"";
        let insufficient = "Bearer error=\"insufficient_scope\", scope=\"write\"";
        let rejection = |status: u16, challenge: &str, body: Body| {
            Response::builder()
                .status(status)
                .header("www-authenticate", challenge)
                .body(body)
                .unwrap()
        };
        let unauthorized = || rejection(401, challenge, Vec::new());
        let forbidden = || {
            rejection(
                403,
                insufficient,
                vec![Ok(Bytes::from("Missing scope write"))],
            )
        };
        let mut renewed = Script::new([unauthorized(), result(2, &json!({}))]);
        renewed.renew = true;
        let signed_out = Script::new([unauthorized()]);
        let mut scoped = Script::new([unauthorized(), forbidden()]);
        scoped.renew = true;
        let unreadable = Script::new([rejection(
            401,
            challenge,
            vec![Err(io::Error::other("reset"))],
        )]);

        send(&renewed, &call(&[])).unwrap();
        let signed_out_error = send(&signed_out, &call(&[])).unwrap_err();
        let scoped_error = send(&scoped, &call(&[])).unwrap_err();
        let unreadable_error = send(&unreadable, &call(&[])).unwrap_err();

        let report = |token: &str, challenge: &str| {
            (Some(format!("Bearer {token}")), Some(challenge.to_owned()))
        };
        assert_eq!(
            *renewed.rejected.lock().unwrap(),
            [report("token-0", challenge)]
        );
        assert_eq!(
            renewed.requests.lock().unwrap()[1].headers()["authorization"],
            "Bearer token-1"
        );
        assert_eq!(
            signed_out_error.to_string(),
            "the server requires signing in. Sign in to this provider's `server` connection in Fleet",
        );
        assert_eq!(
            *scoped.rejected.lock().unwrap(),
            [
                report("token-0", challenge),
                report("token-1", insufficient)
            ],
        );
        assert_eq!(scoped.requests.lock().unwrap().len(), 2);
        assert_eq!(
            scoped_error.to_string(),
            "the server refused the request: Missing scope write",
        );
        assert_eq!(unreadable.rejected.lock().unwrap().len(), 1);
        assert!(matches!(unreadable_error, Error::SignIn));
    }

    #[test]
    fn challenges_name_bearer_outside_quoted_strings() {
        let cases = [
            ("Bearer", true),
            ("bearer realm=\"files\"", true),
            ("Basic realm=\"files\", Bearer scope=\"files\"", true),
            ("Basic realm=\"Company, Bearer users\"", false),
            ("Basic realm=\"a\\\", Bearer b\"", false),
            ("Basic realm=\"bearer\"", false),
            ("Basic bearer=1", false),
        ];

        for (challenge, expected) in cases {
            assert_eq!(bearer(challenge), expected, "{challenge}");
        }
    }

    #[test]
    fn failures_keep_their_status_when_the_body_fails() {
        let response = Response::builder()
            .status(429)
            .header("retry-after", "7")
            .body(vec![Err(io::Error::other("reset"))])
            .unwrap();

        let error = send(&Script::new([response]), &call(&[])).unwrap_err();

        assert_eq!(
            error.to_string(),
            "the server answered HTTP 429 Too Many Requests with Retry-After 7",
        );
    }

    #[test]
    fn failures_are_classified_by_status_and_body() {
        let rpc_error = |code: i64| {
            json!({ "jsonrpc": "2.0", "id": 1, "error": { "code": code, "message": "Invalid" } })
                .to_string()
        };
        let cases = [
            (403, None, String::new(), "the server refused the request"),
            (
                429,
                Some("30"),
                "Slow down".to_owned(),
                "the server answered HTTP 429 Too Many Requests with Retry-After 30: Slow down",
            ),
            (
                503,
                None,
                rpc_error(-32603),
                "the server answered HTTP 503 Service Unavailable: Invalid (-32603)",
            ),
            (
                404,
                None,
                "Not Found".to_owned(),
                "the server does not support MCP 2026-07-28 at this URL: it answered HTTP 404 Not Found without a JSON-RPC error",
            ),
            (
                400,
                None,
                rpc_error(-32602),
                "the server answered with an error: Invalid (-32602)",
            ),
            (
                409,
                None,
                format!("{}é", "x".repeat(1024)),
                "the server answered HTTP 409 Conflict: xxx",
            ),
        ];

        for (status, retry_after, body, message) in cases {
            let status = StatusCode::from_u16(status).unwrap();
            let result = failure(
                status,
                None,
                retry_after.map(str::to_owned),
                body.as_bytes(),
                1,
            );
            let error = match result {
                Ok(Exchange::Received(Reply::Error(error), _)) => Error::Rpc(error),
                Ok(_) => panic!("expected an error"),
                Err(error) => error,
            };
            let text = error.to_string();
            if status == StatusCode::CONFLICT {
                assert!(text.starts_with(message) && text.ends_with("x…"), "{text}");
                continue;
            }
            assert_eq!(text, message);
        }
    }

    #[test]
    fn successful_responses_must_be_json_or_events() {
        let html = Response::builder()
            .header("content-type", "text/html")
            .body(vec![Ok(Bytes::from("<html>"))])
            .unwrap();
        let accepted = Response::builder().status(202).body(Vec::new()).unwrap();
        let other_id = Script::new([result(7, &json!({}))]);

        for response in [html, accepted] {
            let error = send(&Script::new([response]), &call(&[])).unwrap_err();
            assert!(matches!(error, Error::Unsupported(_)), "{error:?}");
        }
        let error = send(&other_id, &call(&[])).unwrap_err();
        assert_eq!(
            error.to_string(),
            "the server sent an invalid response: the response does not answer the request",
        );
    }

    #[test]
    fn requests_end_at_the_time_limit() {
        let script = Script::new([]);
        let client = Client::new(
            script.clone(),
            script.clone(),
            script.clone(),
            Uri::from_static("https://example.com/mcp"),
            Duration::from_secs(300),
            1,
        );

        let error = client.send(&call(&[])).now_or_never().unwrap().unwrap_err();

        assert_eq!(
            error.to_string(),
            "the server did not respond within 300 seconds"
        );
        assert_eq!(*script.waits.lock().unwrap(), [Duration::from_secs(300)]);
    }

    #[test]
    fn protocol_errors_name_what_is_unsupported() {
        let error = |code: i64, data: Value| RpcError {
            code,
            message: "Unsupported".into(),
            data: Some(data),
        };
        let cases = [
            (
                error(
                    -32022,
                    json!({ "supported": ["2025-06-18", "2025-11-25"], "requested": "2026-07-28" }),
                ),
                "the server does not support MCP 2026-07-28 at this URL: it supports 2025-06-18, 2025-11-25",
            ),
            (
                error(-32601, Value::Null),
                "the server does not support MCP 2026-07-28 at this URL: Unsupported (-32601)",
            ),
            (
                error(
                    -32021,
                    json!({ "requiredCapabilities": { "elicitation": {} } }),
                ),
                "the server requires client capabilities Fleet does not support yet: elicitation",
            ),
            (
                error(-32603, Value::Null),
                "the server answered with an error: Unsupported (-32603)",
            ),
        ];

        for (error, message) in cases {
            let error = Error::protocol(error);
            assert_eq!(error.to_string(), message);
        }
    }
}
