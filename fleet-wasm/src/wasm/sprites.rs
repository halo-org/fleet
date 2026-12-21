//! The same worker as the host test, with only a Sprites workspace behind the binding.

#[path = "../../tests/fixtures/session.rs"]
mod session;
mod transport;

use self::session::{Fixed, object};
use super::Wasm;
use crate::{
    WasmCapabilities, WasmComponent, WasmCredentials, WasmError, WasmRegistry, WasmWorkspaceAccess,
};
use core::{convert::Infallible, net::Ipv4Addr, time::Duration};
use fleet_core::{Configured, Error as _, JsonObject};
use fleet_kit::{
    Credential, Credentials, WorkspaceBinding, WorkspaceCommand, WorkspaceContext, Workspaces as _,
    WorkspacesErrorKind,
};
use futures_util::{FutureExt as _, SinkExt as _, StreamExt as _, future};
use serde_json::json;
use std::{fs, io::Read as _, path::PathBuf};
use tokio::{
    net::{TcpListener, TcpSocket, TcpStream},
    time::timeout,
};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{
        Message,
        handshake::server::{Request, Response},
    },
};
use wasmtime::component::HasSelf;

type Socket = WebSocketStream<TcpStream>;

struct Offline;

impl Credentials for Offline {
    type Error = Infallible;

    fn get(
        &self,
        name: &str,
    ) -> impl Future<Output = Result<Option<Credential>, Infallible>> + Send {
        assert_eq!(name, "sprites");
        future::ready(Ok(Some(Credential::ApiKey("offline".into()))))
    }
    #[expect(
        clippy::unused_async_trait_impl,
        reason = "unexpected in the offline fixture"
    )]
    async fn reject(&self, _: &str, _: Option<&str>, _: Option<&str>) -> Result<bool, Infallible> {
        panic!("no retry")
    }
}

#[test]
#[ignore = "build Sprites with probe and the worker first; see DUPLEX.md"]
fn websocket_workspace_child() {
    let mut wasm = Wasm::new().unwrap();
    transport::websocket::add_to_linker::<_, HasSelf<_>>(&mut wasm.linker, |state| state).unwrap();
    let load = |name| {
        let dir = PathBuf::from(std::env::var_os("FLEET_TEST_WASM").unwrap());
        wasm.compile(&fs::read(dir.join(format!("{name}.wasm"))).unwrap())
            .unwrap()
    };
    let sprites = load("fleet_plugin_sprites");
    let worker = load("fleet_wasm_test_worker");
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            for version in [None, Some("2026-12-01")] {
                timeout(
                    Duration::from_secs(15),
                    run(&wasm, &sprites, &worker, version),
                )
                .await
                .unwrap();
            }
        });
}

async fn run(wasm: &Wasm, sprites: &WasmComponent, worker: &WasmComponent, version: Option<&str>) {
    let tcp = TcpSocket::new_v4().unwrap();
    tcp.set_recv_buffer_size(16 * 1024).unwrap();
    tcp.set_send_buffer_size(16 * 1024).unwrap();
    tcp.bind((Ipv4Addr::LOCALHOST, 0).into()).unwrap();
    let peer = Peer {
        listener: tcp.listen(4).unwrap(),
        version,
    };
    let port = peer.listener.local_addr().unwrap().port();
    let config = object(json!({ "api_beta": version }));
    let registry = WasmRegistry::new();
    for (name, websocket_port) in [("sprites", Some(port)), ("denied", None)] {
        let provider = wasm
            .provider(
                sprites,
                &config,
                WasmCapabilities {
                    websocket_port,
                    credentials: Some(WasmCredentials::new(Offline)),
                    ..WasmCapabilities::default()
                },
            )
            .unwrap();
        registry.insert(name, provider).unwrap();
    }
    let context = WorkspaceContext {
        workspace: Configured {
            name: "sprites:default".into(),
            config: object(json!({ "sprite": "fixture" })),
        },
        id: 777.into(),
        agent_id: 9.into(),
    };
    let fixed = Fixed {
        registry,
        binding: WorkspaceBinding {
            context,
            directory: None,
        },
    };
    let prompts = WasmRegistry::new();
    let provider = wasm
        .provider(
            worker,
            &JsonObject::new(),
            WasmCapabilities {
                workers: true,
                workspace_access: Some(WasmWorkspaceAccess::fixed(fixed.clone())),
                ..WasmCapabilities::default()
            },
        )
        .unwrap();
    prompts.insert("worker", provider).unwrap();
    let ((), mut orphan) = future::join(session::steps(&prompts), peer.worker()).await;
    assert!(orphan.next().now_or_never().is_none());
    prompts.shutdown().await;
    disconnected(&mut orphan).await;
    failures(&fixed, &peer).await;
    assert!(peer.listener.accept().now_or_never().is_none());
    eprintln!(
        "{}: two calls, exit, blocked I/O, drop, shutdown, errors OK",
        version.unwrap_or("legacy")
    );
}

