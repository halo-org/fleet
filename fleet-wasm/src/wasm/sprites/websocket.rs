use super::{Offline, Wasm, WasmCredentials, WasmEnvironment, WasmOrigins, WasmWorkspaces};
use crate::{WasmComponent, wasm::websocket::reject, wasm_websockets::WasmWebSockets};
use fleet_core::Configured;
use fleet_kit::{ProcessEvent, WorkspaceCommand, WorkspaceContext, WorkspaceExit};
use futures_util::{SinkExt as _, StreamExt as _, future};
use std::process::Stdio;
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _, DuplexStream},
    process::Command,
    sync::mpsc,
};
use tokio_websockets::{CloseCode, Message, ServerBuilder, WebSocketStream};

type Listener = mpsc::Receiver<DuplexStream>;
type Socket = WebSocketStream<DuplexStream>;
const START: &str = r#"IFS= read -r -d '' script && exec python3 -I -S -c "$script" stream"#;
const STOP: &str =
    r#"IFS= read -r -d '' script && IFS= read -r -d '' id && exec bash -c "$script" bash "$id""#;

pub(super) async fn children(wasm: &Wasm, component: &WasmComponent) {
    let instance = wasm.linker.instantiate_pre(&component.component).unwrap();
    let mut websockets = WasmWebSockets::from(vec!["wss://api.sprites.dev".parse().unwrap()]);
    let mut rx = websockets.mock();
    let environment = WasmEnvironment {
        config: r#"{"api_beta":"2026-12-01"}"#.into(),
        websockets,
        credentials: Some(WasmCredentials::new(Offline)),
        ..WasmEnvironment::default()
    };
    let denied = WasmEnvironment {
        websockets: WasmWebSockets::default(),
        origins: WasmOrigins::new(vec!["https://api.sprites.dev".parse().unwrap()]),
        ..environment.clone()
    };
    let denied = WasmWorkspaces::new(instance.clone(), denied, None).unwrap();
    let provider = WasmWorkspaces::new(instance, environment, None).unwrap();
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

    let context = WorkspaceContext {
        workspace: Configured {
            name: "sprites:default".into(),
            config: serde_json::from_str(r#"{"sprite":"dev"}"#).unwrap(),
        },
        agent_id: 1.into(),
        id: u128::from(std::process::id()).into(),
    };
    let cmd = command("denied", "exit 0");
    let error = denied
        .spawn("default", &context, false, &cmd)
        .await
        .err()
        .unwrap();
    assert!(error.to_string().contains("access denied"));
    change_transport(&provider, &context, &mut rx).await;
    after_drop(&provider, &context, &mut rx).await;
    errors(&provider, &context, &mut rx).await;

    let cmd = command("silent", "sleep 600");
    let (result, mut socket) = future::join(
        provider.spawn("default", &context, false, &cmd),
        scripted(&mut rx),
    )
    .await;
    let child = result.unwrap();
    tokio::time::pause();
    let peer = async {
        for _ in 0..7 {
            tokio::time::sleep(super::Duration::from_secs(10)).await;
            socket
                .send(Message::binary(b"\x01.\n".to_vec()))
                .await
                .unwrap();
        }
        socket
            .send(Message::binary(b"\x011 YQ==\n".to_vec()))
            .await
            .unwrap();
    };
    let (event, ()) = future::join(child.next(), peer).await;
    assert_eq!(event.unwrap(), ProcessEvent::Stdout(b"a".to_vec()));
    let error = child.next().await.unwrap_err();
    assert!(error.contains("WebSocket timed out"), "{error}");
    assert!(rx.is_empty());
}

async fn accept(rx: &mut Listener, bootstrap: &str) -> Socket {
    let (request, mut socket) = ServerBuilder::new()
        .accept(rx.recv().await.unwrap())
        .await
        .unwrap();
    assert_eq!(request.method(), "GET");
    assert_eq!(request.headers()["host"], "api.sprites.dev");
    assert_eq!(request.headers()["authorization"], "Bearer offline");
    assert_eq!(request.headers()["sprites-api-version"], "2026-12-01");
    assert!(!request.headers().contains_key("sprites-api-beta"));
    assert_eq!(request.uri().path(), "/v1/sprites/dev/exec");
    let query = form_urlencoded::parse(request.uri().query().unwrap().as_bytes())
        .into_owned()
        .collect::<Vec<_>>();
    assert_eq!(
        query,
        ["bash", "-c", bootstrap].map(|s| ("cmd".into(), s.to_owned()))
    );
    socket
        .send(Message::text(
            r#"{"type":"session_info","session_id":"s1","tty":false}"#,
        ))
        .await
        .unwrap();
    socket
}

fn launch(bootstrap: &str) -> tokio::process::Child {
    // Prefer system tools over shell shims that need a home directory.
    let mut path = std::ffi::OsString::from("/usr/bin:/bin:");
    path.push(std::env::var_os("PATH").unwrap());
    Command::new("bash")
        .args(["-c", bootstrap])
        .env_clear()
        .env("PATH", path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap()
}

async fn exec(socket: Socket, bootstrap: &str) {
    run(socket, launch(bootstrap)).await;
}

async fn run(socket: Socket, mut child: tokio::process::Child) {
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let (mut send, mut receive) = socket.split();
    let upload = async move {
        while let Some(Ok(message)) = receive.next().await {
            assert!(message.is_binary());
            match &**message.as_payload() {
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
            send.send(Message::binary(buffer[..=n].to_vec()))
                .await
                .unwrap();
        }
        let output = child.wait_with_output().await.unwrap();
        if !output.stderr.is_empty() {
            send.send(Message::binary([&[2], output.stderr.as_slice()].concat()))
                .await
                .unwrap();
        }
        let code = u8::try_from(output.status.code().unwrap()).unwrap();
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
        timeout_ms: None,
        output_limit: None,
    }
}

async fn input(socket: &mut Socket) -> Vec<u8> {
    let message = socket.next().await.unwrap().unwrap();
    assert!(message.is_binary());
    message.as_payload().strip_prefix(&[0]).unwrap().to_vec()
}

async fn change_transport(
    provider: &WasmWorkspaces,
    context: &WorkspaceContext,
    rx: &mut Listener,
) {
    let binding = provider.clone();
    let spawn = async |id: &str| {
        binding
            .spawn("default", context, false, &command(id, "cat"))
            .await
            .unwrap()
    };
    let enable =
        provider.prepare_spawn_config(r#"{"api_beta":"2026-12-01","reattach_piped":true}"#.into());
    let disable = provider.prepare_spawn_config(r#"{"api_beta":"2026-12-01"}"#.into());
    let service = async {
        let mut tasks = Vec::new();
        for mode in ["piped", "reattach", "piped"] {
            let mut socket = accept(rx, START).await;
            let header = input(&mut socket).await;
            assert!(header.ends_with(mode.as_bytes()));
            let mut child = launch(START);
            child
                .stdin
                .as_mut()
                .unwrap()
                .write_all(&header)
                .await
                .unwrap();
            tasks.push(tokio::spawn(run(socket, child)));
        }
        for task in tasks {
            task.await.unwrap();
        }
    };
    let client = async {
        let first = spawn("first").await;
        enable();
        let second = spawn("second").await;
        disable();
        let third = spawn("third").await;
        for child in [first, second, third] {
            child.send(Some(b"hello".to_vec())).await.unwrap();
            child.send(None).await.unwrap();
            assert_eq!(
                child.next().await.unwrap(),
                ProcessEvent::Stdout(b"hello".to_vec())
            );
            assert_eq!(
                child.next().await.unwrap(),
                ProcessEvent::Exit(WorkspaceExit::Code(0))
            );
        }
    };
    future::join(client, service).await;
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
        let eof = socket.next().await.unwrap().unwrap();
        assert_eq!(&**eof.as_payload(), &[4]);
        drop(stdin);
        let mut data = [1; 128];
        let n = stdout.read(&mut data[1..]).await.unwrap();
        socket
            .send(Message::binary(data[..=n].to_vec()))
            .await
            .unwrap();
        assert!(socket.next().await.is_none());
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
}

async fn scripted(rx: &mut Listener) -> Socket {
    let mut socket = accept(rx, START).await;
    let launch = input(&mut socket).await;
    let header = launch.splitn(2, |&b| b == 0).nth(1).unwrap();
    assert_eq!(header[4], 0, "no execution deadline");
    socket
        .send(Message::binary(b"\x01ready\n".to_vec()))
        .await
        .unwrap();
    socket
}

async fn errors(provider: &WasmWorkspaces, context: &WorkspaceContext, rx: &mut Listener) {
    let cmd = command("scripted", "exit 0");
    let spawn = || provider.spawn("default", context, false, &cmd);
    let (cancel, ()) = future::join(provider.cancel("default", context, "absent"), async {
        reject(rx.recv().await.unwrap(), 404).await;
    })
    .await;
    cancel.unwrap();
    for code in [401, 403, 302] {
        let (result, ()) = future::join(spawn(), async {
            reject(rx.recv().await.unwrap(), code).await;
        })
        .await;
        let error = result.err().unwrap();
        assert!(error.to_string().contains(&format!("HTTP {code}")));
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
        (Message::text(r#"{"type":"error"}"#), "control"),
        (
            Message::close(Some(CloseCode::SERVICE_RESTART), "sprite_restarting"),
            "1012: Sprite restarting",
        ),
    ] {
        let (result, mut socket) = future::join(spawn(), scripted(rx)).await;
        let child = result.unwrap();
        socket.send(message).await.unwrap();
        if expected == "status" {
            socket.send(Message::binary(vec![3])).await.unwrap();
        }
        let error = child.next().await.unwrap_err();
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
}
