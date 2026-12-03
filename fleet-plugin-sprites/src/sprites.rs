use crate::{WorkspacesError, WorkspacesErrorKind, bindings, config::HOME};
use bindings::{
    fleet::providers::credentials,
    wasi::http::{
        client,
        types::{ErrorCode, Fields, Method, Request as HttpRequest, RequestOptions, Scheme},
    },
};
use futures_util::future;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC};
use wit_bindgen::{FutureReader, StreamReader, StreamResult};

/// The connection holding the Sprites API key.
pub const CONNECTION: &str = "sprites";
pub const AUTHORITY: &str = "api.sprites.dev";
const QUERY: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');
const SECOND: u64 = 1_000_000_000;

/// A sprite hosting workspaces.
pub struct Sprite {
    name: String,
}

struct Request {
    method: Method,
    path: String,
    content_type: Option<&'static str>,
    body: Vec<u8>,
    timeouts: Option<Timeouts>,
}

struct Timeouts {
    first_byte: u64,
    between_bytes: u64,
}

struct Response {
    status: u16,
    challenge: Option<String>,
    body: StreamReader<u8>,
    trailers: FutureReader<Result<Option<Fields>, ErrorCode>>,
}

impl Sprite {
    pub const fn new(name: String) -> Self {
        Self { name }
    }

    /// Creates the sprite unless it already exists.
    pub async fn create(&self) -> Result<(), WorkspacesError> {
        let body = serde_json::json!({
            "name": self.name,
        });
        let request = Request::new(Method::Post, "/v1/sprites".into())
            .with_body("application/json", body.to_string().into_bytes());
        let response = send(&request).await?;
        if matches!(response.status, 200 | 201) {
            return Ok(());
        }
        let error = response
            .failure(&format!("create sprite {}", self.name))
            .await;
        if self.exists().await? {
            Ok(())
        } else {
            Err(error)
        }
    }

    /// Deletes the sprite unless it does not exist.
    pub async fn delete(&self) -> Result<(), WorkspacesError> {
        let response = send(&Request::new(Method::Delete, self.path())).await?;
        match response.status {
            200 | 202 | 204 | 404 => Ok(()),
            _ => Err(response
                .failure(&format!("delete sprite {}", self.name))
                .await),
        }
    }

    pub async fn read(&self, path: &str, limit: u64) -> Result<Vec<u8>, WorkspacesError> {
        let query = query(&[("path", path), ("workingDir", HOME)]);
        let request = Request::new(Method::Get, format!("{}/fs/read?{query}", self.path()));
        let response = send(&request).await?;
        match response.status {
            200 => {
                let limit = usize::try_from(limit).unwrap_or(usize::MAX);
                let bytes = response.read(limit).await?;
                if bytes.len() > limit {
                    return Err(crate::error(
                        WorkspacesErrorKind::FileTooLarge,
                        format!("{path} exceeds the read limit"),
                    ));
                }
                Ok(bytes)
            }
            404 => Err(self.missing(WorkspacesErrorKind::FileNotFound, path).await),
            _ => Err(response.failure(&format!("read {path}")).await),
        }
    }

    pub async fn write(
        &self,
        path: &str,
        content: Vec<u8>,
        create_parents: bool,
    ) -> Result<(), WorkspacesError> {
        let mkdir = if create_parents { "true" } else { "false" };
        let query = query(&[("path", path), ("workingDir", HOME), ("mkdir", mkdir)]);
        let request = Request::new(Method::Put, format!("{}/fs/write?{query}", self.path()))
            .with_body("application/octet-stream", content);
        let response = send(&request).await?;
        match response.status {
            200 => Ok(()),
            404 => Err(self.missing(WorkspacesErrorKind::FileNotFound, path).await),
            _ => Err(response.failure(&format!("write {path}")).await),
        }
    }

    pub async fn rename(&self, source: &str, dest: &str) -> Result<(), WorkspacesError> {
        let body = serde_json::json!({
            "source": source,
            "dest": dest,
            "workingDir": HOME,
            "asRoot": false,
        });
        let request = Request::new(Method::Post, format!("{}/fs/rename", self.path()))
            .with_body("application/json", body.to_string().into_bytes());
        let response = send(&request).await?;
        match response.status {
            200 => Ok(()),
            404 => Err(self
                .missing(WorkspacesErrorKind::FileNotFound, source)
                .await),
            _ => Err(response.failure(&format!("rename {source}")).await),
        }
    }

