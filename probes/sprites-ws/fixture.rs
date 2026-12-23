//! The real component and wrapper, with only the remote service replaced.

mod transport;

use super::{Offline, Wasm, WasmCredentials, WasmEnvironment, WasmWorkspaces};
use core::time::Duration;
use fleet_core::Configured;
use fleet_kit::{ProcessEvent, WorkspaceCommand, WorkspaceContext, WorkspaceExit};
use futures_util::{FutureExt as _, SinkExt as _, StreamExt as _, future};
use std::{path::Path, process::Stdio};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _, DuplexStream},
    process::Command,
    sync::mpsc,
};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{
        Message,
        handshake::server::{Request, Response},
        protocol::{CloseFrame, frame::coding::CloseCode},
    },
};
use wasmtime::component::HasSelf;

type Listener = mpsc::Receiver<DuplexStream>;
type Socket = WebSocketStream<DuplexStream>;
const START: &str = r#"IFS= read -r -d '' script && exec python3 -I -S -c "$script" stream"#;
const STOP: &str =
    r#"IFS= read -r -d '' script && IFS= read -r -d '' id && exec bash -c "$script" bash "$id""#;

#[tokio::test]
#[ignore = "build the ws-probe Sprites component first"]
async fn websocket_children() {
    let mut wasm = Wasm::new().unwrap();
    transport::websocket::add_to_linker::<_, HasSelf<_>>(&mut wasm.linker, |state| state).unwrap();
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(
        "../target/sprites-ws-probe/wasm32-unknown-unknown/release/fleet_plugin_sprites.wasm",
    );
    let component = wasm.compile(&std::fs::read(path).unwrap()).unwrap();
    let instance = wasm.linker.instantiate_pre(&component.component).unwrap();
    let (tx, mut rx) = mpsc::channel(1);
    let environment = WasmEnvironment {
        config: r#"{"api_beta":"2026-12-01"}"#.into(),
        websocket: Some(("https://api.sprites.dev".parse().unwrap(), tx)),
        credentials: Some(WasmCredentials::new(Offline)),
        ..WasmEnvironment::default()
    };
    let denied = WasmEnvironment {
        websocket: None,
        origins: crate::WasmOrigins::new(vec!["https://api.sprites.dev".parse().unwrap()]),
        ..environment.clone()
    };
    let denied = WasmWorkspaces::new(instance.clone(), denied, None).unwrap();
    let unsigned = WasmEnvironment {
        credentials: None,
        ..environment.clone()
    };
    let unsigned = WasmWorkspaces::new(instance.clone(), unsigned, None).unwrap();
    let provider = WasmWorkspaces::new(instance, environment, None).unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        let service = async {
            let mut tasks = Vec::new();
            for bootstrap in [START, START, START, START, START, START, STOP, STOP, START] {
                let socket = accept(&mut rx, bootstrap).await;
                tasks.push(tokio::spawn(exec(socket, bootstrap)));
            }
            for task in tasks {
                task.await.unwrap();
            }
        };
        future::join(super::exchange(&provider, None), service).await;
        eprintln!("shared child suite: 7 starts, 2 cancellations, no HTTP grant");
        let context = WorkspaceContext {
            workspace: Configured {
                name: "sprites:default".into(),
                config: serde_json::from_str(r#"{"sprite":"dev"}"#).unwrap(),
            },
            agent_id: 1.into(),
            id: ((2_u128 << 64) | u128::from(std::process::id())).into(),
        };
        for (provider, message) in [(&denied, "origin denied"), (&unsigned, "credentials")] {
            let cmd = command("denied", "exit 0");
            let error = provider
                .spawn("default", &context, false, &cmd)
                .await
                .err()
                .unwrap();
            assert!(error.to_string().contains(message), "{error}");
        }
        assert!(rx.is_empty());
        after_drop(&provider, &context, &mut rx).await;
        pressure(&provider, &context, &mut rx).await;
        errors(&provider, &context, &mut rx).await;
        assert!(rx.is_empty());
    })
    .await
    .unwrap();
}