struct Peer<'a> {
    listener: TcpListener,
    version: Option<&'a str>,
}

impl Peer<'_> {
    #[expect(
        clippy::result_large_err,
        reason = "tungstenite handshake callback signature"
    )]
    async fn accept(&self, program: &str, args: &str) -> Socket {
        let (tcp, _) = self.listener.accept().await.unwrap();
        tcp.set_nodelay(true).unwrap();
        let mut query = format!("cmd={program}{args}");
        if self.version.is_none() {
            query.push_str("&path=");
            query.push_str(program);
            query.push_str("&stdin=true");
        }
        let mut ws = tokio_tungstenite::accept_hdr_async(tcp, |req: &Request, res: Response| {
            assert_eq!(req.headers()["authorization"], "Bearer offline");
            assert_eq!(
                req.headers()
                    .get("sprites-api-version")
                    .map(|h| h.to_str().unwrap()),
                self.version
            );
            assert!(!req.headers().contains_key("sprites-api-beta"));
            assert_eq!(req.uri().path(), "/v1/sprites/fixture/exec");
            assert_eq!(req.uri().query().unwrap(), query);
            Ok(res)
        })
        .await
        .unwrap();
        let info = json!({ "type": "session_info", "session_id": "1847", "tty": false });
        ws.send(Message::text(info.to_string())).await.unwrap();
        ws
    }

    async fn dialogue(&self) {
        let mut ws = self
            .accept("%2Fusr%2Fbin%2Fpython3", "&cmd=-I&cmd=relay.py")
            .await;
        assert_eq!(binary(&mut ws).await, b"\0{\"step\":1}");
        let input = vec![0; 1 + 32 * 1024];
        assert_eq!(binary(&mut ws).await, input);
        for _ in 0..32 {
            send(&mut ws, [&[2][..], &vec![255; 16 * 1024]].concat()).await;
        }
        for _ in 1..16 {
            assert_eq!(binary(&mut ws).await, input);
        }
        let mut nonce = [0; 16];
        fs::File::open("/dev/urandom")
            .unwrap()
            .read_exact(&mut nonce)
            .unwrap();
        for part in nonce.chunks(7) {
            send(&mut ws, [&[1], part].concat()).await;
        }
        assert_eq!(binary(&mut ws).await, [&[0][..], &nonce].concat());
        assert_eq!(binary(&mut ws).await, b"\0{\"step\":2}");
        assert_eq!(binary(&mut ws).await, [4]);
        send(&mut ws, b"\x01verified".to_vec()).await;
        send(&mut ws, vec![3, 7]).await;
        disconnected(&mut ws).await;
    }

    async fn worker(&self) -> Socket {
        self.dialogue().await;
        let mut early = self
            .accept(
                "%2Fbin%2Fsh",
                "&cmd=-c&cmd=head%20-c%201%20%3E%2Fdev%2Fnull%3B%20exit%209",
            )
            .await;
        let first = binary(&mut early).await;
        assert_eq!(first, [&[0][..], &vec![1; 32 * 1024]].concat());
        send(&mut early, vec![3, 9]).await;
        // Don't read or close until the worker has seen exit AND its write has resolved.
        let mut blocked = self
            .accept(
                "%2Fbin%2Fsh",
                concat!(
                    "&cmd=-c&cmd=head%20-c%201%20%3E%2Fdev%2Fnull%3B%20",
                    "%28sleep%202%3B%20touch%20delivered%29%20%26%20printf%20ready%3B%20wait"
                ),
            )
            .await;
        incomplete(&mut early).await;
        assert_eq!(binary(&mut blocked).await, first);
        send(&mut blocked, b"\x01ready".to_vec()).await;
        let mut orphan = self
            .accept(
                "%2Fbin%2Fsh",
                "&cmd=-c&cmd=%28sleep%202%3B%20touch%20orphan%29%20%26%20printf%20ready%3B%20wait",
            )
            .await;
        send(&mut orphan, b"\x01ready".to_vec()).await;
        incomplete(&mut blocked).await;
        orphan
    }
}