    /// Runs the command wrapper and returns its multiplexed output.
    pub async fn exec(&self, input: Vec<u8>, timeout_ms: u64) -> Result<Vec<u8>, WorkspacesError> {
        let path = format!("{}/exec?{}", self.path(), crate::exec::query());
        let mut request =
            Request::new(Method::Post, path).with_body("application/octet-stream", input);
        request.timeouts = Some(Timeouts {
            first_byte: timeout_ms
                .saturating_mul(1_000_000)
                .saturating_add(60 * SECOND),
            between_bytes: 60 * SECOND,
        });
        let response = send(&request).await?;
        match response.status {
            200 => response.read(usize::MAX).await,
            404 => Err(self.missing(WorkspacesErrorKind::Other, "command").await),
            _ => Err(response.failure("run command").await),
        }
    }

    async fn exists(&self) -> Result<bool, WorkspacesError> {
        let response = send(&Request::new(Method::Get, self.path())).await?;
        match response.status {
            200 => Ok(true),
            404 => Ok(false),
            _ => Err(response.failure(&format!("get sprite {}", self.name)).await),
        }
    }

    async fn missing(&self, kind: WorkspacesErrorKind, target: &str) -> WorkspacesError {
        match self.exists().await {
            Ok(true) => crate::error(
                kind,
                format!("{target} was not found on sprite {}", self.name),
            ),
            Ok(false) => crate::error(
                WorkspacesErrorKind::NotFound,
                format!("sprite {} was not found", self.name),
            ),
            Err(error) => error,
        }
    }

    fn path(&self) -> String {
        format!("/v1/sprites/{}", self.name)
    }
}

impl Request {
    const fn new(method: Method, path: String) -> Self {
        Self {
            method,
            path,
            content_type: None,
            body: Vec::new(),
            timeouts: None,
        }
    }

    fn with_body(mut self, content_type: &'static str, body: Vec<u8>) -> Self {
        self.content_type = Some(content_type);
        self.body = body;
        self
    }
}

impl Response {
    /// Reads the body, stopping once it exceeds the limit.
    async fn read(self, limit: usize) -> Result<Vec<u8>, WorkspacesError> {
        let Self {
            status: _,
            challenge: _,
            mut body,
            trailers,
        } = self;
        let mut bytes = Vec::new();
        loop {
            let (status, chunk) = body.read(Vec::with_capacity(16 * 1024)).await;
            bytes.extend(chunk);
            if bytes.len() > limit {
                return Ok(bytes);
            }
            if matches!(status, StreamResult::Dropped) {
                break;
            }
        }
        drop(body);
        trailers.await.map_err(|error| {
            crate::error(
                WorkspacesErrorKind::Other,
                format!("could not read Sprites response: {error}"),
            )
        })?;
        Ok(bytes)
    }

    async fn failure(self, operation: &str) -> WorkspacesError {
        let status = self.status;
        let message = match self.read(4096).await {
            Ok(body) => String::from_utf8_lossy(&body).trim().to_owned(),
            Err(error) => error.message,
        };
        crate::error(
            WorkspacesErrorKind::Other,
            format!("could not {operation}: Sprites returned HTTP {status}: {message}"),
        )
    }
}

pub fn query(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(name, value)| {
            format!(
                "{name}={}",
                percent_encoding::utf8_percent_encode(value, QUERY),
            )
        })
        .collect::<Vec<_>>()
        .join("&")
}

async fn send(request: &Request) -> Result<Response, WorkspacesError> {
    let key = key().await?;
    let mut response = send_with(request, &key).await?;
    if !rejected(response.status, response.challenge.as_deref()) {
        return Ok(response);
    }
    if credentials::reject(CONNECTION.into(), Some(key), response.challenge.take())
        .await
        .map_err(other)?
    {
        drop(response);
        response = send_with(request, &self::key().await?).await?;
    }
    if response.status == 401 {
        return Err(crate::error(
            WorkspacesErrorKind::Other,
            "Sprites rejected the API key",
        ));
    }
    Ok(response)
}

async fn key() -> Result<String, WorkspacesError> {
    crate::authentication::credential(CONNECTION)
        .await?
        .ok_or_else(|| crate::error(WorkspacesErrorKind::Other, "Sprites is not signed in"))
}

