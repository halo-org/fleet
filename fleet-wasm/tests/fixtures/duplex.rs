#[cfg(target_os = "linux")]
#[path = "pressure.rs"]
mod pressure;

use super::{common, module};
use core::{pin::pin, time::Duration};
use fleet_core::{
    Configured, ConfiguredTool, ContentBlock, JsonObject, PromptContext, PromptOutput,
    Prompts as _, ToolContext, ToolEvent, Tools as _,
};
use fleet_kit::{
    WorkspaceAccess, WorkspaceBinding, WorkspaceCommand, WorkspaceContext, WorkspaceProcess,
    WorkspaceWrite, Workspaces as _,
};
use fleet_wasm::{
    Wasm, WasmCapabilities, WasmError, WasmMount, WasmProcessAccess, WasmRegistry,
    WasmWorkspaceAccess,
};
use futures_util::{StreamExt as _, future};
use serde_json::{Value, json};
use std::{fs, io::Read as _, path::Path};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::UnixListener,
    time::timeout,
};

#[derive(Clone)]
struct Fixed {
    registry: WasmRegistry,
    binding: WorkspaceBinding,
}

impl WorkspaceAccess for Fixed {
    type Error = WasmError;

    async fn open(&self) -> Result<WorkspaceBinding, Self::Error> {
        self.registry.open(&self.binding.context).await?;
        Ok(self.binding.clone())
    }
    async fn read(
        &self,
        binding: &WorkspaceBinding,
        path: &str,
        limit: u64,
    ) -> Result<Vec<u8>, Self::Error> {
        assert_eq!(binding, &self.binding);
        self.registry.read(&self.binding.context, path, limit).await
    }
    async fn write(
        &self,
        binding: &WorkspaceBinding,
        file: &WorkspaceWrite,
    ) -> Result<(), Self::Error> {
        assert_eq!(binding, &self.binding);
        self.registry.write(&self.binding.context, file).await
    }
    async fn spawn(
        &self,
        binding: &WorkspaceBinding,
        retry: bool,
        command: &WorkspaceCommand,
    ) -> Result<Box<dyn WorkspaceProcess>, Self::Error> {
        assert_eq!(binding, &self.binding);
        self.registry
            .spawn(&self.binding.context, retry, command)
            .await
    }
    async fn cancel(&self, binding: &WorkspaceBinding, id: &str) -> Result<(), Self::Error> {
        assert_eq!(binding, &self.binding);
        self.registry.cancel(&self.binding.context, id).await
    }
}

fn object(value: Value) -> JsonObject {
    let Value::Object(object) = value else {
        panic!("expected an object")
    };
    object
}

fn providers(path: &Path) -> (WasmRegistry, Fixed) {
    let wasm = Wasm::new().unwrap();
    let workspaces = WasmRegistry::new();
    let mount = |dir: &Path, guest: &str| WasmMount {
        host_path: dir.into(),
        guest_path: guest.into(),
        read_only: false,
    };
    let host = wasm
        .provider(
            &wasm.compile(&module("fleet_plugin_host")).unwrap(),
            &JsonObject::new(),
            WasmCapabilities {
                filesystem: vec![
                    mount(path, path.to_str().unwrap()),
                    mount(&path.join("state"), "/state"),
                ],
                process: WasmProcessAccess::Any,
                ..WasmCapabilities::default()
            },
        )
        .unwrap();
    workspaces.insert("host", host).unwrap();
    let fixed = Fixed {
        registry: workspaces,
        binding: WorkspaceBinding {
            context: WorkspaceContext {
                workspace: Configured {
                    name: "host:default".into(),
                    config: object(json!({"cwd": path})),
                },
                id: 777.into(),
                agent_id: 9.into(),
            },
            directory: None,
        },
    };
    let registry = WasmRegistry::new();
    let worker = wasm
        .provider(
            &wasm.compile(&module("fleet_wasm_test_worker")).unwrap(),
            &JsonObject::new(),
            WasmCapabilities {
                workers: true,
                workspace_access: Some(WasmWorkspaceAccess::fixed(fixed.clone())),
                ..WasmCapabilities::default()
            },
        )
        .unwrap();
    registry.insert("worker", worker).unwrap();
    let access = fixed.clone();
    let tools = wasm
        .provider(
            &wasm.compile(&module("fleet_plugin_tools")).unwrap(),
            &JsonObject::new(),
            WasmCapabilities {
                workspace_access: Some(WasmWorkspaceAccess::new(move |id| {
                    assert_eq!(id, 9.into());
                    access.clone()
                })),
                call_state: Some(common::call_state()),
                ..WasmCapabilities::default()
            },
        )
        .unwrap();
    registry.insert("tools", tools).unwrap();
    (registry, fixed)
}