#[expect(clippy::result_large_err, reason = "tungstenite callback signature")]
async fn handshake(rx: &mut Listener, bootstrap: &str, reject: Option<u16>) -> Option<Socket> {
    let stream = rx.recv().await.unwrap();
    let result = tokio_tungstenite::accept_hdr_async(stream, |req: &Request, res: Response| {
        assert_eq!(req.method(), "GET");
        assert_eq!(req.headers()["host"], "api.sprites.dev");
        assert_eq!(req.headers()["authorization"], "Bearer offline");
        assert_eq!(req.headers()["sprites-api-version"], "2026-12-01");
        assert!(!req.headers().contains_key("sprites-api-beta"));
        assert_eq!(req.uri().path(), "/v1/sprites/dev/exec");
        let query = form_urlencoded::parse(req.uri().query().unwrap().as_bytes())
            .into_owned()
            .collect::<Vec<_>>();
        assert_eq!(
            query,
            ["bash", "-c", bootstrap].map(|s| ("cmd".into(), s.to_owned()))
        );
        if let Some(status) = reject {
            return Err(http::Response::builder()
                .status(status)
                .header("www-authenticate", "Bearer")
                .header("location", "wss://api.sprites.dev/replay")
                .body(None)
                .unwrap());
        }
        Ok(res)
    })
    .await;
    if reject.is_some() {
        assert!(result.is_err());
        None
    } else {
        Some(result.unwrap())
    }
}

async fn accept(rx: &mut Listener, bootstrap: &str) -> Socket {
    let mut socket = handshake(rx, bootstrap, None).await.unwrap();
    socket
        .send(Message::text(
            r#"{"type":"session_info","session_id":"s1","tty":false}"#,
        ))
        .await
        .unwrap();
    socket
}

fn launch(bootstrap: &str) -> tokio::process::Child {
    Command::new("bash")
        .args(["-c", bootstrap])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap()
}

async fn exec(socket: Socket, bootstrap: &str) {
    let mut child = launch(bootstrap);
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let (mut send, mut receive) = socket.split();
    let upload = async move {
        while let Some(Ok(message)) = receive.next().await {
            let Message::Binary(data) = message else {
                panic!("expected binary input")
            };
            match data.as_ref() {
                [0, bytes @ ..] if bytes.len() <= 32768 => stdin.write_all(bytes).await.unwrap(),
                [4] => break,
                _ => panic!("unexpected stdin message"),
            }
        }
        drop(stdin);
    };
    let download = async move {
        let mut buffer = [1; 2050];
        loop {
            let n = stdout.read(&mut buffer[1..]).await.unwrap();
            if n == 0 {
                break;
            }
            if send
                .send(Message::binary(buffer[..=n].to_vec()))
                .await
                .is_err()
            {
                break;
            }
        }
        let status = child.wait().await.unwrap();
        let code = u8::try_from(status.code().unwrap()).unwrap();
        // Failed launches can already have returned the launcher diagnostic.
        let result = send.send(Message::binary(vec![3, code])).await;
        if code == 0 {
            result.unwrap();
        }
    };
    tokio::pin!(download);
    tokio::select! {
        () = upload => download.await,
        () = &mut download => (),
    }
}

fn command(id: &str, script: &str) -> WorkspaceCommand {
    WorkspaceCommand {
        id: id.into(),
        program: "bash".into(),
        args: vec!["-c".into(), script.into()],
        cwd: Some("/".into()),
        env: [("KEY".into(), "not for the URL".into())].into(),
        pipe_stdin: true,
        timeout_ms: 10000,
        output_limit: None,
    }
}

async fn input(socket: &mut Socket) -> Vec<u8> {
    let Message::Binary(data) = socket.next().await.unwrap().unwrap() else {
        panic!()
    };
    data.strip_prefix(&[0]).unwrap().to_vec()
}