async fn send_with(request: &Request, key: &str) -> Result<Response, WorkspacesError> {
    let mut headers = vec![(
        "authorization".to_owned(),
        format!("Bearer {key}").into_bytes(),
    )];
    if let Some(content_type) = request.content_type {
        headers.push(("content-type".to_owned(), content_type.as_bytes().to_vec()));
    }
    let headers = Fields::from_list(&headers).map_err(|error| {
        crate::error(
            WorkspacesErrorKind::Other,
            format!("invalid Sprites request headers: {error}"),
        )
    })?;
    let options = request.timeouts.as_ref().map(|timeouts| {
        let options = RequestOptions::new();
        options
            .set_first_byte_timeout(Some(timeouts.first_byte))
            .and_then(|()| options.set_between_bytes_timeout(Some(timeouts.between_bytes)))
            .map(|()| options)
    });
    let options = options.transpose().map_err(|error| {
        crate::error(
            WorkspacesErrorKind::Other,
            format!("invalid Sprites request timeout: {error}"),
        )
    })?;
    let (mut writer, contents) = bindings::wit_stream::new();
    let (_, trailers) = bindings::wit_future::new(|| Ok(None));
    let (http, _) = HttpRequest::new(headers, Some(contents), trailers, options);
    http.set_method(&request.method).expect("method is valid");
    http.set_scheme(Some(&Scheme::Https))
        .expect("scheme is valid");
    http.set_authority(Some(AUTHORITY))
        .expect("authority is valid");
    http.set_path_with_query(Some(&request.path))
        .expect("path is encoded");
    let body = request.body.clone();
    let ((), response) = future::join(
        async move {
            writer.write_all(body).await;
            drop(writer);
        },
        client::send(http),
    )
    .await;
    let response = response.map_err(|error| {
        crate::error(
            WorkspacesErrorKind::Other,
            format!("could not reach Sprites: {error}"),
        )
    })?;
    let status = response.get_status_code();
    let challenge = challenge(response.get_headers().get("www-authenticate"));
    let (_, result) = bindings::wit_future::new(|| Ok(()));
    let (body, trailers) = bindings::wasi::http::types::Response::consume_body(response, result);
    Ok(Response {
        status,
        challenge,
        body,
        trailers,
    })
}

/// Returns whether a response rejected the request's credentials.
///
/// A 403 does so only when it asks for a Bearer token, as when the token lacks scopes.
fn rejected(status: u16, challenge: Option<&str>) -> bool {
    status == 401 || status == 403 && challenge.is_some_and(bearer)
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

/// Joins `WWW-Authenticate` values unless one is not UTF-8.
fn challenge(values: Vec<Vec<u8>>) -> Option<String> {
    let values = values
        .into_iter()
        .map(|value| String::from_utf8(value).ok())
        .collect::<Option<Vec<_>>>()?;
    (!values.is_empty()).then(|| values.join(", "))
}

fn other(message: String) -> WorkspacesError {
    crate::error(WorkspacesErrorKind::Other, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_encodes_reserved_characters() {
        let query = query(&[("path", "/home/sprite/a b&c=d+é"), ("mkdir", "true")]);

        assert_eq!(
            query,
            "path=%2Fhome%2Fsprite%2Fa%20b%26c%3Dd%2B%C3%A9&mkdir=true",
        );
    }

    #[test]
    fn challenges_join_header_values() {
        let cases: [(&[&[u8]], _); 4] = [
            (&[], None),
            (&[b"Bearer"], Some("Bearer")),
            (
                &[b"Basic realm=\"files\"", b"Bearer scope=\"files\""],
                Some("Basic realm=\"files\", Bearer scope=\"files\""),
            ),
            (&[b"Bearer", b"Bearer realm=\"\xff\""], None),
        ];

        for (values, expected) in cases {
            let values = values.iter().map(|value| value.to_vec()).collect();
            assert_eq!(challenge(values).as_deref(), expected);
        }
    }

    #[test]
    fn rejections_are_401s_and_403s_asking_for_bearer_tokens() {
        let insufficient = "Bearer error=\"insufficient_scope\", scope=\"files\"";
        let cases = [
            (401, None, true),
            (401, Some("Basic realm=\"files\""), true),
            (403, Some(insufficient), true),
            (
                403,
                Some("Basic realm=\"files\", bearer scope=\"files\""),
                true,
            ),
            (
                403,
                Some("Basic realm=\"a, b\", Bearer scope=\"files\""),
                true,
            ),
            (403, Some("Basic realm=\"bearer\""), false),
            (403, Some("Basic realm=\"files, bearer x\""), false),
            (403, None, false),
            (404, Some(insufficient), false),
        ];

        for (status, challenge, expected) in cases {
            assert_eq!(
                rejected(status, challenge),
                expected,
                "{status} {challenge:?}"
            );
        }
    }
}
