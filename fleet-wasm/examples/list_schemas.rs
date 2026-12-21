//! Export real tool definitions for the offline Claude schema probe.

use fleet_core::JsonObject;
use fleet_wasm::{Wasm, WasmCapabilities, WasmRegistry};
use serde_json::json;
use std::{env, fs, path::PathBuf};

fn main() -> Result<(), Box<dyn core::error::Error>> {
    let directory = PathBuf::from(env::args_os().nth(1).ok_or("expected plugin directory")?);
    let wasm = Wasm::new()?;
    let registry = WasmRegistry::new();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let mut tools = Vec::new();
    for namespace in ["tools", "agents", "tasks"] {
        let bytes = fs::read(directory.join(format!("fleet_plugin_{namespace}.wasm")))?;
        let component = wasm.compile(&bytes)?;
        let provider =
            wasm.provider(&component, &JsonObject::new(), WasmCapabilities::default())?;
        registry.insert(namespace, provider)?;
        let list = runtime
            .block_on(registry.tool_list(namespace))?
            .ok_or("missing provider")?;
        for tool in list.tools() {
            tools.push(json!({
                "namespace": namespace,
                "name": tool.name.to_string(),
                "description": tool.description,
                "is_async": tool.is_async,
                "input_schema": tool.input_schema,
            }));
        }
    }
    drop(registry);
    drop(wasm);
    println!("{}", serde_json::to_string_pretty(&tools)?);
    Ok(())
}
