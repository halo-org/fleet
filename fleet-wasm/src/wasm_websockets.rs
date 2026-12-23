use crate::{
    WasmError, WasmOrigin, WasmState,
    bindings::websockets::{self, CloseStatus, Fault, Message as Data, Rejection},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use bytes::Bytes;
use core::{str::FromStr, time::Duration};
use futures_util::{
    SinkExt as _, StreamExt as _,
    stream::{SplitSink, SplitStream},
};
use http::{HeaderMap, HeaderName, HeaderValue, Request, StatusCode, Uri, header, uri::Scheme};
use http_body_util::Empty;
use hyper::{client::conn::http1, upgrade::Upgraded};
use hyper_util::rt::TokioIo;
use std::sync::Arc;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpStream,
    sync::{Mutex, OwnedSemaphorePermit},
    time::timeout,
};
use tokio_rustls::{
    TlsConnector,
    rustls::{self, ClientConfig, RootCertStore, pki_types::ServerName},
};
use tokio_websockets::{ClientBuilder, Error, Limits, Message, WebSocketStream};
use wasmtime::component::{Access, Accessor, HasSelf, Resource};

const LIMIT: usize = 1024 * 1024;
const HANDSHAKE: Duration = Duration::from_secs(30);

type Connection = WebSocketStream<TokioIo<Upgraded>>;

/// An approved outgoing WebSocket origin. Uses `wss` with the same host and
/// port rules as an HTTPS [`WasmOrigin`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WasmWebSocketOrigin(WasmOrigin);

#[derive(Clone, Default)]
pub struct WasmWebSockets {
    origins: Arc<[WasmWebSocketOrigin]>,
    #[cfg(test)]
    mock: Option<tokio::sync::mpsc::Sender<tokio::io::DuplexStream>>,
}

pub struct WasmSocket {
    _slot: OwnedSemaphorePermit,
    sending: Arc<Mutex<()>>,
    writer: Arc<Mutex<SplitSink<Connection, Message>>>,
    reader: Arc<Mutex<Reader>>,
}

struct Reader {
    stream: SplitStream<Connection>,
    pings: usize,
}

impl FromStr for WasmWebSocketOrigin {
    type Err = WasmError;

    fn from_str(origin: &str) -> Result<Self, Self::Err> {
        origin
            .split_once("://")
            .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("wss"))
            .and_then(|(_, host)| format!("https://{host}").parse().ok())
            .map(Self)
            .ok_or_else(|| WasmError::provider("invalid WebSocket origin".into()))
    }
}

impl From<Vec<WasmWebSocketOrigin>> for WasmWebSockets {
    fn from(origins: Vec<WasmWebSocketOrigin>) -> Self {
        Self {
            origins: origins.into(),
            #[cfg(test)]
            mock: None,
        }
    }
}

impl WasmWebSockets {
    #[cfg(test)]
    pub fn mock(&mut self) -> tokio::sync::mpsc::Receiver<tokio::io::DuplexStream> {
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        self.mock = Some(tx);
        rx
    }

    fn request(
        &self,
        url: &str,
        headers: Vec<(String, String)>,
    ) -> Result<Request<Empty<Bytes>>, Fault> {
        if url.len() > 8192 || url.contains(['#', '\\']) || headers.len() > 16 {
            return Err(Fault::InvalidRequest);
        }
        let mut parts = url
            .parse::<Uri>()
            .map_err(|_| Fault::InvalidRequest)?
            .into_parts();
        if parts.scheme.as_ref().map(Scheme::as_str) != Some("wss") {
            return Err(Fault::Denied);
        }
        parts.scheme = Some(Scheme::HTTPS);
        let uri = Uri::from_parts(parts).map_err(|_| Fault::InvalidRequest)?;
        if !self.origins.iter().any(|origin| origin.0.allows(&uri)) {
            return Err(Fault::Denied);
        }
        let mut request = Request::get(uri)
            .body(Empty::new())
            .map_err(|_| Fault::InvalidRequest)?;
        for (name, value) in headers {
            let name = name
                .parse::<HeaderName>()
                .map_err(|_| Fault::InvalidRequest)?;
            if name != header::AUTHORIZATION
                && name.as_str() != "api-version"
                && !name
                    .as_str()
                    .strip_suffix("-api-version")
                    .is_some_and(|prefix| {
                        !prefix.is_empty() && prefix.bytes().all(|c| c.is_ascii_alphanumeric())
                    })
            {
                return Err(Fault::Denied);
            }
            if value.len() > 8192 || request.headers().contains_key(&name) {
                return Err(Fault::InvalidRequest);
            }
            let mut value = HeaderValue::from_str(&value).map_err(|_| Fault::InvalidRequest)?;
            value.set_sensitive(true);
            request.headers_mut().insert(name, value);
        }
        Ok(request)
    }

