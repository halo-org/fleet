//! Test-only WebSocket host. Neither the imports nor the grant ship in Fleet.

use crate::{WasmOrigin, WasmState};
use core::time::Duration;
use futures_util::{
    SinkExt as _, StreamExt as _,
    stream::{SplitSink, SplitStream},
};
use http::{HeaderName, HeaderValue, Uri, uri::Scheme};
use std::sync::Arc;
use tokio::{net::TcpStream, sync::Mutex, time::timeout};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream,
    tungstenite::{Error, Message, client::IntoClientRequest as _, protocol::WebSocketConfig},
};
use wasmtime::component::{Access, Accessor, HasSelf, Resource};

mod streams;
mod tests;

wasmtime::component::bindgen!({
    path: "tests/websocket/wit",
    world: "probe",
    imports: { default: store | trappable },
    with: { "fleet:providers/websockets.socket": Socket },
});

use fleet::providers::websockets::{self, Message as Data, Request};

const LIMIT: usize = 1024 * 1024;
const DEADLINE: Duration = Duration::from_secs(3);

type Connection = WebSocketStream<MaybeTlsStream<TcpStream>>;
type Writer = SplitSink<Connection, Message>;
type Reader = SplitStream<Connection>;

pub struct Grant {
    origin: WasmOrigin,
    headers: &'static [&'static str],
}

pub struct Socket {
    writer: Arc<Mutex<Writer>>,
    reader: Arc<Mutex<Reader>>,
}

fn request(
    grant: Option<&Grant>,
    target: Request,
    logging: log::LevelFilter,
) -> Result<(http::Request<()>, Option<HeaderName>), Fault> {
    // tungstenite 0.30 traces the serialized handshake, ignoring sensitive headers.
    if logging == log::LevelFilter::Trace {
        return Err(Fault::Denied);
    }
    let grant = grant.ok_or(Fault::Denied)?;
    if target.url.contains('#') || target.url.len() > 8192 || target.headers.len() > 16 {
        return Err(Fault::InvalidRequest);
    }
    let uri = target
        .url
        .parse::<Uri>()
        .map_err(|_| Fault::InvalidRequest)?;
    let mut origin = uri.clone().into_parts();
    origin.scheme = Some(match uri.scheme_str() {
        Some("wss") => Scheme::HTTPS,
        Some("ws") if uri.host() == Some("127.0.0.1") => Scheme::HTTP,
        _ => return Err(Fault::Denied),
    });
    let origin = Uri::from_parts(origin).map_err(|_| Fault::InvalidRequest)?;
    if !grant.origin.allows(&origin) {
        return Err(Fault::Denied);
    }
    let mut request = uri
        .into_client_request()
        .map_err(|_| Fault::InvalidRequest)?;
    for (name, value) in target.headers {
        let name = name
            .parse::<HeaderName>()
            .map_err(|_| Fault::InvalidRequest)?;
        if !grant.headers.contains(&name.as_str()) || request.headers().contains_key(&name) {
            return Err(Fault::Denied);
        }
        if value.len() > 8192 {
            return Err(Fault::InvalidRequest);
        }
        let mut value = HeaderValue::from_str(&value).map_err(|_| Fault::InvalidRequest)?;
        value.set_sensitive(true);
        request.headers_mut().insert(name, value);
    }
    let inspect = target
        .inspect
        .map(|name| name.parse())
        .transpose()
        .map_err(|_| Fault::InvalidRequest)?;
    Ok((request, inspect))
}