async fn after_drop(provider: &WasmWorkspaces, context: &WorkspaceContext, rx: &mut Listener) {
    let cmd = command("dropped", "printf '%s' \"$KEY\"; exec sleep 30");
    let remote = async {
        let mut socket = accept(rx, START).await;
        let mut child = launch(START);
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(&input(&mut socket).await).await.unwrap();
        let stdout = child.stdout.as_mut().unwrap();
        let mut ready = [0; 6];
        stdout.read_exact(&mut ready).await.unwrap();
        assert_eq!(&ready, b"ready\n");
        socket
            .send(Message::binary(b"\x01ready\n".to_vec()))
            .await
            .unwrap();
        assert_eq!(
            socket.next().await.unwrap().unwrap(),
            Message::binary(vec![4])
        );
        drop(stdin);
        let mut data = [1; 128];
        let n = stdout.read(&mut data[1..]).await.unwrap();
        socket
            .send(Message::binary(data[..=n].to_vec()))
            .await
            .unwrap();
        assert!(socket.next().await.unwrap().is_err());
        assert!(child.try_wait().unwrap().is_none());
        child
    };
    let client = async {
        let child = provider
            .spawn("default", context, false, &cmd)
            .await
            .unwrap();
        child.send(Some(Vec::new())).await.unwrap();
        child.send(None).await.unwrap();
        assert!(child.send(Some(vec![1])).await.is_err());
        assert_eq!(
            child.next().await.unwrap(),
            ProcessEvent::Stdout(b"not for the URL".to_vec())
        );
        drop(child);
    };
    let ((), child) = future::join(client, remote).await;
    let (result, ()) = future::join(provider.cancel("default", context, &cmd.id), async {
        exec(accept(rx, STOP).await, STOP).await;
    })
    .await;
    result.unwrap();
    let output = child.wait_with_output().await.unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout, b"exit 137\n");
    let key = "e7cd9c3ab5da1895f52abfece688c0f136a26c348f0619bdf724a9e1667b747f";
    std::fs::remove_dir(format!(
        "/tmp/fleet-exec-{:032x}-{key}.stop",
        u128::from(context.id)
    ))
    .unwrap();
    eprintln!("disconnect after EOF: still running; fresh Store cancel: wrapper reports 137");
}

async fn pressure(provider: &WasmWorkspaces, context: &WorkspaceContext, rx: &mut Listener) {
    let cmd = command("pressure", "head -c 1048576 /dev/zero; cat; exit 9");
    let (result, (socket, mut child)) =
        future::join(provider.spawn("default", context, false, &cmd), async {
            let mut socket = accept(rx, START).await;
            let mut child = launch(START);
            child
                .stdin
                .as_mut()
                .unwrap()
                .write_all(&input(&mut socket).await)
                .await
                .unwrap();
            let mut ready = [0; 6];
            child
                .stdout
                .as_mut()
                .unwrap()
                .read_exact(&mut ready)
                .await
                .unwrap();
            assert_eq!(&ready, b"ready\n");
            socket
                .send(Message::binary(b"\x01ready\n".to_vec()))
                .await
                .unwrap();
            (socket, child)
        })
        .await;
    let process = result.unwrap();
    let stdout = child.stdout.as_mut().unwrap();
    let mut buffer = vec![1; 16385];
    stdout.read_exact(&mut buffer[1..]).await.unwrap();
    let (mut socket, mut receive) = socket.split();
    let first = Message::binary(buffer.clone());
    let pending = async move {
        socket.send(first).await.unwrap();
        socket
    };
    tokio::pin!(pending);
    assert!(pending.as_mut().now_or_never().is_none());
    process.send(None).await.unwrap();
    assert_eq!(
        receive.next().await.unwrap().unwrap(),
        Message::binary(vec![4])
    );
    drop(child.stdin.take());
    assert!(pending.as_mut().now_or_never().is_none());
    assert!(child.try_wait().unwrap().is_none());
    let pump = async {
        let mut socket = pending.await;
        let mut stdout = child.stdout.take().unwrap();
        loop {
            let n = stdout.read(&mut buffer[1..]).await.unwrap();
            if n == 0 {
                break;
            }
            socket
                .send(Message::binary(buffer[..=n].to_vec()))
                .await
                .unwrap();
        }
        assert!(child.wait().await.unwrap().success());
        socket.send(Message::binary(vec![3, 0])).await.unwrap();
    };
    let drain = async {
        let mut total = 0_usize;
        loop {
            match process.next().await.unwrap() {
                ProcessEvent::Stdout(bytes) => {
                    assert!(bytes.iter().all(|&b| b == 0));
                    total = total.checked_add(bytes.len()).unwrap();
                }
                ProcessEvent::Exit(WorkspaceExit::Code(9)) => break,
                event => panic!("unexpected event: {event:?}"),
            }
        }
        assert_eq!(total, 1 << 20);
    };
    future::join(pump, drain).await;
    eprintln!("16 KiB WS write pending before next; drained 1 MiB losslessly then exit 9");
}