    async fn connect(&self, request: Request<Empty<Bytes>>) -> Result<Connection, Fault> {
        #[cfg(test)]
        if let Some(mock) = &self.mock {
            let (client, server) = tokio::io::duplex(4096);
            mock.try_send(server).unwrap();
            return upgrade(client, request).await;
        }
        let uri = request.uri();
        let host = uri
            .host()
            .ok_or(Fault::InvalidRequest)?
            .trim_matches(['[', ']']);
        let name = ServerName::try_from(host.to_owned()).map_err(|_| Fault::InvalidRequest)?;
        let config =
            ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_safe_default_protocol_versions()
                .map_err(|_| Fault::Transport)?
                .with_root_certificates(RootCertStore::from_iter(
                    webpki_roots::TLS_SERVER_ROOTS.iter().cloned(),
                ))
                .with_no_client_auth();
        let tcp = TcpStream::connect((host, uri.port_u16().unwrap_or(443)))
            .await
            .map_err(|_| Fault::Transport)?;
        tcp.set_nodelay(true).map_err(|_| Fault::Transport)?;
        let tls = TlsConnector::from(Arc::new(config))
            .connect(name, tcp)
            .await
            .map_err(|_| Fault::Transport)?;
        upgrade(tls, request).await
    }
}

async fn upgrade(
    io: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    mut request: Request<Empty<Bytes>>,
) -> Result<Connection, Fault> {
    let mut nonce = [0_u8; 16];
    getrandom::fill(&mut nonce).map_err(|_| Fault::Transport)?;
    let key = STANDARD.encode(nonce);
    let host = request
        .uri()
        .authority()
        .ok_or(Fault::InvalidRequest)?
        .as_str()
        .parse()
        .map_err(|_| Fault::InvalidRequest)?;
    *request.uri_mut() = request
        .uri()
        .path_and_query()
        .ok_or(Fault::InvalidRequest)?
        .clone()
        .into();
    let headers = request.headers_mut();
    headers.insert(header::HOST, host);
    headers.insert(header::CONNECTION, HeaderValue::from_static("Upgrade"));
    headers.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
    headers.insert(
        header::SEC_WEBSOCKET_VERSION,
        HeaderValue::from_static("13"),
    );
    headers.insert(
        header::SEC_WEBSOCKET_KEY,
        key.parse().map_err(|_| Fault::Transport)?,
    );

    let (mut sender, connection) = http1::Builder::new()
        .max_buf_size(32 * 1024)
        .handshake(TokioIo::new(io))
        .await
        .map_err(|_| Fault::Transport)?;
    let ((), upgraded) = tokio::try_join!(
        async {
            connection
                .with_upgrades()
                .await
                .map_err(|_| Fault::Transport)
        },
        async {
            let response = sender
                .send_request(request)
                .await
                .map_err(|_| Fault::Transport)?;
            validate(response.status(), response.headers(), &key)?;
            hyper::upgrade::on(response)
                .await
                .map_err(|_| Fault::Transport)
        }
    )?;
    Ok(ClientBuilder::new()
        .limits(Limits::default().max_payload_len(Some(LIMIT)))
        .take_over(TokioIo::new(upgraded)))
}

