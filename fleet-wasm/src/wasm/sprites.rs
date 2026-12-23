//! Runs the Sprites component's exec requests locally without a network.

#![cfg(target_os = "linux")]

#[path = "../../../probes/sprites-ws/fixture.rs"]
mod websocket;

use super::Wasm;
use crate::{WasmCredentials, WasmEnvironment, WasmOrigins, WasmWorkspaces};
use bytes::Bytes;
use core::{
    convert::Infallible,
    future::ready,
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};
use fleet_core::Configured;
use fleet_kit::{
    Credential, Credentials, OutputChannel, ProcessEvent, WorkspaceCommand, WorkspaceContext,
    WorkspaceExit,
};
use futures_util::{StreamExt as _, future, stream};
use http::{Request, Response};
use http_body_util::{BodyExt as _, StreamBody};
use hyper::body::Frame;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    process::Stdio,
};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    process::Command,
};
use wasmtime_wasi_http::WasiBody;

static REJECTIONS: AtomicUsize = AtomicUsize::new(0);

struct Offline;

impl Credentials for Offline {
    type Error = Infallible;
    fn get(
        &self,
        name: &str,
    ) -> impl Future<Output = Result<Option<Credential>, Self::Error>> + Send {
        assert_eq!(name, "sprites");
        ready(Ok(Some(Credential::ApiKey("offline".into()))))
    }
    fn reject(
        &self,
        name: &str,
        token: Option<&str>,
        challenge: Option<&str>,
    ) -> impl Future<Output = Result<bool, Self::Error>> + Send {
        assert_eq!(name, "sprites");
        assert_eq!(token, Some("offline"));
        assert_eq!(challenge, Some("Bearer"));
        REJECTIONS.fetch_add(1, Ordering::Relaxed);
        ready(Ok(false))
    }
}

fn build() -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let target = root.join("target/sprites-fixture");
    let status = std::process::Command::new(env!("CARGO"))
        .current_dir(root)
        .args([
            "build",
            "--offline",
            "--locked",
            "-p",
            "fleet-plugin-sprites",
            "--target",
            "wasm32-unknown-unknown",
            "--target-dir",
        ])
        .arg(&target)
        .status()
        .unwrap();
    assert!(status.success());
    target.join("wasm32-unknown-unknown/debug")
}

async fn exec(request: Request<WasiBody>, buffered: bool) -> Response<WasiBody> {
    assert_eq!(request.method(), "POST");
    assert_eq!(request.uri().path(), "/v1/sprites/dev/exec");
    assert_eq!(request.headers()["authorization"], "Bearer offline");
    let query = request.uri().query().unwrap();
    assert!(query.len() < 300);
    assert_eq!(
        request.headers().contains_key("sprites-api-beta"),
        query.contains("timeout_ms=")
    );
    let args = form_urlencoded::parse(query.as_bytes())
        .filter(|(name, _)| name == "cmd")
        .map(|(_, arg)| arg.into_owned())
        .collect::<Vec<_>>();
    let (program, args) = args.split_first().unwrap();
    assert_eq!(program, "bash");
    let body = request.into_body().collect().await.unwrap().to_bytes();
    // The cancellation wrapper starts in the sprite's home, absent on CI.
    let body = if args.iter().any(|arg| arg == "python3") {
        body
    } else {
        Bytes::from(
            str::from_utf8(&body)
                .unwrap()
                .replacen("\0/home/sprite\0", "\0/\0", 1),
        )
    };
    let mut child = Command::new(program)
        .args(args)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(&body).await.unwrap();
    let stdout = child.stdout.take().unwrap();
    let output = stream::unfold(stdout, |mut pipe| async move {
        let mut bytes = vec![1];
        bytes.reserve(2048);
        (pipe.read_buf(&mut bytes).await.unwrap() != 0).then_some((bytes, pipe))
    });
    let status = stream::once(async move {
        let status = child.wait().await.unwrap();
        vec![3, u8::try_from(status.code().unwrap()).unwrap()]
    });
    let stream = output
        .chain(status)
        .map(|data| Ok(Frame::data(Bytes::from(data))));
    if buffered {
        let frames = stream.collect::<Vec<_>>().await;
        Response::new(StreamBody::new(stream::iter(frames)).boxed_unsync())
    } else {
        Response::new(StreamBody::new(stream).boxed_unsync())
    }
}