async fn scripted(rx: &mut Listener) -> Socket {
    let mut socket = accept(rx, START).await;
    input(&mut socket).await;
    socket
        .send(Message::Ping(b"check".as_slice().into()))
        .await
        .unwrap();
    assert_eq!(
        socket.next().await.unwrap().unwrap(),
        Message::Pong(b"check".as_slice().into())
    );
    socket
        .send(Message::binary(b"\x01ready\n".to_vec()))
        .await
        .unwrap();
    socket
}

async fn errors(provider: &WasmWorkspaces, context: &WorkspaceContext, rx: &mut Listener) {
    let cmd = command("scripted", "exit 0");
    let spawn = || provider.spawn("default", context, false, &cmd);
    let (cancel, _) = future::join(
        provider.cancel("default", context, "absent"),
        handshake(rx, STOP, Some(404)),
    )
    .await;
    cancel.unwrap();
    let (cancel, ()) = future::join(provider.cancel("default", context, "busy"), async {
        let mut socket = accept(rx, STOP).await;
        input(&mut socket).await;
        assert_eq!(
            socket.next().await.unwrap().unwrap(),
            Message::binary(vec![4])
        );
        socket
            .send(Message::binary(
                b"\x02command did not acknowledge cancellation".to_vec(),
            ))
            .await
            .unwrap();
        socket.send(Message::binary(vec![3, 1])).await.unwrap();
    })
    .await;
    assert!(
        cancel
            .unwrap_err()
            .to_string()
            .contains("did not acknowledge")
    );
    for code in [401, 403, 302] {
        let (result, _) = future::join(spawn(), handshake(rx, START, Some(code))).await;
        assert!(
            result
                .err()
                .unwrap()
                .to_string()
                .contains(&format!("HTTP {code}"))
        );
        assert!(rx.is_empty());
    }
    assert_eq!(super::REJECTIONS.load(super::Ordering::Relaxed), 2);
    for (message, expected) in [
        (
            Message::binary(b"\x02missing supervisor".to_vec()),
            "missing supervisor",
        ),
        (Message::binary(b"\x01exit 0\n".to_vec()), "status"),
        (Message::binary(vec![3, 0]), "premature"),
        (Message::binary(vec![1; 1024 * 1024 + 1]), "too large"),
        (Message::text(r#"{"type":"error"}"#), "control"),
        (
            Message::Close(Some(CloseFrame {
                code: CloseCode::Restart,
                reason: "sprite_restarting".into(),
            })),
            "1012",
        ),
    ] {
        let (result, mut socket) = future::join(spawn(), scripted(rx)).await;
        let child = result.unwrap();
        let peer = async {
            let sent = socket.send(message).await;
            if expected != "too large" {
                sent.unwrap();
            }
            if expected == "status" {
                socket.send(Message::binary(vec![3])).await.unwrap();
            }
        };
        let (result, ()) = future::join(child.next(), peer).await;
        let error = result.unwrap_err();
        assert!(error.contains(expected), "{error}");
        assert!(rx.is_empty());
    }
    let (result, mut socket) = future::join(spawn(), scripted(rx)).await;
    let child = result.unwrap();
    let peer = async {
        assert_eq!(input(&mut socket).await, vec![7; 32768]);
        socket
            .send(Message::binary(b"\x01exit 17\n".to_vec()))
            .await
            .unwrap();
        socket.send(Message::binary(vec![3, 0])).await.unwrap();
    };
    let ((write, read), ()) = future::join(
        future::join(child.send(Some(vec![7; 256 * 1024])), child.next()),
        peer,
    )
    .await;
    assert!(write.is_err());
    assert_eq!(read.unwrap(), ProcessEvent::Exit(WorkspaceExit::Code(17)));
    eprintln!(
        "ping/pong; 401/403/302, malformed/early status, oversized message, text error, 1012: errors, no replay; exit releases blocked send"
    );
}
