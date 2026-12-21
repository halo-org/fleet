use crate::{
    CapturedCommand, WorkspaceCommand, WorkspaceEvent, WorkspaceExit, WorkspacesError,
    WorkspacesErrorKind, bindings, config::HOME,
};
use bindings::{
    fleet::providers::credentials,
    wasi::http::{
        client,
        types::{ErrorCode, Fields, Method, Request as HttpRequest, RequestOptions, Scheme},
    },
};
use futures_util::future;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC};
use serde_json::{Map, Value};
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
const FILE_TIMEOUT_MS: u64 = 60 * 1000;
/// The longest exec Sprites 2 allows.
const EXEC_TIMEOUT_MS: u64 = 10 * 60 * 1000;
/// The time the wrapper has to report a timed out command before Sprites 2 ends its exec.
const REPORT_MS: u64 = 10 * 1000;
/// The largest exec request body Sprites 2 accepts.
const EXEC_LIMIT: usize = 10 * 1024 * 1024;
/// How file commands report `ENOENT` in the C locale.
const MISSING: &str = ": No such file or directory";

/// A sprite hosting workspaces.
pub struct Sprite {
    name: String,
    api_beta: Option<String>,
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
    /// Returns a sprite using the beta API version, if any.
    pub const fn new(name: String, api_beta: Option<String>) -> Self {
        Self { name, api_beta }
    }

    /// Creates the sprite with the Sprites config unless it already exists.
    pub async fn create(&self, config: Map<String, Value>) -> Result<(), WorkspacesError> {
        let mut body = Map::from_iter([("name".to_owned(), Value::from(self.name.as_str()))]);
        if !config.is_empty() {
            body.insert("config".to_owned(), Value::Object(config));
        }
        let request = Request::new(Method::Post, "/v1/sprites".into()).with_body(
            "application/json",
            Value::Object(body).to_string().into_bytes(),
        );
        let response = self.send(&request).await?;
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
        let response = self
            .send(&Request::new(Method::Delete, self.path()))
            .await?;
        match response.status {
            200 | 202 | 204 | 404 => Ok(()),
            _ => Err(response
                .failure(&format!("delete sprite {}", self.name))
                .await),
        }
    }

