//! Test linker only. A grant selects one loopback port, not HTTP or arbitrary sockets.

use crate::WasmState;
use core::{net::Ipv4Addr, time::Duration};
use futures_util::{
    SinkExt as _, StreamExt as _,
    stream::{SplitSink, SplitStream},
};
use http::header::{HeaderName, HeaderValue};
use std::sync::Arc;
use tokio::{
    net::{TcpSocket, TcpStream},
    sync::Mutex,
    time::timeout,
};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{Error, Message, client::IntoClientRequest as _, protocol::WebSocketConfig},
};
use wasmtime::component::{Access, Accessor, HasSelf, Resource};

wasmtime::component::bindgen!({
    path: "../fleet-plugin-sprites/probe/wit",
    world: "transport",
    imports: { default: store | trappable },
    with: { "fleet:probe/websocket.socket": Socket },
});

pub(super) use fleet::probe::websocket;
use websocket::Message as Data;

type Stream = WebSocketStream<TcpStream>;
const LIMIT: usize = 1024 * 1024;

pub struct Socket {
    write: Arc<Mutex<SplitSink<Stream, Message>>>,
    read: Arc<Mutex<SplitStream<Stream>>>,
}

async fn connect(port: u16, path: &str, headers: Vec<(String, String)>) -> Result<Socket, String> {
    if !path.starts_with('/') {
        return Err("expected absolute path".into());
    }
    let mut request = format!("ws://127.0.0.1:{port}{path}")
        .into_client_request()
        .map_err(|_| "bad handshake request")?;
    for (name, value) in headers {
        let name = name.parse::<HeaderName>().map_err(|_| "invalid header")?;
        if !matches!(name.as_str(), "authorization" | "sprites-api-version")
            || request.headers().contains_key(&name)
        {
            return Err("header denied".into());
        }
        let mut value = HeaderValue::from_str(&value).map_err(|_| "invalid header value")?;
        value.set_sensitive(true);
        request.headers_mut().insert(name, value);
    }
    let tcp = TcpSocket::new_v4().unwrap();
    tcp.set_send_buffer_size(16 * 1024).unwrap();
    tcp.set_recv_buffer_size(16 * 1024).unwrap();
    let stream = tcp
        .connect((Ipv4Addr::LOCALHOST, port).into())
        .await
        .map_err(|e| e.to_string())?;
    stream.set_nodelay(true).unwrap();
    let config = WebSocketConfig::default()
        .max_message_size(Some(LIMIT))
        .max_frame_size(Some(LIMIT))
        .max_write_buffer_size(2 * LIMIT);
    let (stream, _) = tokio_tungstenite::client_async_with_config(request, stream, Some(config))
        .await
        .map_err(|e| match e {
            Error::Http(r) => format!("upgrade HTTP {}", r.status().as_u16()),
            _ => "WebSocket handshake failed".into(),
        })?;
    let (write, read) = stream.split();
    Ok(Socket {
        write: Arc::new(Mutex::new(write)),
        read: Arc::new(Mutex::new(read)),
    })
}

impl websocket::Host for WasmState {}
impl websocket::HostSocket for WasmState {}

impl websocket::HostWithStore<WasmState> for HasSelf<WasmState> {
    async fn connect(
        store: &Accessor<WasmState, Self>,
        path: String,
        headers: Vec<(String, String)>,
    ) -> wasmtime::Result<Result<Resource<Socket>, String>> {
        let Some(port) = store.with(|mut a| a.get().websocket_port()) else {
            return Ok(Err("WebSocket denied".into()));
        };
        match timeout(Duration::from_secs(3), connect(port, &path, headers)).await {
            Ok(Ok(socket)) => store
                .with(|mut a| a.get().table().push(socket))
                .map(Ok)
                .map_err(Into::into),
            Ok(Err(error)) => Ok(Err(error)),
            Err(_) => Ok(Err("WebSocket handshake timed out".into())),
        }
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
        Ok(write
            .send(message)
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