fn validate(status: StatusCode, headers: &HeaderMap, key: &str) -> Result<(), Fault> {
    if status != StatusCode::SWITCHING_PROTOCOLS {
        return Err(Fault::Rejected(Rejection {
            status: status.as_u16(),
            challenge: headers
                .get_all(header::WWW_AUTHENTICATE)
                .iter()
                .map(|value| str::from_utf8(value.as_bytes()).ok())
                .collect::<Option<Vec<_>>>()
                .filter(|values| !values.is_empty())
                .map(|values| values.join(", ")),
        }));
    }
    let accept = format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
    let digest = ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, accept.as_bytes());
    let expected = STANDARD.encode(digest);
    if !headers
        .get_all(header::SEC_WEBSOCKET_ACCEPT)
        .iter()
        .eq([expected.as_str()])
        || !headers
            .get(header::UPGRADE)
            .is_some_and(|value| value.as_bytes().eq_ignore_ascii_case(b"websocket"))
        || !headers.get_all(header::CONNECTION).iter().any(|value| {
            value.to_str().is_ok_and(|value| {
                value
                    .split(',')
                    .any(|token| token.trim().eq_ignore_ascii_case("upgrade"))
            })
        })
        || headers.contains_key(header::SEC_WEBSOCKET_EXTENSIONS)
        || headers.contains_key(header::SEC_WEBSOCKET_PROTOCOL)
    {
        return Err(Fault::Transport);
    }
    Ok(())
}

impl websockets::Host for WasmState {}
impl websockets::HostSocket for WasmState {}

impl websockets::HostWithStore<WasmState> for HasSelf<WasmState> {
    async fn connect(
        store: &Accessor<WasmState, Self>,
        url: String,
        headers: Vec<(String, String)>,
    ) -> wasmtime::Result<Result<Resource<WasmSocket>, Fault>> {
        let (access, slots) = store.with(|mut store| store.get().websockets());
        let request = match access.request(&url, headers) {
            Ok(request) => request,
            Err(error) => return Ok(Err(error)),
        };
        let Ok(slot) = slots.try_acquire_owned() else {
            return Ok(Err(Fault::Busy));
        };
        let connection = match timeout(HANDSHAKE, access.connect(request)).await {
            Ok(Ok(connection)) => connection,
            Ok(Err(error)) => return Ok(Err(error)),
            Err(_) => return Ok(Err(Fault::Timeout)),
        };
        let (writer, stream) = connection.split();
        let socket = WasmSocket {
            _slot: slot,
            sending: Arc::new(Mutex::new(())),
            writer: Arc::new(Mutex::new(writer)),
            reader: Arc::new(Mutex::new(Reader { stream, pings: 0 })),
        };
        let resource = store.with(|mut access| access.get().table().push(socket))?;
        Ok(Ok(resource))
    }
}

impl websockets::HostSocketWithStore<WasmState> for HasSelf<WasmState> {
    async fn send(
        store: &Accessor<WasmState, Self>,
        socket: Resource<WasmSocket>,
        data: Option<Data>,
    ) -> wasmtime::Result<Result<(), Fault>> {
        let (sending, writer) = store.with(|mut access| {
            access
                .get()
                .table()
                .get(&socket)
                .map(|s| (s.sending.clone(), s.writer.clone()))
        })?;
        let Ok(_send) = sending.try_lock() else {
            return Ok(Err(Fault::Busy));
        };
        let message = match data {
            Some(Data::Text(text)) => Message::text(text),
            Some(Data::Binary(bytes)) => Message::binary(bytes),
            None => Message::close(None, ""),
        };
        if message.as_payload().len() > LIMIT {
            return Ok(Err(Fault::TooLarge));
        }
        Ok(writer
            .lock()
            .await
            .send(message)
            .await
            .map_err(|_| Fault::Transport))
    }

