#![expect(
    clippy::result_large_err,
    reason = "tungstenite requires an HTTP error response"
)]

use super::{Fault, Grant, Message, Probe, Request, WasmState};
use crate::{Wasm, WasmComponent, WasmEnvironment, WasmOrigins};
use core::{assert_matches, time::Duration};
use futures_util::{FutureExt as _, SinkExt as _, StreamExt as _, future};
use log::LevelFilter;
use std::{path::Path, process::Command};
use tokio::{
    io::AsyncReadExt as _,
    net::{TcpListener, TcpStream},
    time::timeout,
};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{
        Error,
        handshake::server,
        protocol::{CloseFrame, frame::coding::CloseCode},
    },
};
use wasmtime::component::HasSelf;

fn grant(origin: &str) -> Grant {
    Grant {
        origin: origin.parse().unwrap(),
        headers: &["authorization", "x-version"],
    }
}

#[test]
fn upgrade_checks_the_entire_origin_before_dialing() {
    let check = |origin: &str, url: &str| {
        super::request(
            Some(&grant(origin)),
            Request {
                url: url.into(),
                headers: vec![],
                inspect: None,
            },
            LevelFilter::Off,
        )
        .is_ok()
    };
    let wildcard = "https://*.example.com";
    assert!(check(wildcard, "wss://A.b.example.com:443/path?q=@"));
    assert!(check("https://[::1]:8080", "wss://[::1]:8080/"));
    for url in [
        "wss://example.com/",
        "wss://a.example.com.invalid/",
        "wss://a.example.com:0443/",
        "wss://a.example.com:444/",
        "wss://user@a.example.com/",
        "wss://a.example.com/#fragment",
        "ws://a.example.com/",
        "https://a.example.com/",
    ] {
        assert!(!check(wildcard, url), "{url}");
    }
    assert!(!check("http://a.example.com", "ws://a.example.com/"));
    assert!(!check("http://127.0.0.1", "wss://127.0.0.1:80/"));
}

#[test]
fn only_approved_headers_are_sent_and_debug_is_redacted() {
    let grant = grant("https://example.com");
    let request = |headers: &[(&str, &str)], logging| {
        super::request(
            Some(&grant),
            Request {
                url: "wss://example.com/".into(),
                headers: headers.iter().map(|&(k, v)| (k.into(), v.into())).collect(),
                inspect: None,
            },
            logging,
        )
    };
    let auth = ("Authorization", "Bearer fixture");
    assert_matches!(request(&[auth], LevelFilter::Trace), Err(Fault::Denied));
    let (upgrade, _) = request(&[auth], LevelFilter::Info).unwrap();
    assert!(!format!("{upgrade:?}").contains("fixture"));
    for key in [
        "host",
        "Connection",
        "Upgrade",
        "Origin",
        "Sec-WebSocket-Key",
        "Sec-WebSocket-Extensions",
        "Content-Length",
        "Proxy-Authorization",
        "authorization",
    ] {
        assert_matches!(
            request(&[auth, (key, "x")], LevelFilter::Info),
            Err(Fault::Denied)
        );
    }
    assert_matches!(
        request(&[("Authorization", "x\r\nHost: y")], LevelFilter::Info),
        Err(Fault::InvalidRequest)
    );
}

fn build() -> Vec<u8> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let target = root.join("target/websocket-fixture");
    let status = Command::new(env!("CARGO"))
        .current_dir(root)
        .args([
            "build",
            "--offline",
            "--locked",
            "--release",
            "-p",
            "fleet-wasm-test-websocket",
            "--target",
            "wasm32-unknown-unknown",
            "--target-dir",
        ])
        .arg(&target)
        .status()
        .unwrap();
    assert!(status.success());
    std::fs::read(target.join("wasm32-unknown-unknown/release/fleet_wasm_test_websocket.wasm"))
        .unwrap()
}

#[tokio::test]
#[ignore = "loopback probe, see tests/websocket/README.md"]
async fn websocket_guest() {
    let mut wasm = Wasm::new().unwrap();
    Probe::add_to_linker::<_, HasSelf<_>>(&mut wasm.linker, |state| state).unwrap();
    let component = wasm.compile(&build()).unwrap();
    for case in [
        "denied",
        "streams-denied",
        "401",
        "302",
        "timeout",
        "extension",
        "duplex",
        "streams-duplex",
        "blocked",
        "streams-blocked",
        "oversize",
        "streams-oversize",
        "close",
        "lost",
        "cancel",
        "streams-cancel",
        "drop",
        "store",
        "streams-store",
    ] {
        eprintln!("{case}");
        timeout(Duration::from_secs(15), run(&wasm, &component, case))
            .await
            .unwrap();
    }
}