async fn peer(listener: UnixListener) {
    let (mut socket, _) = listener.accept().await.unwrap();
    let mut request = vec![0; 10 + 512 * 1024];
    socket.read_exact(&mut request).await.unwrap();
    assert_eq!(request.split_at(10).0, br#"{"step":1}"#);
    assert!(request.split_at(10).1.iter().all(|b| *b == 0));
    let mut nonce = [0; 16];
    fs::File::open("/dev/urandom")
        .unwrap()
        .read_exact(&mut nonce)
        .unwrap();
    socket.write_all(&nonce).await.unwrap();
    let mut reply = Vec::new();
    socket.read_to_end(&mut reply).await.unwrap();
    assert_eq!(
        reply.split_at(16),
        (nonce.as_slice(), br#"{"step":2}"#.as_slice())
    );
    socket.write_all(b"verified").await.unwrap();
}

async fn steps(registry: &WasmRegistry) {
    let context = PromptContext {
        prompt: Configured {
            name: "worker:session".into(),
            config: object(json!({"duplex": true})),
        },
        agent_id: 1.into(),
    };
    for (step, expected) in [(1, "challenge"), (2, "verified")] {
        let response = registry
            .render(&context, &object(json!({"step": step})))
            .await
            .unwrap();
        assert_eq!(
            response.output,
            [PromptOutput::Assistant(vec![ContentBlock::Text(
                expected.into()
            )])]
        );
    }
}

async fn bash(registry: &WasmRegistry, id: &str, input: Value) -> String {
    let context = ToolContext {
        tool: ConfiguredTool::Tool(Configured {
            name: "tools:bash".into(),
            config: object(json!({"output_limit": 8})),
        }),
        agent_id: 9.into(),
        call_id: id.into(),
        role_extensions: JsonObject::new(),
    };
    let input = object(input);
    let mut events = pin!(registry.execute(&context, false, &input));
    let event = events.next().await.unwrap().unwrap();
    let ToolEvent::Output(output) = event else {
        panic!("expected output")
    };
    let ContentBlock::Text(text) = output.content.first().unwrap() else {
        panic!("expected text")
    };
    text.clone()
}

#[cfg(target_os = "linux")]
fn process_path(dir: &Path, name: &str) -> std::path::PathBuf {
    let id = fs::read_to_string(dir.join(name)).unwrap();
    Path::new("/proc").join(id.trim().parse::<u32>().unwrap().to_string())
}

#[test]
fn two_prompt_stores_one_worker_and_one_workspace_child() {
    let directory = std::env::temp_dir().join(format!("fleet-duplex-{}", std::process::id()));
    drop(fs::remove_dir_all(&directory));
    fs::create_dir_all(directory.join("state")).unwrap();
    fs::write(directory.join("relay.py"), include_bytes!("relay.py")).unwrap();
    let (registry, _) = providers(&directory);
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let capture = json!({ "command": "printf 0123456789; printf ABCD >&2; exit 4" });
            let output = bash(&registry, "capture", capture).await;
            assert_eq!(
                output,
                "0123\n[Omitted 6 bytes of tool output]\nABCD\n[exit status 4]\n"
            );
            let slow = json!({
                "command": "printf here; (sleep 1; touch leaked) & wait",
                "timeout_ms": 300,
            });
            let output = bash(&registry, "timer", slow).await;
            assert_eq!(output, "here\n[timed out]\n");

            let listener = UnixListener::bind(directory.join("harness.sock")).unwrap();
            timeout(
                Duration::from_secs(10),
                future::join(peer(listener), steps(&registry)),
            )
            .await
            .unwrap();
            #[cfg(target_os = "linux")]
            {
                let cancelled = process_path(&directory, "delivered.pid");
                timeout(Duration::from_secs(1), async {
                    while cancelled.try_exists().unwrap() {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .unwrap();
                assert!(process_path(&directory, "orphan.pid").exists());
            }
            registry.shutdown().await;
            tokio::time::sleep(Duration::from_secs(2)).await;
            assert!(!directory.join("leaked").exists());
            assert!(!directory.join("delivered").exists());
            assert!(!directory.join("orphan").exists());
            #[cfg(target_os = "linux")]
            assert!(!process_path(&directory, "orphan.pid").try_exists().unwrap());
        });
    fs::remove_dir_all(directory).unwrap();
}