    async fn receive(
        store: &Accessor<WasmState, Self>,
        socket: Resource<WasmSocket>,
    ) -> wasmtime::Result<Result<Data, Fault>> {
        let (reader, writer) = store.with(|mut access| {
            access
                .get()
                .table()
                .get(&socket)
                .map(|s| (s.reader.clone(), s.writer.clone()))
        })?;
        let Ok(mut reader) = reader.try_lock() else {
            return Ok(Err(Fault::Busy));
        };
        loop {
            // Bound automatic pong replies even if the peer never reads.
            if reader.pings == 32 {
                if writer.lock().await.flush().await.is_err() {
                    return Ok(Err(Fault::Transport));
                }
                reader.pings = 0;
            }
            match reader.stream.next().await {
                Some(Ok(message)) => {
                    if message.is_binary() {
                        return Ok(Ok(Data::Binary(message.as_payload().to_vec())));
                    }
                    if let Some(text) = message.as_text() {
                        return Ok(Ok(Data::Text(text.to_owned())));
                    }
                    if let Some((code, reason)) = message.as_close() {
                        let status = (!message.as_payload().is_empty()).then(|| CloseStatus {
                            code: code.into(),
                            reason: reason.to_owned(),
                        });
                        let _reply = timeout(Duration::from_secs(3), reader.stream.next()).await;
                        return Ok(Err(Fault::Closed(status)));
                    }
                    if message.is_ping() {
                        reader.pings = reader.pings.saturating_add(1);
                    }
                }
                Some(Err(Error::PayloadTooLong { .. })) => return Ok(Err(Fault::TooLarge)),
                _ => return Ok(Err(Fault::Transport)),
            }
        }
    }

    fn drop(
        mut store: Access<WasmState, Self>,
        socket: Resource<WasmSocket>,
    ) -> wasmtime::Result<()> {
        store.get().table().delete(socket)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::assert_matches;

    #[test]
    fn requests_require_an_approved_secure_origin() {
        let sockets = WasmWebSockets::from(vec!["wss://*.example.com".parse().unwrap()]);
        for url in [
            "ws://a.example.com/",
            "https://a.example.com/",
            "wss://example.com/",
            "wss://a.example.com:8080/",
            "wss://a.example.com:0443/",
            "wss://user@a.example.com/",
            "wss://a.example.com.evil/",
            "wss://a.example.com/#secret",
            "wss://a.example.com\\@evil/",
        ] {
            assert!(sockets.request(url, vec![]).is_err(), "{url}");
        }
        let url = "wss://A.example.com:443/path?q=@";
        let auth = ("Authorization".into(), "Bearer offline".into());
        let request = sockets.request(url, vec![auth.clone()]).unwrap();
        assert!(request.headers()[header::AUTHORIZATION].is_sensitive());
        for name in [
            "Host",
            "Upgrade",
            "Origin",
            "Sec-WebSocket-Protocol",
            "Content-Length",
            "Proxy-Authorization",
            "X-Forwarded-Host",
        ] {
            let error = sockets
                .request(url, vec![(name.into(), "value".into())])
                .unwrap_err();
            assert_matches!(error, Fault::Denied);
        }
        for headers in [
            vec![auth, ("authorization".into(), "other".into())],
            vec![("api-version".into(), "1\r\nHost: evil".into())],
        ] {
            let error = sockets.request(url, headers).unwrap_err();
            assert_matches!(error, Fault::InvalidRequest);
        }
    }

    #[test]
    fn upgrade_requires_matching_accept_and_no_extensions() {
        let key = "dGhlIHNhbXBsZSBub25jZQ==";
        let check = |headers: &HeaderMap| validate(StatusCode::SWITCHING_PROTOCOLS, headers, key);
        let mut headers = HeaderMap::new();
        headers.insert(header::UPGRADE, "WebSocket".parse().unwrap());
        headers.insert(header::CONNECTION, "keep-alive, Upgrade".parse().unwrap());
        headers.insert(header::SEC_WEBSOCKET_ACCEPT, "wrong".parse().unwrap());
        assert_matches!(check(&headers).unwrap_err(), Fault::Transport);
        headers.insert(
            header::SEC_WEBSOCKET_ACCEPT,
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=".parse().unwrap(),
        );
        check(&headers).unwrap();
        headers.insert(
            header::SEC_WEBSOCKET_EXTENSIONS,
            "permessage-deflate".parse().unwrap(),
        );
        assert_matches!(check(&headers).unwrap_err(), Fault::Transport);
    }
}