async fn run(wasm: &Wasm, component: &WasmComponent, case: &str) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let origin = format!("http://{address}");
    let url = format!("ws://{address}/channel?secret=private");
    let mut state = WasmState::new(
        WasmEnvironment {
            origins: WasmOrigins::new(vec![origin.parse().unwrap()]),
            ..WasmEnvironment::default()
        },
        None,
    );
    let scenario = case.strip_prefix("streams-").unwrap_or(case);
    if scenario != "denied" {
        *state.websockets() = Some(grant(&origin));
    }
    let mut store = state.into_store(&wasm.engine);
    let probe = Probe::instantiate_async(&mut store, &component.component, &wasm.linker)
        .await
        .unwrap();
    let call = store
        .run_concurrent(async |accessor| probe.call_run(accessor, url, case.into()).await.unwrap());
    match scenario {
        "denied" => assert_matches!(call.await.unwrap().unwrap_err(), Fault::Denied),
        "timeout" => {
            let (result, (mut tcp, _)) =
                future::join(call, async { listener.accept().await.unwrap() }).await;
            assert_matches!(result.unwrap().unwrap_err(), Fault::Timeout);
            let mut request = Vec::new();
            tcp.read_to_end(&mut request).await.unwrap();
            assert!(request.starts_with(b"GET "));
        }
        "store" => {
            let mut peer = tokio::select! {
                result = call => panic!("unexpected completion: {result:?}"),
                peer = async {
                    let mut peer = accept(&listener).await;
                    ping(&mut peer).await;
                    peer
                } => peer,
            };
            drop(store);
            disconnected(&mut peer).await;
        }
        "blocked" => {
            let (result, mut peer) = future::join(call, async {
                let mut peer = accept(&listener).await;
                download(&mut peer).await;
                peer
            })
            .await;
            result.unwrap().unwrap();
            partial_upload(&mut peer).await;
        }
        "extension" => {
            let (result, _peer) = future::join(call, unsolicited_extension(&listener)).await;
            assert_matches!(result.unwrap().unwrap_err(), Fault::Transport);
        }
        "401" | "302" => {
            let status = scenario.parse().unwrap();
            let (result, ()) = future::join(call, reject(&listener, status)).await;
            assert_matches!(result.unwrap().unwrap_err(), Fault::Http(code) if code == status);
        }
        _ => {
            let (result, ()) = future::join(call, exchange(&listener, scenario)).await;
            result.unwrap().unwrap();
        }
    }
    assert!(listener.accept().now_or_never().is_none());
}

async fn unsolicited_extension(listener: &TcpListener) -> Peer {
    let (tcp, _) = listener.accept().await.unwrap();
    tokio_tungstenite::accept_hdr_async(
        tcp,
        |_: &server::Request, mut response: server::Response| {
            response.headers_mut().insert(
                "sec-websocket-extensions",
                "permessage-deflate".parse().unwrap(),
            );
            Ok(response)
        },
    )
    .await
    .unwrap()
}

async fn reject(listener: &TcpListener, status: u16) {
    let address = listener.local_addr().unwrap();
    let (tcp, _) = listener.accept().await.unwrap();
    let result =
        tokio_tungstenite::accept_hdr_async(tcp, |_: &server::Request, _: server::Response| {
            Err(http::Response::builder()
                .status(status)
                .header("location", format!("ws://{address}/again"))
                .body(Some("private response".into()))
                .unwrap())
        })
        .await;
    assert_matches!(result, Err(Error::Http(_)));
}

type Peer = WebSocketStream<TcpStream>;

async fn accept(listener: &TcpListener) -> Peer {
    let (tcp, _) = listener.accept().await.unwrap();
    tokio_tungstenite::accept_hdr_async(
        tcp,
        |request: &server::Request, mut response: server::Response| {
            assert_eq!(request.uri(), "/channel?secret=private");
            assert_eq!(request.headers()["authorization"], "Bearer fixture");
            assert_eq!(request.headers()["x-version"], "1");
            response
                .headers_mut()
                .insert("x-feature", "duplex".parse().unwrap());
            Ok(response)
        },
    )
    .await
    .unwrap()
}

async fn ping(peer: &mut Peer) {
    peer.send(Message::Ping(b"probe".as_slice().into()))
        .await
        .unwrap();
    let reply = peer.next().await.unwrap().unwrap();
    assert_eq!(reply, Message::Pong(b"probe".as_slice().into()));
}

async fn disconnected(peer: &mut Peer) {
    let mut byte = [0];
    assert_eq!(peer.get_mut().read(&mut byte).await.unwrap(), 0);
}

const MIB: usize = 1024 * 1024;

async fn partial_upload(peer: &mut Peer) {
    let mut received = 0_usize;
    while let Some(Ok(message)) = peer.next().await {
        received = received.checked_add(message.len()).unwrap();
    }
    assert!((1..8 * MIB).contains(&received));
}

async fn download(peer: &mut Peer) {
    for i in 8..16 {
        peer.send(Message::binary(vec![i; MIB])).await.unwrap();
    }
}

async fn exchange(listener: &TcpListener, case: &str) {
    let mut peer = accept(listener).await;
    match case {
        "duplex" => {
            download(&mut peer).await;
            for i in 0..8 {
                let data = peer.next().await.unwrap().unwrap();
                assert!(data.is_binary());
                assert_eq!(data.len(), MIB);
                assert!(data.into_data().iter().all(|&byte| byte == i));
            }
            ping(&mut peer).await;
            peer.send(Message::text("done")).await.unwrap();
            assert_matches!(peer.next().await, Some(Ok(Message::Close(None))));
            assert!(peer.next().await.is_none());
        }
        "oversize" => peer.send(Message::binary(vec![0; MIB + 1])).await.unwrap(),
        "close" => {
            let close = CloseFrame {
                code: CloseCode::Restart,
                reason: "private reason".into(),
            };
            peer.close(Some(close.clone())).await.unwrap();
            assert_eq!(
                peer.next().await.unwrap().unwrap(),
                Message::Close(Some(close))
            );
        }
        "lost" => drop(peer),
        "cancel" => {
            assert_eq!(peer.next().await.unwrap().unwrap(), Message::text("cancel"));
            disconnected(&mut peer).await;
        }
        "drop" => disconnected(&mut peer).await,
        _ => panic!(),
    }
}