async fn connect(
    store: &Accessor<WasmState>,
    target: Request,
) -> Result<(Connection, Option<String>), Fault> {
    let (request, inspect) = store
        .with(|mut access| request(access.get().websockets().as_ref(), target, log::max_level()))?;
    let config = WebSocketConfig::default()
        .max_message_size(Some(LIMIT))
        .max_frame_size(Some(LIMIT))
        .max_write_buffer_size(2 * LIMIT);
    let dial = tokio_tungstenite::connect_async_with_config(request, Some(config), true);
    let (socket, response) = match timeout(DEADLINE, dial).await {
        Ok(Ok(pair)) => pair,
        Ok(Err(Error::Http(response))) => return Err(Fault::Http(response.status().as_u16())),
        Ok(Err(_)) => return Err(Fault::Transport),
        Err(_) => return Err(Fault::Timeout),
    };
    if response
        .headers()
        .contains_key(http::header::SEC_WEBSOCKET_EXTENSIONS)
    {
        return Err(Fault::Transport);
    }
    let header = inspect
        .and_then(|name| response.headers().get(name))
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    Ok((socket, header))
}

fn message(data: Option<Data>) -> Result<Message, Fault> {
    let message = match data {
        Some(Data::Text(text)) => Message::Text(text.into()),
        Some(Data::Binary(bytes)) => Message::Binary(bytes.into()),
        None => Message::Close(None),
    };
    if message.len() > LIMIT {
        return Err(Fault::TooLarge);
    }
    Ok(message)
}

async fn receive(reader: &mut Reader) -> Result<Data, Fault> {
    loop {
        return match reader.next().await {
            Some(Ok(Message::Binary(bytes))) => Ok(Data::Binary(bytes.to_vec())),
            Some(Ok(Message::Text(text))) => Ok(Data::Text(text.to_string())),
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
            Some(Ok(Message::Close(frame))) => {
                // The next read drives the automatic close reply and waits for TCP EOF.
                let _eof = timeout(DEADLINE, reader.next()).await;
                Err(Fault::Closed(frame.map(|frame| frame.code.into())))
            }
            Some(Err(Error::Capacity(_))) => Err(Fault::TooLarge),
            _ => Err(Fault::Transport),
        };
    }
}

impl websockets::Host for WasmState {}
impl websockets::HostSocket for WasmState {}

impl websockets::HostWithStore<WasmState> for HasSelf<WasmState> {
    async fn connect(
        store: &Accessor<WasmState, Self>,
        target: Request,
    ) -> wasmtime::Result<Result<(Resource<Socket>, Option<String>), Fault>> {
        let (connection, header) = match connect(store, target).await {
            Ok(pair) => pair,
            Err(error) => return Ok(Err(error)),
        };
        let (writer, reader) = connection.split();
        let socket = Socket {
            writer: Arc::new(Mutex::new(writer)),
            reader: Arc::new(Mutex::new(reader)),
        };
        let resource = store.with(|mut access| access.get().table().push(socket))?;
        Ok(Ok((resource, header)))
    }
}

impl websockets::HostSocketWithStore<WasmState> for HasSelf<WasmState> {
    async fn send(
        store: &Accessor<WasmState, Self>,
        socket: Resource<Socket>,
        data: Option<Data>,
    ) -> wasmtime::Result<Result<(), Fault>> {
        let writer =
            store.with(|mut access| access.get().table().get(&socket).map(|s| s.writer.clone()))?;
        let Ok(mut writer) = writer.try_lock() else {
            return Ok(Err(Fault::Busy));
        };
        let message = match message(data) {
            Ok(message) => message,
            Err(error) => return Ok(Err(error)),
        };
        Ok(writer.send(message).await.map_err(|_| Fault::Transport))
    }

    async fn receive(
        store: &Accessor<WasmState, Self>,
        socket: Resource<Socket>,
    ) -> wasmtime::Result<Result<Data, Fault>> {
        let reader =
            store.with(|mut access| access.get().table().get(&socket).map(|s| s.reader.clone()))?;
        let Ok(mut reader) = reader.try_lock() else {
            return Ok(Err(Fault::Busy));
        };
        Ok(receive(&mut reader).await)
    }

    fn drop(mut store: Access<WasmState, Self>, socket: Resource<Socket>) -> wasmtime::Result<()> {
        store.get().table().delete(socket)?;
        Ok(())
    }
}