#[tokio::test]
async fn sprites_children() {
    static REQUESTS: AtomicUsize = AtomicUsize::new(0);

    let wasm = Wasm::new().unwrap();
    let directory = std::env::var_os("FLEET_TEST_WASM").map_or_else(build, PathBuf::from);
    let component = wasm
        .compile(&std::fs::read(directory.join("fleet_plugin_sprites.wasm")).unwrap())
        .unwrap();
    for config in ["{}", r#"{"api_beta":"2026-12-01"}"#] {
        let instance = wasm.linker.instantiate_pre(&component.component).unwrap();
        let mut origins = WasmOrigins::new(vec!["https://api.sprites.dev".parse().unwrap()]);
        REQUESTS.store(0, Ordering::Relaxed);
        origins.mock(|request| {
            let buffered = REQUESTS.fetch_add(1, Ordering::Relaxed) == 0;
            Box::new(
                async move { Ok((exec(request, buffered).await, Box::new(ready(Ok(()))) as _)) },
            )
        });
        let environment = WasmEnvironment {
            config: config.into(),
            origins,
            credentials: Some(WasmCredentials::new(Offline)),
            ..WasmEnvironment::default()
        };
        let provider = WasmWorkspaces::new(instance, environment, None).unwrap();
        tokio::time::timeout(
            Duration::from_secs(20),
            exchange(&provider, Some(&REQUESTS)),
        )
        .await
        .unwrap();
    }
}

