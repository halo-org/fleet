//! Test linker only. One concurrent reader and writer per socket.

use crate::{WasmOrigin, WasmState};

tokio::task_local! {
    pub(super) static WRITE_BLOCKED: Arc<tokio::sync::Notify>;
}
use core::time::Duration;
use futures_util::{
    SinkExt as _, StreamExt as _,
    stream::{SplitSink, SplitStream},
};
use http::{
    Uri,
    header::{HeaderName, HeaderValue},
    uri::Scheme,
};
use std::sync::Arc;
use tokio::{net::TcpStream, sync::Mutex, time::timeout};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream,
    tungstenite::{Error, Message, client::IntoClientRequest as _, protocol::WebSocketConfig},
};
use wasmtime::component::{Access, Accessor, HasSelf, Resource};

wasmtime::component::bindgen!({
    path: "../probes/process/wit",
    world: "transport",
    imports: { default: store | trappable },
    with: { "fleet:probe/websocket.socket": Socket },
});

pub(super) use fleet::probe::websocket;
use websocket::Message as Data;

type Stream = WebSocketStream<MaybeTlsStream<TcpStream>>;
const LIMIT: usize = 1024 * 1024;

pub struct Socket {
    write: Arc<Mutex<SplitSink<Stream, Message>>>,
    read: Arc<Mutex<SplitStream<Stream>>>,
}

fn request(
    grant: Option<&WasmOrigin>,
    url: &str,
    headers: Vec<(String, String)>,
) -> Result<http::Request<()>, String> {
    let uri = url.parse::<Uri>().map_err(|_| "invalid URI")?;
    let mut origin = uri.clone().into_parts();
    origin.scheme = Some(match uri.scheme_str() {
        Some("wss") => Scheme::HTTPS,
        Some("ws") if uri.host() == Some("127.0.0.1") => Scheme::HTTP,
        _ => return Err("unsupported WebSocket scheme or host".into()),
    });
    let target = Uri::from_parts(origin).map_err(|_| "invalid URI")?;
    if !grant.is_some_and(|grant| grant.allows(&target)) {
        return Err("WebSocket origin denied".into());
    }
    let mut request = uri
        .into_client_request()
        .map_err(|_| "bad handshake request")?;
    for (name, value) in headers {
        let name = name.parse::<HeaderName>().map_err(|_| "invalid header")?;
        if !super::REQUEST_HEADERS.contains(&name.as_str()) || request.headers().contains_key(&name)
        {
            return Err("header denied".into());
        }
        let mut value = HeaderValue::from_str(&value).map_err(|_| "invalid header value")?;
        value.set_sensitive(true);
        request.headers_mut().insert(name, value);
    }
    Ok(request)
}

impl websocket::Host for WasmState {}
impl websocket::HostSocket for WasmState {}

impl websocket::HostWithStore<WasmState> for HasSelf<WasmState> {
    async fn connect(
        store: &Accessor<WasmState, Self>,
        url: String,
        headers: Vec<(String, String)>,
    ) -> wasmtime::Result<Result<Resource<Socket>, String>> {
        let request = store.with(|mut a| request(a.get().websocket().as_ref(), &url, headers));
        let request = match request {
            Ok(request) => request,
            Err(e) => return Ok(Err(e)),
        };
        let config = WebSocketConfig::default()
            .max_message_size(Some(LIMIT))
            .max_frame_size(Some(LIMIT))
            .max_write_buffer_size(2 * LIMIT);
        let dial = tokio_tungstenite::connect_async_with_config(request, Some(config), true);
        let (stream, _) = match timeout(Duration::from_secs(3), dial).await {
            Ok(Ok(pair)) => pair,
            Ok(Err(Error::Http(r))) => {
                return Ok(Err(format!("upgrade HTTP {}", r.status().as_u16())));
            }
            Ok(Err(_)) => return Ok(Err("WebSocket handshake failed".into())),
            Err(_) => return Ok(Err("WebSocket handshake timed out".into())),
        };
        let (write, read) = stream.split();
        let socket = Socket {
            write: Arc::new(Mutex::new(write)),
            read: Arc::new(Mutex::new(read)),
        };
        let resource = store.with(|mut a| a.get().table().push(socket))?;
        Ok(Ok(resource))
    }
}

impl websocket::HostSocketWithStore<WasmState> for HasSelf<WasmState> {
    async fn send(
        store: &Accessor<WasmState, Self>,
        socket: Resource<Socket>,
        data: Data,
    ) -> wasmtime::Result<Result<(), String>> {
        let write = store.with(|mut a| a.get().table().get(&socket).map(|s| s.write.clone()))?;
        let message = match data {
            Data::Text(text) => Message::Text(text.into()),
            Data::Binary(bytes) => Message::Binary(bytes.into()),
        };
        if message.len() > LIMIT {
            return Ok(Err("message too large".into()));
        }
        let Ok(mut write) = write.try_lock() else {
            return Ok(Err("concurrent send".into()));
        };
        let bulk = message.len() == 1 + 32 * 1024;
        let mut send = tokio::task::unconstrained(write.send(message));
        Ok(core::future::poll_fn(|cx| {
            let result = core::pin::Pin::new(&mut send).poll(cx);
            if bulk
                && result.is_pending()
                && let Ok(notify) = WRITE_BLOCKED.try_with(Arc::clone)
            {
                notify.notify_one();
            }
            result
        })
        .await
        .map_err(|_| "WebSocket write failed".into()))
    }

    async fn receive(
        store: &Accessor<WasmState, Self>,
        socket: Resource<Socket>,
    ) -> wasmtime::Result<Result<Data, String>> {
        let read = store.with(|mut a| a.get().table().get(&socket).map(|s| s.read.clone()))?;
        let Ok(mut read) = read.try_lock() else {
            return Ok(Err("concurrent receive".into()));
        };
        loop {
            return Ok(match read.next().await {
                Some(Ok(Message::Binary(b))) => Ok(Data::Binary(b.to_vec())),
                Some(Ok(Message::Text(s))) => Ok(Data::Text(s.to_string())),
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                Some(Ok(Message::Close(Some(frame)))) => {
                    Err(format!("WebSocket closed {}", u16::from(frame.code)))
                }
                Some(Err(Error::Capacity(_))) => Err("message too large".into()),
                _ => Err("WebSocket lost".into()),
            });
        }
    }

    fn drop(mut store: Access<WasmState, Self>, socket: Resource<Socket>) -> wasmtime::Result<()> {
        store.get().table().delete(socket)?;
        Ok(())
    }
}

#[test]
fn websocket_grants() {
    let grant = "https://api.sprites.dev".parse().unwrap();
    let url = "wss://api.sprites.dev/v1/sprites/fixture/exec";
    assert!(request(Some(&grant), url, vec![]).is_ok());
    assert!(request(None, url, vec![]).is_err());
    for url in [
        "ws://api.sprites.dev/",
        "wss://api.sprites.dev:8443/",
        "wss://api.sprites.dev.invalid/",
        "wss://user@api.sprites.dev/",
    ] {
        assert!(request(Some(&grant), url, vec![]).is_err());
    }
    for name in [
        "Host",
        "Upgrade",
        "Origin",
        "Connection",
        "sec-websocket-key",
    ] {
        assert!(request(Some(&grant), url, vec![(name.into(), "x".into())]).is_err());
    }
}
