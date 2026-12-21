//! Scripted peer. Never execute anything from a request.

use futures_util::{SinkExt as _, StreamExt as _};
use std::process::Stdio;
use tokio::{
    io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader},
    net::{TcpListener, TcpStream},
    process::Command,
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
const BASH: [&str; 5] = [
    "-c",
    r#"exec 2>&1; exec "$0" "$@""#,
    "bash",
    "-c",
    "read -r x && exit 8; echo 'done' >&2",
];

#[expect(
    clippy::result_large_err,
    reason = "tungstenite handshake callback signature"
)]
pub(super) async fn serve(listener: &TcpListener, version: Option<&str>, mode: &str) {
    if matches!(mode, "denied" | "no-key") {
        return;
    }
    let (tcp, _) = listener.accept().await.unwrap();
    tcp.set_nodelay(true).unwrap();
    let handshake = tokio_tungstenite::accept_hdr_async(tcp, |req: &Request, mut res: Response| {
        assert_eq!(req.headers()["authorization"], "Bearer offline");
        assert_eq!(
            req.headers()
                .get("sprites-api-version")
                .map(|h| h.to_str().unwrap()),
            version
        );
        assert!(!req.headers().contains_key("sprites-api-beta"));
        assert_eq!(req.uri().path(), "/v1/sprites/fixture/exec");
        let mut query = if mode == "bash" {
            concat!(
                "cmd=bash&cmd=-c&cmd=exec%202%3E%261%3B%20exec%20%22%240%22%20%22%24%40%22",
                "&cmd=bash&cmd=-c&cmd=read%20-r%20x%20%26%26%20exit%208%3B",
                "%20echo%20%27done%27%20%3E%262",
            )
            .into()
        } else {
            format!("cmd=python3&cmd=-I&cmd=-S&cmd=peer.py&cmd={mode}")
        };
        if version.is_none() {
            query.push_str(if mode == "bash" {
                "&path=bash&stdin=true"
            } else {
                "&path=python3&stdin=true"
            });
            if mode != "unsupported" {
                res.headers_mut()
                    .insert("x-sprite-capabilities", "attach, signal".parse().unwrap());
            }
        }
        assert_eq!(req.uri().query().unwrap(), query);
        if mode == "unauthorized" {
            return Err(http::Response::builder().status(401).body(None).unwrap());
        }
        if mode == "redirect" {
            let location = format!("ws://{}/redirect", listener.local_addr().unwrap());
            return Err(http::Response::builder()
                .status(302)
                .header("location", location)
                .body(None)
                .unwrap());
        }
        Ok(res)
    })
    .await;
    if matches!(mode, "unauthorized" | "redirect") {
        assert!(handshake.is_err());
        return;
    }
    let mut ws = handshake.unwrap();
    let info = if version.is_some() {
        serde_json::json!({
            "type": "session_info",
            "session_id": "1847",
            "tty": mode == "tty",
        })
    } else {
        serde_json::json!({
            "type": "session_info",
            "session_id": "1847",
            "tty": mode == "tty",
            "is_owner": true,
            "command": if mode == "bash" { "bash" } else { "python3" },
            "created": 1_767_609_000,
            "rows": 0,
            "cols": 0,
        })
    };
    ws.send(Message::text(info.to_string())).await.unwrap();
    if mode == "tty" {
        while let Some(Ok(_)) = ws.next().await {}
        return;
    }
    if matches!(mode, "bad" | "lost") {
        assert_eq!(binary(&mut ws).await, b"\0prompt\n");
    }
    if mode == "bad" {
        ws.send(Message::binary(vec![3])).await.unwrap();
    } else if mode == "lost" {
        ws.close(Some(CloseFrame {
            code: CloseCode::Restart,
            reason: "server_restarting".into(),
        }))
        .await
        .unwrap();
    } else {
        child(&mut ws, mode).await;
    }
}

