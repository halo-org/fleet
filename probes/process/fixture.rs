//! Loopback only. Match requests before feeding locally constructed headers to fixed code.

use super::{OUTPUT_BLOCKED, Receiver, Route, commands, transport::WRITE_BLOCKED};
use core::{fmt::Write as _, time::Duration};
use futures_channel::{mpsc, oneshot};
use futures_util::{
    FutureExt as _, SinkExt as _, StreamExt as _,
    future::{self, Either},
    stream,
};
use std::{fs, process::Stdio, sync::Arc, time::SystemTime};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::{TcpListener, TcpStream},
    process::{Child, Command},
    sync::Notify,
};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{
        Message,
        handshake::server::{Request, Response},
        protocol::{CloseFrame, frame::coding::CloseCode},
    },
};

type Socket = WebSocketStream<TcpStream>;
const LAUNCH: &str = include_str!("launch.py");
const HASH: &str = "fff8fc2a40cee94c9ebeadf10dd73eccd439ab3a170b76f0d9b3dc7e42fe7865";

pub(super) struct Server<'a> {
    listener: &'a TcpListener,
    version: Option<&'a str>,
    workspace: [u64; 2],
}

impl<'a> Server<'a> {
    pub fn new(listener: &'a TcpListener, version: Option<&'a str>) -> Self {
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap();
        let workspace = [
            u64::from(std::process::id()),
            u64::try_from(now.as_nanos()).unwrap(),
        ];
        Self {
            listener,
            version,
            workspace,
        }
    }

    pub const fn workspace(&self) -> [u64; 2] {
        self.workspace
    }

    fn id(&self) -> String {
        let [high, low] = self.workspace;
        format!("{high:016x}{low:016x}-{HASH}")
    }

    pub fn cleanup(&self) {
        let active = format!("/tmp/fleet-ws-{}", self.id());
        assert!(!fs::exists(&active).unwrap());
        let stop = format!("{active}.stop");
        if fs::exists(&stop).unwrap() {
            fs::remove_dir(stop).unwrap();
        }
    }

    fn header(&self, mode: &str) -> Vec<u8> {
        let mut bytes = vec![0; 4];
        if mode != "cancel" {
            let cmd = commands::command(mode);
            let ms = cmd.timeout_ms;
            let fields = [
                format!("{}.{:03}", ms.div_euclid(1000), ms.rem_euclid(1000)),
                "0".into(),
                "../probes/process".into(),
                "3".into(),
                "TOKEN=old".into(),
                "WORKSPACE=fixture".into(),
                format!("TOKEN={}", commands::SECRET),
                cmd.args.len().saturating_add(1).to_string(),
                cmd.program,
            ];
            for field in fields.into_iter().chain(cmd.args) {
                bytes.extend(field.as_bytes());
                bytes.push(0);
            }
        }
        bytes.extend(self.id().as_bytes());
        bytes.push(0);
        let size = u32::try_from(bytes[4..].len()).unwrap();
        bytes[..4].copy_from_slice(&size.to_be_bytes());
        bytes
    }