async fn binary(ws: &mut Socket) -> Vec<u8> {
    let Message::Binary(data) = ws.next().await.unwrap().unwrap() else {
        panic!("expected binary")
    };
    data.to_vec()
}

async fn send(ws: &mut Socket, bytes: Vec<u8>) {
    ws.send(Message::binary(bytes)).await.unwrap();
}

async fn incomplete(ws: &mut Socket) {
    let mut frames = 1_usize;
    while let Some(Ok(message)) = ws.next().await {
        let Message::Binary(data) = message else {
            panic!("unexpected control")
        };
        assert_eq!(data.first(), Some(&0));
        frames = frames.saturating_add(1);
    }
    assert!(frames < 16);
}

async fn disconnected(ws: &mut Socket) {
    assert!(matches!(ws.next().await, None | Some(Err(_))));
}

async fn failures(fixed: &Fixed, peer: &Peer<'_>) {
    let context = &fixed.binding.context;
    let registry = &fixed.registry;
    let command = WorkspaceCommand {
        id: "probe".into(),
        program: "fixture".into(),
        args: Vec::new(),
        env: std::collections::BTreeMap::new(),
        cwd: None,
    };
    let mut denied = context.clone();
    denied.workspace.name = "denied:default".into();
    let error = registry
        .spawn(&denied, false, &command)
        .await
        .err()
        .unwrap();
    assert_eq!(error.to_string(), "WebSocket denied");
    let error = registry.spawn(context, true, &command).await.err().unwrap();
    let kind: WorkspacesErrorKind = error.kind();
    assert_eq!(kind, WorkspacesErrorKind::UnsafeToRetry);
    let custom = WorkspaceCommand {
        cwd: Some("other".into()),
        ..command.clone()
    };
    let error = registry.spawn(context, false, &custom).await.err().unwrap();
    let kind: WorkspacesErrorKind = error.kind();
    assert_eq!(kind, WorkspacesErrorKind::InvalidConfiguration);
    for mode in ["bad", "lost", "drop"] {
        let command = WorkspaceCommand {
            id: mode.into(),
            ..command.clone()
        };
        let (child, mut ws) = future::join(
            registry.spawn(context, false, &command),
            peer.accept("fixture", ""),
        )
        .await;
        let child = child.unwrap();
        match mode {
            "bad" => {
                send(&mut ws, vec![3]).await;
                assert_eq!(child.next().await.unwrap_err(), "invalid exec message");
            }
            "lost" => {
                ws.close(None).await.unwrap();
                assert_eq!(child.next().await.unwrap_err(), "WebSocket lost");
            }
            _ => {
                ws.send(Message::Ping("read".into())).await.unwrap();
                let future::Either::Right((reply, pending)) =
                    future::select(child.next(), ws.next()).await
                else {
                    panic!("unexpected process event")
                };
                assert_eq!(reply.unwrap().unwrap(), Message::Pong("read".into()));
                drop(pending);
                drop(child);
                disconnected(&mut ws).await;
            }
        }
    }
}
