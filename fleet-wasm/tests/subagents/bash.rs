use super::*;
use fleet_wasm::{WasmMount, WasmProcessAccess};
use std::fs;

fn registry(wasm: &Wasm, store: &Store, directory: &Path) -> WasmRegistry {
    let modules = std::env::var_os("FLEET_TEST_WASM").map_or_else(build, PathBuf::from);
    let component = |name| {
        wasm.compile(&fs::read(modules.join(format!("fleet_plugin_{name}.wasm"))).unwrap())
            .unwrap()
    };
    let host = wasm
        .provider(
            &component("host"),
            &JsonObject::new(),
            WasmCapabilities {
                filesystem: vec![
                    WasmMount {
                        host_path: directory.to_owned(),
                        guest_path: directory.to_str().unwrap().into(),
                        read_only: false,
                    },
                    WasmMount {
                        host_path: directory.join("state"),
                        guest_path: "/state".into(),
                        read_only: false,
                    },
                ],
                process: WasmProcessAccess::Any,
                ..WasmCapabilities::default()
            },
        )
        .unwrap();
    let workspaces = WasmRegistry::new();
    workspaces.insert("native", host).unwrap();
    let store = store.clone();
    let tools = wasm
        .provider(
            &component("tools"),
            &object(json!({"output_limit": 9})),
            WasmCapabilities {
                call_state: Some(common::call_state()),
                tool_calls: Some(WasmToolCalls::new(|_, _| Handles)),
                workspace_access: Some(WasmWorkspaceAccess::new(move |agent| {
                    AgentWorkspaces::new(
                        agent,
                        store.agent_access(agent),
                        store.clone(),
                        workspaces.clone(),
                    )
                })),
                ..WasmCapabilities::default()
            },
        )
        .unwrap();
    let registry = WasmRegistry::new();
    registry.insert("tools", tools).unwrap();
    registry
}

fn text(output: &ToolOutput) -> &str {
    let [ContentBlock::Text(text)] = output.content.as_slice() else {
        panic!("expected text")
    };
    text
}

#[test]
fn bash_on_host() {
    let pid = std::process::id();
    let directory = std::env::temp_dir().join(format!("fleet-stream-{pid}"));
    fs::create_dir(&directory).unwrap();
    fs::create_dir(directory.join("state")).unwrap();
    let wasm = Wasm::new().unwrap();
    let store = Store::memory().unwrap();
    let tools = registry(&wasm, &store, &directory);
    let call = |name| context(1.into(), "tools:bash", &format!("{pid}-{name}"));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        start_in(&store, &directory).await;
        let script =
            "echo run >> runs; printf start; head -c 8388608 /dev/zero; printf tail >&2; exit 7";
        let input = object(json!({"command": script}));
        let result = tool_output(tools.execute(&call("long"), false, &input))
            .await
            .unwrap();
        assert!(result.is_error);
        assert_eq!(
            text(&result),
            "start\n[Omitted 8388608 bytes of tool output]\ntail\n[exit status 7]\n"
        );
        let retry = tool_output(tools.execute(&call("long"), true, &input))
            .await
            .unwrap();
        assert!(retry.is_error);
        assert!(text(&retry).contains("interrupted"));
        assert_eq!(fs::read(directory.join("runs")).unwrap(), b"run\n");

        let input = object(json!({"command": "printf soon; exec sleep 30", "timeout_ms": 250}));
        let result = tool_output(tools.execute(&call("timeout"), false, &input))
            .await
            .unwrap();
        assert!(result.is_error);
        assert_eq!(text(&result), "soon\n[timed out]\n");

        let input = object(json!({"command": "printf 1234567890", "background_after_ms": 10000}));
        let output = tool_output(tools.execute(&call("quick"), false, &input))
            .await
            .unwrap();
        assert_eq!(
            text(&output),
            "12345\n[Omitted 1 bytes of tool output]\n7890"
        );

        background(&tools, &call("finish"), &directory, false).await;
        background(&tools, &call("cancel"), &directory, true).await;
    });
    fs::remove_dir_all(directory).unwrap();
}

async fn background(
    tools: &WasmRegistry,
    context: &ToolContext,
    directory: &Path,
    interrupt: bool,
) {
    let script = if interrupt {
        "echo $$ > child; exec sleep 30"
    } else {
        "printf start; while [ ! -f finish ]; do sleep .01; done; printf 1234567890tail >&2; exit 9"
    };
    let input = object(json!({"command": script, "background_after_ms": 0}));
    let mut events = Box::pin(tools.execute(context, false, &input));
    let ToolEvent::Detached(detached) = events.next().await.unwrap().unwrap() else {
        panic!("expected detach")
    };
    let (_, path) = text(&detached).split_once("Output: ").unwrap();
    let log = Path::new(path);
    if interrupt {
        let child = directory.join("child");
        let next = events.next();
        let started = async {
            while !fs::read_to_string(&child).is_ok_and(|s| s.trim().parse::<u32>().is_ok()) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        assert!(matches!(
            futures_util::future::select(next, pin!(started)).await,
            futures_util::future::Either::Right(_)
        ));
        let pid: u32 = fs::read_to_string(child).unwrap().trim().parse().unwrap();
        drop(events);
        check_killed_before_yield(pid);
        let stopped = tools.interrupt(context, &input).await.unwrap();
        assert!(stopped.is_error);
        assert!(text(&stopped).ends_with(path));
        tokio::time::timeout(Duration::from_secs(2), async {
            while Path::new(&format!("/proc/{pid}")).exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    } else {
        fs::write(directory.join("finish"), []).unwrap();
        let result = tool_output(events).await.unwrap();
        assert!(result.is_error);
        assert_eq!(
            text(&result),
            format!(
                "start\n[Omitted 10 bytes of tool output]\ntail\n[exit status 9]\nOutput: {path}\n"
            )
        );
        assert_eq!(fs::read(log).unwrap(), b"start1234567890tail");
    }
    let directory = log.parent().unwrap();
    assert!(path.starts_with("/tmp/fleet-bash-"));
    fs::remove_file(directory.join("pid")).unwrap();
    fs::remove_file(log).unwrap();
    fs::remove_dir(directory).unwrap();
}

/// Let the OS deliver the signal without running Tokio's pending aborts.
fn check_killed_before_yield(pid: u32) {
    let start = std::time::Instant::now();
    while let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) {
        if stat.contains(") Z ") {
            return;
        }
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "child still running"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}