    fn query(&self) -> String {
        let mut query = "cmd=python3&cmd=-I&cmd=-S&cmd=-c&cmd=".to_owned();
        for b in LAUNCH.bytes() {
            if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                query.push(char::from(b));
            } else {
                write!(query, "%{b:02X}").unwrap();
            }
        }
        if self.version.is_none() {
            query.push_str("&path=python3&stdin=true");
        }
        query
    }

    #[expect(
        clippy::result_large_err,
        reason = "tungstenite handshake callback signature"
    )]
    async fn connect(&self, mode: &str, attach: bool) -> Option<Socket> {
        let (tcp, _) = self.listener.accept().await.unwrap();
        tcp.set_nodelay(true).unwrap();
        let handshake = tokio_tungstenite::accept_hdr_async(tcp, |req: &Request, res: Response| {
            assert_eq!(req.headers()["authorization"], "Bearer offline");
            assert_eq!(
                req.headers()
                    .get("sprites-api-version")
                    .map(|h| h.to_str().unwrap()),
                self.version
            );
            assert!(!req.headers().contains_key("sprites-api-beta"));
            assert_eq!(req.uri().path(), "/v1/sprites/fixture/exec");
            if attach {
                assert!(self.version.is_some());
                assert_eq!(req.uri().query().unwrap(), "id=1847&output_offset=3");
            } else {
                assert_eq!(req.uri().query().unwrap(), self.query());
            }
            let status = match mode {
                "unauthorized" => 401,
                "cancel-denied" => 503,
                "expired" if attach => 404,
                "redirect" => {
                    let location = format!("ws://{}/redirect", self.listener.local_addr().unwrap());
                    return Err(http::Response::builder()
                        .status(302)
                        .header("location", location)
                        .body(None)
                        .unwrap());
                }
                _ => return Ok(res),
            };
            Err(http::Response::builder().status(status).body(None).unwrap())
        })
        .await;
        if matches!(mode, "unauthorized" | "redirect" | "cancel-denied")
            || (attach && mode == "expired")
        {
            assert!(handshake.is_err());
            return None;
        }
        let mut ws = handshake.unwrap();
        let info = serde_json::json!({
            "type": "session_info",
            "session_id": if attach && mode == "wrong" { "1999" } else { "1847" },
            "tty": mode == "tty",
        });
        ws.send(Message::text(info.to_string())).await.unwrap();
        if self.version.is_none() && matches!(mode, "duplex" | "cancel") {
            ws.send(Message::text(r#"{"type":"port_opened","port":8080}"#))
                .await
                .unwrap();
        }
        Some(ws)
    }

    async fn launch(&self, mode: &str, ws: &mut Socket) -> Child {
        let header = self.header(mode);
        let packet = binary(ws).await;
        assert_eq!(packet.strip_prefix(&[0]).unwrap(), header);
        let mut child = Command::new("/usr/bin/python3")
            .args(["-I", "-S", "-c", LAUNCH])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let n = header
            .len()
            .saturating_sub(usize::from(mode == "truncated"));
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(&header[..n])
            .await
            .unwrap();
        child
    }

    async fn cancel(&self) {
        let mut ws = self.connect("cancel", false).await.unwrap();
        let mut child = self.launch("cancel", &mut ws).await;
        eof(&mut ws, &mut child).await;
        let output = child.wait_with_output().await.unwrap();
        assert!(output.status.success());
        assert!(output.stdout.is_empty() && output.stderr.is_empty());
        assert!(fs::exists(format!("/tmp/fleet-ws-{}.stop", self.id())).unwrap());
        send(&mut ws, 3, &[0]).await;
    }

    async fn request_cancel(&self, route: &Route) {
        let (result, ()) =
            future::join(route.clone().cancel(commands::ID.into()), self.cancel()).await;
        result.unwrap();
    }

    pub async fn serve(&self, route: &Route, mode: &str) {
        self.session(route, mode).await;
        if matches!(mode, "late" | "truncated" | "wrong" | "expired" | "bad")
            || (self.version.is_none() && matches!(mode, "resume" | "tty"))
        {
            self.cancel().await;
        }
    }

    async fn session(&self, route: &Route, mode: &str) {
        if matches!(mode, "denied" | "no-key") {
            return;
        }
        let Some(mut ws) = self.connect(mode, false).await else {
            return;
        };
        if mode == "tty" {
            while let Some(Ok(_)) = ws.next().await {}
            return;
        }
        if mode == "late" {
            self.request_cancel(route).await;
            self.request_cancel(route).await;
        }
        let mut child = self.launch(mode, &mut ws).await;
        if matches!(mode, "late" | "truncated") {
            drop(child.stdin.take());
            let output = child.wait_with_output().await.unwrap();
            assert_eq!(output.status.code(), Some(1));
            assert!(output.stdout.is_empty() && output.stderr.is_empty());
            send(&mut ws, 3, &[1]).await;
            return;
        }
        Self::input(mode, &mut ws, &mut child).await;
        match mode {
            "bad" => {
                assert!(child.wait().await.unwrap().success());
                send(&mut ws, 3, &[]).await;
            }
            "drop" | "after-eof" | "lost" | "timeout" => self.interrupt(mode, ws, child).await,
            _ => self.finish(mode, ws, child).await,
        }
    }

    async fn input(mode: &str, ws: &mut Socket, child: &mut Child) {
        if mode != "bash" {
            assert_eq!(binary(ws).await, b"\0prompt\n");
            child
                .stdin
                .as_mut()
                .unwrap()
                .write_all(b"prompt\n")
                .await
                .unwrap();
        }
        if mode == "duplex" {
            challenge(ws, child).await;
        }
        if !matches!(mode, "early" | "lost" | "drop") {
            eof(ws, child).await;
        }
    }

    async fn interrupt(&self, mode: &str, mut ws: Socket, mut child: Child) {
        let (line, group) = running(&mut child).await;
        send(&mut ws, 1, &line).await;
        if mode == "lost" {
            disconnect(&mut ws).await;
        }
        if matches!(mode, "drop" | "after-eof") {
            disconnected(&mut ws).await;
        }
        if mode != "timeout" {
            self.cancel().await;
        }
        let output = child.wait_with_output().await.unwrap();
        assert!(output.status.success());
        stopped(group).await;
        if mode == "timeout" {
            assert_eq!(output.stderr, [0, 0, 1, 0]);
            send(&mut ws, 2, &output.stderr).await;
            send(&mut ws, 3, &[0]).await;
        } else {
            assert_eq!(output.stderr, [0, 0, 0, 137]);
        }
    }

    async fn finish(&self, mode: &str, mut ws: Socket, child: Child) {
        let result = child.wait_with_output().await.unwrap();
        assert!(result.status.success(), "{result:?}");
        let (mut out, mut err) = (result.stdout.as_slice(), result.stderr.as_slice());
        if matches!(mode, "resume" | "wrong" | "expired") {
            send(&mut ws, 1, &out[..2]).await;
            send(&mut ws, 2, &err[..1]).await;
            disconnect(&mut ws).await;
            if self.version.is_none() {
                return;
            }
            let Some(attached) = self.connect(mode, true).await else {
                return;
            };
            ws = attached;
            if mode == "wrong" {
                disconnected(&mut ws).await;
                return;
            }
            out = &out[2..];
            err = &err[1..];
        }
        for chunk in out.chunks(7) {
            send(&mut ws, 1, chunk).await;
        }
        for chunk in err.chunks(3) {
            send(&mut ws, 2, chunk).await;
        }
        send(&mut ws, 3, &[0]).await;
        disconnected(&mut ws).await;
    }

    pub async fn independent(&self, route: Route, mode: &str) {
        if mode == "cancel-denied" {
            let (result, _) =
                future::join(route.cancel(commands::ID.into()), self.connect(mode, false)).await;
            assert_eq!(result.unwrap_err(), "upgrade HTTP 503");
            return;
        }
        let (output, _unread) = mpsc::channel(0);
        if mode == "deadline" {
            let cmd = commands::command(mode);
            let (_hold, dropped) = oneshot::channel();
            let client = route.drive(cmd, stream::pending().boxed(), output, dropped);
            let server = async {
                let mut ws = self.connect(mode, false).await.unwrap();
                let mut child = self.launch(mode, &mut ws).await;
                let (_, group) = running(&mut child).await;
                disconnected(&mut ws).await;
                self.cancel().await;
                assert!(child.wait().await.unwrap().success());
                stopped(group).await;
            };
            let (result, ()) = future::join(client, server).await;
            assert_eq!(
                result.unwrap_err(),
                "backend deadline; cancellation acknowledged"
            );
            return;
        }
        self.loss(route, mode, output).await;
    }

    async fn loss(&self, route: Route, mode: &str, output: mpsc::Sender<super::Item>) {
        let cmd = commands::command(mode);
        let kill_launcher = matches!(mode, "orphan" | "launcher-lost");
        let queue = if kill_launcher {
            stream::pending().boxed()
        } else {
            stream::repeat_with(|| super::Input::Data(vec![0; 32768])).boxed()
        };
        let stdin = Receiver {
            queue,
            completion: None,
        };
        let write = Arc::new(Notify::new());
        let read = Arc::new(Notify::new());
        let run = route.clone().execute(cmd, stdin, output);
        let client = WRITE_BLOCKED.scope(write.clone(), OUTPUT_BLOCKED.scope(read.clone(), run));
        let server = async {
            let mut ws = self.connect(mode, false).await.unwrap();
            let mut child = self.launch(mode, &mut ws).await;
            let (line, group) = running(&mut child).await;
            if !kill_launcher {
                for byte in &line {
                    send(&mut ws, 1, &[*byte]).await;
                }
                write.notified().await;
                read.notified().await;
                if mode == "live" {
                    self.request_cancel(&route).await;
                    stopped(group).await;
                }
            }
            (ws, child, group)
        };
        let Either::Right(((ws, mut child, group), store)) =
            future::select(client.boxed(), server.boxed()).await
        else {
            panic!("backend ended before the barrier")
        };
        drop(store);
        drop(ws);
        if kill_launcher {
            child.kill().await.unwrap();
        }
        if mode != "live" {
            assert!(group.into_iter().all(alive));
        }
        if matches!(mode, "blocked" | "launcher-lost") {
            self.request_cancel(&route).await;
            stopped(group).await;
            self.request_cancel(&route).await;
        }
        let output = child.wait_with_output().await.unwrap();
        assert_eq!(output.status.success(), !kill_launcher);
        if mode == "orphan" {
            assert_eq!(output.stderr, [0, 0, 1, 0]);
        } else {
            assert!(output.stderr.ends_with(&[0, 0, 0, 137]));
        }
        stopped(group).await;
    }
}

async fn disconnect(ws: &mut Socket) {
    ws.close(Some(CloseFrame {
        code: CloseCode::Restart,
        reason: "server_restarting".into(),
    }))
    .await
    .unwrap();
}

async fn disconnected(ws: &mut Socket) {
    assert!(matches!(
        ws.next().await,
        None | Some(Err(_) | Ok(Message::Close(_)))
    ));
}

async fn challenge(ws: &mut Socket, child: &mut Child) {
    ws.send(Message::Ping("check".into())).await.unwrap();
    assert_eq!(
        ws.next().await.unwrap().unwrap(),
        Message::Pong("check".into())
    );
    let stderr = child.stderr.as_mut().unwrap();
    let mut total = 0_usize;
    while total < 1024 * 1024 {
        let n = stderr.read_u16().await.unwrap();
        assert_ne!(n, 0);
        let mut bytes = n.to_be_bytes().to_vec();
        bytes.resize(2 + usize::from(n), 0);
        stderr.read_exact(&mut bytes[2..]).await.unwrap();
        send(ws, 2, &bytes).await;
        total = total.saturating_add(usize::from(n));
    }
    let nonce = line(child).await;
    for chunk in nonce.chunks(7) {
        send(ws, 1, chunk).await;
    }
    let mut answer = Vec::new();
    for _ in 0..4 {
        let packet = binary(ws).await;
        let payload = packet.strip_prefix(&[0]).unwrap();
        assert!(payload.len() <= 32 * 1024);
        answer.extend_from_slice(payload);
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(payload)
            .await
            .unwrap();
    }
    assert_eq!(
        answer.strip_prefix(nonce.as_slice()).unwrap().len(),
        96 * 1024
    );
}

async fn send(ws: &mut Socket, tag: u8, bytes: &[u8]) {
    ws.send(Message::binary([&[tag], bytes].concat()))
        .await
        .unwrap();
}

async fn binary(ws: &mut Socket) -> Vec<u8> {
    let Message::Binary(data) = ws.next().await.unwrap().unwrap() else {
        panic!("expected binary")
    };
    data.to_vec()
}

async fn eof(ws: &mut Socket, child: &mut Child) {
    assert_eq!(binary(ws).await, [4]);
    drop(child.stdin.take());
}

async fn line(child: &mut Child) -> Vec<u8> {
    let mut line = Vec::new();
    while !line.ends_with(b"\n") {
        line.push(child.stdout.as_mut().unwrap().read_u8().await.unwrap());
    }
    line
}

async fn running(child: &mut Child) -> (Vec<u8>, [u32; 2]) {
    let line = line(child).await;
    let pids: Vec<u32> = str::from_utf8(&line)
        .unwrap()
        .split_whitespace()
        .map(|n| n.parse().unwrap())
        .collect();
    let group: [u32; 2] = pids.try_into().unwrap();
    assert!(group.into_iter().all(alive));
    (line, group)
}

fn alive(pid: u32) -> bool {
    match fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => !stat.contains(") Z "),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => panic!("{e}"),
    }
}

async fn stopped(group: [u32; 2]) {
    while group.into_iter().any(alive) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}