fn spawn(mode: &str) -> tokio::process::Child {
    let mut command = if mode == "bash" {
        let mut bash = Command::new("bash");
        bash.args(BASH);
        bash
    } else {
        let mut python = Command::new("python3");
        python.args(["-I", "-S", "peer.py", mode]);
        python
    };
    command
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .current_dir("../probes/process")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap()
}

async fn child(ws: &mut Socket, mode: &str) {
    let mut child = spawn(mode);
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut stderr = child.stderr.take().unwrap();
    if mode != "bash" {
        let prompt = binary(ws).await;
        assert_eq!(prompt, b"\0prompt\n");
        stdin
            .write_all(prompt.strip_prefix(&[0]).unwrap())
            .await
            .unwrap();
    }
    if mode == "duplex" {
        challenge(ws, &mut stdin, &mut stdout, &mut stderr).await;
    }
    if matches!(mode, "bash" | "duplex" | "after-eof") {
        assert_eq!(binary(ws).await, [4]);
        drop(stdin);
    }
    finish(ws, mode, child, &mut stdout).await;
}

async fn finish(
    ws: &mut Socket,
    mode: &str,
    mut child: tokio::process::Child,
    stdout: &mut BufReader<tokio::process::ChildStdout>,
) {
    match mode {
        "early" => (),
        "bash" | "duplex" => assert_eq!(line(ws, stdout).await, b"done\n"),
        "unsupported" => {
            assert_eq!(line(ws, stdout).await, b"running\n");
            assert!(matches!(
                ws.next().await,
                None | Some(Err(_) | Ok(Message::Close(_)))
            ));
            assert!(child.try_wait().unwrap().is_none());
            child.kill().await.unwrap();
            return;
        }
        _ => {
            assert_eq!(line(ws, stdout).await, b"running\n");
            assert_eq!(
                ws.next().await.unwrap().unwrap(),
                Message::text(r#"{"type":"signal","signal":"KILL"}"#)
            );
            child.start_kill().unwrap();
        }
    }
    let status = child.wait().await.unwrap();
    let code = status.code().map_or(137, |c| u8::try_from(c).unwrap());
    ws.send(Message::binary(vec![3, code])).await.unwrap();
}

async fn challenge(
    ws: &mut Socket,
    stdin: &mut tokio::process::ChildStdin,
    stdout: &mut BufReader<tokio::process::ChildStdout>,
    stderr: &mut tokio::process::ChildStderr,
) {
    ws.send(Message::Ping("check".into())).await.unwrap();
    assert_eq!(
        ws.next().await.unwrap().unwrap(),
        Message::Pong("check".into())
    );
    let mut buffer = vec![0; 16384];
    for _ in 0..64 {
        stderr.read_exact(&mut buffer).await.unwrap();
        ws.send(Message::binary([&[2], buffer.as_slice()].concat()))
            .await
            .unwrap();
    }
    let nonce = line(ws, stdout).await;
    let mut answer = Vec::new();
    for _ in 0..4 {
        let packet = binary(ws).await;
        let payload = packet.strip_prefix(&[0]).unwrap();
        assert!(payload.len() <= 32 * 1024);
        answer.extend_from_slice(payload);
        stdin.write_all(payload).await.unwrap();
    }
    assert_eq!(
        answer.strip_prefix(nonce.as_slice()).unwrap().len(),
        96 * 1024
    );
}

async fn binary(ws: &mut Socket) -> Vec<u8> {
    let Message::Binary(data) = ws.next().await.unwrap().unwrap() else {
        panic!("expected binary")
    };
    data.to_vec()
}

async fn line(ws: &mut Socket, stdout: &mut BufReader<tokio::process::ChildStdout>) -> Vec<u8> {
    let mut line = Vec::new();
    assert_ne!(stdout.read_until(b'\n', &mut line).await.unwrap(), 0);
    for bytes in line.chunks(7) {
        ws.send(Message::binary([&[1], bytes].concat()))
            .await
            .unwrap();
    }
    line
}
