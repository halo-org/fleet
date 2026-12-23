use super::Wasm;
use crate::{WasmEnvironment, WasmOrigins, WasmPrompts, wasm_websockets::WasmWebSockets};
use core::time::Duration;
use futures_util::{SinkExt as _, StreamExt as _, future};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, DuplexStream};
use tokio_websockets::{Message, ServerBuilder};

#[tokio::test]
async fn websocket_messages() {
    let wasm = Wasm::new().unwrap();
    let component = crate::test_worker::component(&wasm);
    let instance = wasm.linker.instantiate_pre(&component.component).unwrap();
    let mut websockets = WasmWebSockets::from(vec!["wss://example.com".parse().unwrap()]);
    let mut incoming = websockets.mock();
    let environment = WasmEnvironment {
        origins: WasmOrigins::new(vec!["https://example.com".parse().unwrap()]),
        ..WasmEnvironment::default()
    };
    let denied = WasmPrompts::new(instance.clone(), environment, None).unwrap();
    let error = denied.get("websocket").await.unwrap_err();
    assert_eq!(error.to_string(), "denied");

    let environment = WasmEnvironment {
        websockets,
        ..WasmEnvironment::default()
    };
    let provider = WasmPrompts::new(instance, environment, None).unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        let peer = async {
            let (request, mut socket) = ServerBuilder::new()
                .accept(incoming.recv().await.unwrap())
                .await
                .unwrap();
            assert_eq!(request.uri(), "/chat?q=1");
            assert_eq!(request.headers()["host"], "example.com");
            assert_eq!(request.headers()["authorization"], "Bearer offline");
            socket
                .send(Message::binary(vec![2; 128 * 1024]))
                .await
                .unwrap();
            let data = socket.next().await.unwrap().unwrap();
            assert!(data.is_binary());
            assert_eq!(&**data.as_payload(), vec![1; 128 * 1024]);
            let empty = socket.next().await.unwrap().unwrap();
            assert_eq!(empty.as_text(), Some(""));
            socket.send(Message::ping("ping")).await.unwrap();
            let pong = socket.next().await.unwrap().unwrap();
            assert!(pong.is_pong());
            assert_eq!(&**pong.as_payload(), b"ping");
            socket.send(Message::text("done")).await.unwrap();
            let close = socket.next().await.unwrap().unwrap();
            assert!(close.is_close());
            socket.flush().await.unwrap();
        };
        let (result, ()) = future::join(provider.get("websocket"), peer).await;
        result.unwrap();
        for (status, expected) in [(401, "unauthorized"), (302, "redirect")] {
            let (result, ()) = future::join(provider.get("websocket"), async {
                reject(incoming.recv().await.unwrap(), status).await;
            })
            .await;
            let error = result.unwrap_err();
            assert_eq!(error.to_string(), expected);
        }
        for expected in ["too large", "transport"] {
            let (result, ()) = future::join(provider.get("websocket"), async {
                let (_, mut socket) = ServerBuilder::new()
                    .accept(incoming.recv().await.unwrap())
                    .await
                    .unwrap();
                socket.next().await.unwrap().unwrap();
                if expected == "too large" {
                    drop(socket.send(Message::binary(vec![0; 1_048_577])).await);
                }
            })
            .await;
            let error = result.unwrap_err();
            assert_eq!(error.to_string(), expected);
        }
        assert!(incoming.is_empty());
    })
    .await
    .unwrap();

    tokio::time::pause();
    let error = provider.get("websocket").await.unwrap_err();
    assert_eq!(error.to_string(), "timeout");
    let mut stream = incoming.try_recv().unwrap();
    let mut request = String::new();
    tokio::io::AsyncReadExt::read_to_string(&mut stream, &mut request)
        .await
        .unwrap();
    assert!(request.starts_with("GET /chat?q=1 "));
}

pub(super) async fn reject(stream: DuplexStream, status: u16) {
    let mut lines = BufReader::new(stream).lines();
    while !lines.next_line().await.unwrap().unwrap().is_empty() {}
    let response = format!(
        "HTTP/1.1 {status} Rejected\r\nWWW-Authenticate: Basic\r\nWWW-Authenticate: Bearer\r\nLocation: /other\r\nContent-Length: 0\r\n\r\n"
    );
    lines
        .get_mut()
        .write_all(response.as_bytes())
        .await
        .unwrap();
}
