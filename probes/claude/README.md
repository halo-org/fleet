# Claude as a Fleet Wasm model (scratch, Linux only)

Based on PR #119 (`3e512f7`), `explore/provider-step`, and `scratch/provider-bootstrap-53664d4d`. Do not install. Only `cfg(test)` wiring in fleet-wasm. No service or sign-in.

```sh
# From repo root: Rust 1.98, Node 26 with npm, Python 3, iproute2, util-linux.
rustup target add wasm32-unknown-unknown
cache=$(mktemp -d)
env -i HOME="$cache" PATH="$(dirname "$(node -p process.execPath)"):/usr/bin:/bin" \
  npm ci --prefix probes/claude --ignore-scripts --no-audit --no-fund
rm -rf "$cache"
probes/claude/run.sh
```

Only dependency preparation needs network access. After caches are populated, use `CARGO_NET_OFFLINE=true probes/claude/run.sh`. The script builds the guest and the real host plugin and runs the ignored test binary in an empty environment with a temporary HOME and private user, network (loopback only) and PID namespaces. Use this script, not a direct CLI invocation. The SDK and its matching native CLI come from the npm lockfile. The only HTTP server is a fake Anthropic Messages endpoint. The key is literally `dummy`.

* `fixture.rs` runs `fleet_core::run` against `Store::memory()`. Only `generate` routes to a registry with a pre-bound, synthetic workspace principal, like the fixed binding in `8aa0536`. No role resolution. Only the separate host component gets mounts and permission to run `node step.mjs` in the pinned directory. No host process, credential, filesystem, worker or HTTP grant to the model. The read-only mount restricts WASI, not Node: the host child writes sessions under `$HOME/private/sessions` and resolves dependencies through a symlink to the checkout. This is a trusted same-UID stand-in, **not isolation**.
* `guest/` exports Models and drives workspace `open/spawn`, concurrent child `send` (including EOF) and `next` through exit. Each generation gets a fresh Store, Node process and CLI. `step.mjs` disables built-ins and exposes one proposal-only MCP stub. The SDK stops at PostToolBatch. The guest emits the proposal and a continuation containing the agent, call ID, session and last assistant UUID.
* Fleet executes the synchronous square tool and commits structured output with **no text fallback**. The next generate receives a tool result and continuation. The guest encodes the structured JSON as the content of a Messages `tool_result` block, not a user text prompt. Forking at the assistant UUID skips the private stub receipt. `check.py` checks the two requests including a randomized argument, call ID, result and absence of the receipt. Rust checks the committed event sequence through turn completion.

Deliberately just two steps, one known schema, buffered `ResponseEnd` only. SDK session replay is version-specific and requires retained disk. No general history reconstruction, compaction, retries, dynamic tool conversion, auth, live inference, remote workspace, or cold install inside the workspace. An actual private grant and isolated environment lifecycle remain product work; the test does not enable model workspace access in Fleet.
