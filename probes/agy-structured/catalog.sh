#!/usr/bin/env bash
# Run the plugins' list_tools in a temporary checkout, not against a Fleet service.
set -euo pipefail
cd "$(dirname "$0")/../.."
lab=$(mktemp -d)
trap 'rm -rf "$lab"' EXIT
git archive HEAD | tar -x -C "$lab"
cd "$lab"
mkdir catalog
packages=()
for provider in tools roles agents codemode; do
    packages+=(-p "fleet-plugin-$provider")
    src=fleet-plugin-$provider/src
    if [[ $provider == codemode ]]; then
        # The rest of plugin.rs needs the wasm-only JS engine. Keep the description and
        # method body verbatim; use an inherent method so no executor is needed.
        {
            echo '//! Probe the code mode listing.'
            echo 'mod bindings; use serde_json::json;'
            echo 'use bindings::exports::fleet::providers::tools::{MaxAge, ToolList, ToolsError};'
            echo 'use bindings::fleet::providers::types::Tool;'
            sed -n '/^const DESCRIPTION:/,/^struct CodeMode;/p' "$src/plugin.rs"
            echo 'impl CodeMode {'
            echo '#[expect(clippy::unused_async, clippy::unused_async_trait_impl, reason = "verbatim WIT method")]'
            sed -n '/^    async fn list_tools(/,/^    }$/p' "$src/plugin.rs"
            echo '}'
        } > "$src/lib.rs"
        echo 'type Probe = CodeMode;' >> "$src/lib.rs"
    else
        echo "type Probe = ${provider^};" >> "$src/lib.rs"
    fi
    cat >> "$src/lib.rs" <<'RS'
#[test]
fn export_listing() {
    use core::task::{Context, Poll, Waker};
    let mut cx = Context::from_waker(Waker::noop());
    let mut future = core::pin::pin!(Probe::list_tools());
    let Poll::Ready(Ok(list)) = future.as_mut().poll(&mut cx) else {
        panic!("expected an immediate listing");
    };
    let tools: serde_json::Value = list.tools.into_iter().map(|tool| {
        let schema: serde_json::Value = serde_json::from_str(&tool.input_schema).unwrap();
        (tool.name, serde_json::json!({
            "description": tool.description, "is_async": tool.is_async, "input_schema": schema,
        }))
    }).collect();
    let toolkits: serde_json::Value = list.toolkits.into_iter().map(|kit| {
        let members: std::collections::BTreeMap<_, _> = kit.tools.into_iter().collect();
        (kit.name, serde_json::json!(members))
    }).collect();
    let listing = serde_json::json!({"tools":tools, "toolkits":toolkits});
    let path = concat!("../catalog/", env!("CARGO_PKG_NAME"), ".json");
    std::fs::write(path, listing.to_string()).unwrap();
}
RS
done
cargo test --locked "${packages[@]}" --lib export_listing >&2
python3 - <<'PY'
import json
from pathlib import Path

print(json.dumps({
    path.stem.removeprefix('fleet-plugin-'): json.loads(path.read_text())
    for path in sorted(Path('catalog').glob('*.json'))
}, indent=2))
PY