async fn exchange(provider: &WasmWorkspaces, http_requests: Option<&AtomicUsize>) {
    let workspace = u128::from(std::process::id()) | (u128::from(http_requests.is_none()) << 64);
    let context = WorkspaceContext {
        workspace: Configured {
            name: "sprites:default".into(),
            config: serde_json::from_str(r#"{"sprite":"dev","env":{"VAR":"from workspace"}}"#)
                .unwrap(),
        },
        agent_id: 1.into(),
        id: workspace.into(),
    };
    let command = WorkspaceCommand {
        id: "interactive".into(),
        program: "bash".into(),
        args: vec![
            "-c".into(),
            r#"read line; echo "$VAR-$line" >&2; cat; exit 124"#.into(),
        ],
        cwd: Some("/".into()),
        env: BTreeMap::from([("VAR".into(), "override".into())]),
        pipe_stdin: true,
        timeout_ms: 5000,
        output_limit: None,
    };
    let spawn = async |cmd: &WorkspaceCommand| {
        provider
            .spawn("default", &context, false, cmd)
            .await
            .unwrap()
    };
    assert!(
        provider
            .spawn("default", &context, true, &command)
            .await
            .is_err()
    );
    let closed = WorkspaceCommand {
        id: "closed".into(),
        args: vec![
            "-c".into(),
            "test -p /proc/self/fd/0 && cat && printf done".into(),
        ],
        pipe_stdin: false,
        output_limit: Some(32),
        ..command.clone()
    };
    let child = spawn(&closed).await;
    assert!(child.send(Some(vec![1])).await.is_err());
    assert_eq!(
        child.next().await.unwrap(),
        ProcessEvent::Stdout(b"done".to_vec())
    );
    assert_eq!(
        child.next().await.unwrap(),
        ProcessEvent::Exit(WorkspaceExit::Code(0))
    );
    if let Some(requests) = http_requests {
        assert_eq!(requests.load(Ordering::Relaxed), 1);
    }

    let child = spawn(&command).await;
    if http_requests.is_some() {
        abandon_write();
    }
    child.send(Some(b"hello\n".to_vec())).await.unwrap();
    assert_eq!(
        child.next().await.unwrap(),
        ProcessEvent::Stderr(b"override-hello\n".to_vec())
    );
    let data = (0..=255).cycle().take(256 * 1024).collect::<Vec<_>>();
    let write = async {
        child.send(Some(data.clone())).await.unwrap();
        child.send(None).await.unwrap();
    };
    let read = async {
        let mut output = Vec::new();
        loop {
            match child.next().await.unwrap() {
                ProcessEvent::Stdout(bytes) => output.extend(bytes),
                event => {
                    assert_eq!(event, ProcessEvent::Exit(WorkspaceExit::Code(124)));
                    break;
                }
            }
        }
        assert_eq!(output, data);
    };
    future::join(write, read).await;
    if let Some(requests) = http_requests {
        assert_eq!(requests.load(Ordering::Relaxed), 5);
    }

    deadlines(provider, &context, command).await;
}

fn abandon_write() {
    use std::{
        io::Write as _,
        os::{fd::AsRawFd as _, unix::net::UnixStream},
    };

    let key = "0eb42ac4a5a8a5854f10dee4626428dae886152474ae31a2d2987a50b64a5947";
    let dir =
        std::fs::File::open(format!("/tmp/fleet-exec-{:032x}-{key}", std::process::id())).unwrap();
    let path = format!("/proc/self/fd/{}/input", dir.as_raw_fd());
    drop(UnixStream::connect(&path).unwrap());
    UnixStream::connect(path).unwrap().write_all(b"d").unwrap();
}

async fn deadlines(
    provider: &WasmWorkspaces,
    context: &WorkspaceContext,
    mut command: WorkspaceCommand,
) {
    let spawn = async |cmd: &WorkspaceCommand| {
        provider
            .spawn("default", context, false, cmd)
            .await
            .unwrap()
    };
    let invalid = WorkspaceCommand {
        cwd: Some("/nonexistent-fleet-directory".into()),
        id: "bad-cwd".into(),
        ..command.clone()
    };
    let error = provider
        .spawn("default", context, false, &invalid)
        .await
        .err()
        .unwrap();
    assert!(error.to_string().contains("/nonexistent-fleet-directory"));

    command.id = "counts".into();
    command.args = vec!["-c".into(), "head -c 524288 /dev/zero >&2".into()];
    command.output_limit = Some(0);
    let child = spawn(&command).await;
    assert_eq!(
        child.next().await.unwrap(),
        ProcessEvent::Omitted(OutputChannel::Stderr, 524_288)
    );
    assert_eq!(
        child.next().await.unwrap(),
        ProcessEvent::Exit(WorkspaceExit::Code(0))
    );

    command.id = "timeout".into();
    command.args = vec!["-c".into(), "printf abcdefghi; sleep 10".into()];
    command.output_limit = Some(5);
    command.timeout_ms = 250;
    let child = spawn(&command).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    for event in [
        ProcessEvent::Stdout(b"abc".to_vec()),
        ProcessEvent::Omitted(OutputChannel::Stdout, 4),
        ProcessEvent::Stdout(b"hi".to_vec()),
        ProcessEvent::Exit(WorkspaceExit::TimedOut),
    ] {
        assert_eq!(child.next().await.unwrap(), event);
    }

    command.id = "cancel".into();
    command.timeout_ms = 5000;
    command.output_limit = Some(1);
    let child = spawn(&command).await;
    assert_eq!(
        child.next().await.unwrap(),
        ProcessEvent::Stdout(b"a".to_vec())
    );
    for _ in 0..2 {
        provider
            .cancel("default", context, &command.id)
            .await
            .unwrap();
    }
    assert_eq!(
        child.next().await.unwrap(),
        ProcessEvent::Omitted(OutputChannel::Stdout, 8)
    );
    assert_eq!(
        child.next().await.unwrap(),
        ProcessEvent::Exit(WorkspaceExit::Code(137))
    );
    let fenced = provider
        .spawn("default", context, false, &command)
        .await
        .err()
        .unwrap();
    assert!(fenced.to_string().contains("cancelled before launch"));
    let key = "2374d91794b79f4fb4ec9587d2cf00aecc4f9953fab3ed1dd12ab147a0b721f9";
    let workspace = u128::from(context.id);
    std::fs::remove_dir(format!("/tmp/fleet-exec-{workspace:032x}-{key}.stop")).unwrap();
}