    pub async fn read(&self, path: &str, limit: u64) -> Result<Vec<u8>, WorkspacesError> {
        if self.api_beta.is_some() {
            let command = read_command(path, limit);
            let bytes = self.file(&format!("read {path}"), path, command).await?;
            if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > limit {
                return Err(too_large(path));
            }
            return Ok(bytes);
        }
        let query = query(&[("path", path), ("workingDir", HOME)]);
        let request = Request::new(Method::Get, format!("{}/fs/read?{query}", self.path()));
        let response = self.send(&request).await?;
        match response.status {
            200 => {
                let limit = usize::try_from(limit).unwrap_or(usize::MAX);
                let bytes = response.read(limit).await?;
                if bytes.len() > limit {
                    return Err(too_large(path));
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
        if self.api_beta.is_some() {
            let command = write_command(path, content, create_parents);
            self.file(&format!("write {path}"), path, command).await?;
            return Ok(());
        }
        let mkdir = if create_parents { "true" } else { "false" };
        let query = query(&[("path", path), ("workingDir", HOME), ("mkdir", mkdir)]);
        let request = Request::new(Method::Put, format!("{}/fs/write?{query}", self.path()))
            .with_body("application/octet-stream", content);
        let response = self.send(&request).await?;
        match response.status {
            200 => Ok(()),
            404 => Err(self.missing(WorkspacesErrorKind::FileNotFound, path).await),
            _ => Err(response.failure(&format!("write {path}")).await),
        }
    }

    pub async fn rename(&self, source: &str, dest: &str) -> Result<(), WorkspacesError> {
        if self.api_beta.is_some() {
            let command = rename_command(source, dest);
            self.file(&format!("rename {source}"), source, command)
                .await?;
            return Ok(());
        }
        let body = serde_json::json!({
            "source": source,
            "dest": dest,
            "workingDir": HOME,
            "asRoot": false,
        });
        let request = Request::new(Method::Post, format!("{}/fs/rename", self.path()))
            .with_body("application/json", body.to_string().into_bytes());
        let response = self.send(&request).await?;
        match response.status {
            200 => Ok(()),
            404 => Err(self
                .missing(WorkspacesErrorKind::FileNotFound, source)
                .await),
            _ => Err(response.failure(&format!("rename {source}")).await),
        }
    }

    pub async fn provision(
        &self,
        command: WorkspaceCommand,
        limit: u64,
    ) -> Result<Vec<u8>, WorkspacesError> {
        self.send_exec(&self.exec_request(command, HOME, Some(limit))?)
            .await
    }

    pub async fn stream(
        &self,
        command: WorkspaceCommand,
        cwd: &str,
    ) -> Result<StreamReader<Result<WorkspaceEvent, WorkspacesError>>, WorkspacesError> {
        let response = self.start(&self.exec_request(command, cwd, None)?).await?;
        let (mut writer, reader) = bindings::wit_stream::new();
        drop(wit_bindgen::spawn_local(async move {
            let result = response.forward(&mut writer).await;
            drop(writer.write_one(result.map(WorkspaceEvent::Exit)).await);
        }));
        Ok(reader)
    }

    /// Returns the request running a command through the wrapper.
    ///
    /// Sprites 2 ends an exec after its `timeout_ms`, so this lowers the command's timeout to
    /// leave the wrapper time to report it.
    fn exec_request(
        &self,
        mut command: WorkspaceCommand,
        cwd: &str,
        limit: Option<u64>,
    ) -> Result<Request, WorkspacesError> {
        let parameter = if self.api_beta.is_some() {
            command.timeout_ms = command
                .timeout_ms
                .min(EXEC_TIMEOUT_MS.saturating_sub(REPORT_MS));
            format!(
                "&timeout_ms={}",
                command.timeout_ms.saturating_add(REPORT_MS)
            )
        } else {
            String::new()
        };
        let path = format!("{}/exec?{}{parameter}", self.path(), crate::exec::query());
        let timeouts = Timeouts {
            first_byte: command
                .timeout_ms
                .saturating_mul(1_000_000)
                .saturating_add(60 * SECOND),
            between_bytes: 60 * SECOND,
        };
        let body = crate::exec::body(command, cwd, limit)?;
        let mut request =
            Request::new(Method::Post, path).with_body("application/octet-stream", body);
        request.timeouts = Some(timeouts);
        Ok(request)
    }

    async fn send_exec(&self, request: &Request) -> Result<Vec<u8>, WorkspacesError> {
        self.start(request).await?.read(usize::MAX).await
    }

    async fn start(&self, request: &Request) -> Result<Response, WorkspacesError> {
        let response = self.send(request).await?;
        match response.status {
            200 => Ok(response),
            404 => Err(self.missing(WorkspacesErrorKind::Other, "command").await),
            _ => Err(response.failure("run command").await),
        }
    }

    /// Runs a file command through exec and returns its standard output.
    async fn file(
        &self,
        operation: &str,
        path: &str,
        mut command: WorkspaceCommand,
    ) -> Result<Vec<u8>, WorkspacesError> {
        let stdin = core::mem::take(&mut command.stdin);
        let mut request = self.exec_request(command, HOME, Some(u64::MAX))?;
        if request.body.len().saturating_add(stdin.len()) > EXEC_LIMIT {
            return Err(crate::error(
                WorkspacesErrorKind::Other,
                format!("could not {operation}: the request exceeds the 10 MiB exec limit"),
            ));
        }
        request.body.extend(stdin);
        let response = self.send_exec(&request).await?;
        self.output(operation, path, crate::exec::parse(&response)?)
    }

    /// Interprets the output of a file command.
    fn output(
        &self,
        operation: &str,
        path: &str,
        output: CapturedCommand,
    ) -> Result<Vec<u8>, WorkspacesError> {
        let stderr = String::from_utf8_lossy(&output.stderr.head);
        let stderr = stderr.trim();
        let failure = match output.exit {
            WorkspaceExit::Code(0)
                if output.stdout.omitted == 0 && output.stdout.tail.is_empty() =>
            {
                return Ok(output.stdout.head);
            }
            WorkspaceExit::Code(0) => "returned incomplete output".to_owned(),
            WorkspaceExit::Code(_) if stderr.ends_with(MISSING) => {
                return Err(crate::error(
                    WorkspacesErrorKind::FileNotFound,
                    format!("{path} was not found on sprite {}", self.name),
                ));
            }
            WorkspaceExit::Code(code) => format!("exited with code {code}"),
            WorkspaceExit::Terminated => "was terminated".to_owned(),
            WorkspaceExit::TimedOut => "timed out".to_owned(),
        };
        let message = if stderr.is_empty() {
            format!("could not {operation}: {failure}")
        } else {
            format!("could not {operation}: {failure}: {stderr}")
        };
        Err(crate::error(WorkspacesErrorKind::Other, message))
    }

    async fn exists(&self) -> Result<bool, WorkspacesError> {
        let response = self.send(&Request::new(Method::Get, self.path())).await?;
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

    /// Sends a request with the beta API version, if any.
    async fn send(&self, request: &Request) -> Result<Response, WorkspacesError> {
        send(request, self.api_beta.as_deref()).await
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
    async fn forward(
        mut self,
        writer: &mut wit_bindgen::StreamWriter<Result<WorkspaceEvent, WorkspacesError>>,
    ) -> Result<WorkspaceExit, WorkspacesError> {
        let mut decoder = crate::exec::Decoder::default();
        loop {
            let (status, chunk) = self.body.read(Vec::with_capacity(16 * 1024)).await;
            for byte in chunk {
                if let Some(event) = decoder.push(byte)?
                    && writer.write_one(Ok(event)).await.is_some()
                {
                    return Err(other("workspace reader closed".into()));
                }
            }
            if matches!(status, StreamResult::Dropped) {
                break;
            }
        }
        drop(self.body);
        self.trailers
            .await
            .map_err(|error| other(format!("could not read Sprites response: {error}")))?;
        decoder.finish()
    }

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

/// Returns a file command reporting errors in the C locale.
///
/// Output is not limited, because the commands bound it.
fn command(program: &str, args: &[&str]) -> WorkspaceCommand {
    WorkspaceCommand {
        id: String::new(),
        program: program.into(),
        args: args.iter().map(|&arg| arg.to_owned()).collect(),
        env: vec![("LC_ALL".into(), "C".into())],
        cwd: None,
        stdin: Vec::new(),
        timeout_ms: FILE_TIMEOUT_MS,
    }
}

/// Returns a command reading a file up to one byte past the limit.
fn read_command(path: &str, limit: u64) -> WorkspaceCommand {
    let count = limit.saturating_add(1).min(i64::MAX.unsigned_abs());
    command("head", &["-c", &count.to_string(), "--", path])
}

/// Returns a command writing content to a file, creating missing parents if asked.
fn write_command(path: &str, content: Vec<u8>, create_parents: bool) -> WorkspaceCommand {
    let script = if create_parents {
        r#"mkdir -p -- "${1%/*}/" && cat >"$1""#
    } else {
        r#"cat >"$1""#
    };
    WorkspaceCommand {
        stdin: content,
        ..command("bash", &["-c", script, "bash", path])
    }
}

/// Returns a command renaming a file over its destination.
fn rename_command(source: &str, dest: &str) -> WorkspaceCommand {
    command("mv", &["-fT", "--", source, dest])
}

fn too_large(path: &str) -> WorkspacesError {
    crate::error(
        WorkspacesErrorKind::FileTooLarge,
        format!("{path} exceeds the read limit"),
    )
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

async fn send(request: &Request, api_beta: Option<&str>) -> Result<Response, WorkspacesError> {
    let key = key().await?;
    let mut response = send_with(request, api_beta, &key).await?;
    if !rejected(response.status, response.challenge.as_deref()) {
        return Ok(response);
    }
    if credentials::reject(CONNECTION.into(), Some(key), response.challenge.take())
        .await
        .map_err(other)?
    {
        drop(response);
        response = send_with(request, api_beta, &self::key().await?).await?;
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

async fn send_with(
    request: &Request,
    api_beta: Option<&str>,
    key: &str,
) -> Result<Response, WorkspacesError> {
    let mut headers = vec![(
        "authorization".to_owned(),
        format!("Bearer {key}").into_bytes(),
    )];
    if let Some(version) = api_beta {
        headers.push(("sprites-api-beta".to_owned(), version.as_bytes().to_vec()));
    }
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
    use crate::exec::CapturedOutput;
    use core::time::Duration;
    use futures_util::FutureExt as _;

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

    #[test]
    fn exec_requests_keep_sprites_1_timeouts() {
        let sprite = Sprite::new("dev".into(), None);
        let command = WorkspaceCommand {
            timeout_ms: 1_800_000,
            ..command("true", &[])
        };

        let request = sprite.exec_request(command, HOME, None).unwrap();

        let query = crate::exec::query();
        assert_eq!(request.path, format!("/v1/sprites/dev/exec?{query}"));
        assert!(request.body.starts_with(b"1800.000\0"));
        assert_eq!(request.timeouts.unwrap().first_byte, 1860 * SECOND);
    }

    #[test]
    fn exec_requests_leave_the_wrapper_time_to_report_with_api_beta() {
        let sprite = Sprite::new("dev".into(), Some("2026-12-01".into()));
        let cases: [(_, _, &[u8], _); 4] = [
            (1500, "&timeout_ms=11500", b"1.500\0", 61_500),
            (590_000, "&timeout_ms=600000", b"590.000\0", 650_000),
            (590_001, "&timeout_ms=600000", b"590.000\0", 650_000),
            (1_800_000, "&timeout_ms=600000", b"590.000\0", 650_000),
        ];

        for (timeout_ms, parameter, timeout, first_byte_ms) in cases {
            let command = WorkspaceCommand {
                timeout_ms,
                ..command("true", &[])
            };

            let request = sprite.exec_request(command, HOME, None).unwrap();

            let query = crate::exec::query();
            assert_eq!(
                request.path,
                format!("/v1/sprites/dev/exec?{query}{parameter}"),
            );
            assert!(request.body.starts_with(timeout), "{timeout_ms}");
            assert_eq!(
                Duration::from_nanos(request.timeouts.unwrap().first_byte),
                Duration::from_millis(first_byte_ms),
            );
        }
    }

    #[cfg(target_os = "linux")]
    fn run(command: WorkspaceCommand) -> Result<Vec<u8>, WorkspacesError> {
        let sprite = Sprite::new("dev".into(), Some("2026-12-01".into()));
        let response = crate::exec::local(command, "/");

        sprite.output(
            "access file",
            "path",
            crate::exec::parse(&response).unwrap(),
        )
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn read_stops_after_the_limit() {
        let directory = std::env::temp_dir().join(format!("fleet-read-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let file = directory.join("a b");
        std::fs::write(&file, b"\x00\x01\x02\x03\xff\n").unwrap();
        let (directory, file) = (directory.to_str().unwrap(), file.to_str().unwrap());
        let missing = format!("{directory}/missing");

        let whole = run(read_command(file, u64::MAX)).unwrap();
        let over = run(read_command(file, 3)).unwrap();
        let missing = run(read_command(&missing, 6)).unwrap_err();
        let unreadable = run(read_command(directory, 6)).unwrap_err();
        std::fs::remove_dir_all(directory).unwrap();

        assert_eq!(whole, b"\x00\x01\x02\x03\xff\n");
        assert_eq!(over, b"\x00\x01\x02\x03");
        assert!(matches!(missing.kind, WorkspacesErrorKind::FileNotFound));
        assert!(matches!(unreadable.kind, WorkspacesErrorKind::Other));
        assert!(
            unreadable.message.ends_with(": Is a directory"),
            "{}",
            unreadable.message
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn rename_replaces_the_destination() {
        let directory = std::env::temp_dir().join(format!("fleet-rename-{}", std::process::id()));
        std::fs::create_dir_all(directory.join("directory")).unwrap();
        std::fs::write(directory.join(".file.tmp"), b"new").unwrap();
        std::fs::write(directory.join("file"), b"old").unwrap();
        let path = |name| format!("{}/{name}", directory.to_str().unwrap());
        let rename = |source, dest| rename_command(&path(source), &path(dest));

        let renamed = run(rename(".file.tmp", "file")).unwrap();
        let contents = std::fs::read(path("file")).unwrap();
        let missing = run(rename(".file.tmp", "file")).unwrap_err();
        let directory_error = run(rename("file", "directory")).unwrap_err();
        std::fs::remove_dir_all(&directory).unwrap();

        assert_eq!(renamed, b"");
        assert_eq!(contents, b"new");
        assert!(matches!(missing.kind, WorkspacesErrorKind::FileNotFound));
        assert!(matches!(directory_error.kind, WorkspacesErrorKind::Other));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn write_creates_files_like_the_user() {
        let directory = std::env::temp_dir().join(format!("fleet-write-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("expected"), b"").unwrap();
        std::fs::write(directory.join("file"), b"old").unwrap();
        let path = |name| format!("{}/{name}", directory.to_str().unwrap());
        let write = |name, create_parents| {
            run(write_command(
                &path(name),
                b"\x00\x01\n\xff".to_vec(),
                create_parents,
            ))
        };
        let permissions = |name| std::fs::metadata(path(name)).unwrap().permissions();

        let created = write("a/b/file", true).unwrap();
        let missing = write("c/file", false).unwrap_err();
        write(".file.tmp", false).unwrap();
        run(rename_command(&path(".file.tmp"), &path("file"))).unwrap();
        let contents = std::fs::read(path("a/b/file")).unwrap();
        let replaced = std::fs::read(path("file")).unwrap();
        let (mode, expected) = (permissions("a/b/file"), permissions("expected"));
        let parent = std::fs::exists(path("c")).unwrap();
        std::fs::remove_dir_all(&directory).unwrap();

        assert_eq!(created, b"");
        assert_eq!(contents, b"\x00\x01\n\xff");
        assert_eq!(replaced, b"\x00\x01\n\xff");
        assert_eq!(mode, expected);
        assert!(matches!(missing.kind, WorkspacesErrorKind::FileNotFound));
        assert!(!parent);
    }

    #[test]
    fn write_rejects_requests_over_the_exec_limit() {
        let sprite = Sprite::new("dev".into(), Some("2026-12-01".into()));

        let error = sprite
            .write("/a", vec![0; EXEC_LIMIT], true)
            .now_or_never()
            .unwrap()
            .unwrap_err();

        assert!(matches!(error.kind, WorkspacesErrorKind::Other));
        assert_eq!(
            error.message,
            "could not write /a: the request exceeds the 10 MiB exec limit",
        );
    }

    #[test]
    fn output_reports_other_failures() {
        let sprite = Sprite::new("dev".into(), Some("2026-12-01".into()));
        let output = |exit, stdout: &[u8], omitted, stderr: &[u8]| CapturedCommand {
            exit,
            stdout: CapturedOutput {
                head: stdout.to_vec(),
                omitted,
                tail: Vec::new(),
            },
            stderr: CapturedOutput {
                head: stderr.to_vec(),
                omitted: 0,
                tail: Vec::new(),
            },
        };
        let denied = b"head: cannot open '/a/b' for reading: Permission denied\n";

        let denied = sprite
            .output(
                "read /a/b",
                "/a/b",
                output(WorkspaceExit::Code(1), b"", 0, denied),
            )
            .unwrap_err();
        let incomplete = sprite
            .output(
                "read /a/b",
                "/a/b",
                output(WorkspaceExit::Code(0), b"ab", 2, b""),
            )
            .unwrap_err();

        assert!(matches!(denied.kind, WorkspacesErrorKind::Other));
        assert_eq!(
            denied.message,
            "could not read /a/b: exited with code 1: head: cannot open '/a/b' for reading: Permission denied",
        );
        assert!(matches!(incomplete.kind, WorkspacesErrorKind::Other));
        assert_eq!(
            incomplete.message,
            "could not read /a/b: returned incomplete output",
        );
    }
}
