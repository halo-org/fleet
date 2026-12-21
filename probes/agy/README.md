# agy as a Fleet Wasm model (scratch)

One fresh agy 1.6.1 print job per `generate`, not a paused MCP loop. Based on
`9442ba6`, the test-only binding in `88cf892`, and the `finish` experiment in
`8e958dc`. The native batches in `5cbd326` depend on hooks that can fail open.
This probe gives agy no Fleet tools to execute. Do not install it.

## Run

Use a disposable Linux x86-64 VM without credentials. Requires Rust 1.98,
Python 3, iproute2, util-linux with unprivileged user/network/PID/mount
namespaces, and strace on the system path. From the repository root:

```sh
set -eu
rustup target add wasm32-unknown-unknown
d=$(mktemp -d)
trap 'rm -rf "$d"' EXIT
curl -qfsSL https://storage.googleapis.com/antigravity-public/antigravity-cli/1.6.1-5833254750781440/linux-x64/cli_linux_x64.tar.gz -o "$d/agy.tar.gz"
echo "30b9f46b8d3574f6b264ea4599d98ef026e32b46e0bcb1605221d8e2796968adf7ab5e5fafefde73719bca5fc3cc481fdc2716061d0463c76961533e3ebcf2c0  $d/agy.tar.gz" | sha512sum -c -
tar -xzf "$d/agy.tar.gz" -C "$d" antigravity
probes/agy/run.sh "$d/antigravity"
```

Only dependency preparation needs network access. With caches populated set
`CARGO_NET_OFFLINE=true`. `run.sh` verifies the extracted executable, builds
both Wasm components and runs the ignored test in a cleared environment under
`unshare -rn --pid --fork` with only loopback up. It masks `/home`, `/root`,
`/run` and `/tmp`, and binds the temporary lab at `/run/probe`. Each child gets
a new HOME, no programs on PATH, auto-update disabled, a dummy key, and a fake
Gemini SSE endpoint. A loopback DNS stub returns NXDOMAIN, never forwarding
queries. Use the script, not a direct CLI or test invocation.

## What is checked

- `fixture.rs` runs `fleet_core::run` with `Store::memory()`. Only generate
  gets a synthetic workspace principal. No agent workspace resolver. Only the
  real `fleet-plugin-host` gets mounts and permission for the exact command,
  arguments and cwd. The binding rejects file access and sets HOME. The model
  has no direct process, filesystem, HTTP, worker or credential grant.
- `guest/` exports Models, opens the workspace and spawns the unmodified CLI
  directly. It sends one NDJSON message and EOF while draining both pipes.
  It requires exit 0, no truncation, just user/response/finish steps and one
  successful `result.structured_output`. It never parses answer text as a call.
  `cargo test --locked --manifest-path probes/agy/guest/Cargo.toml` checks
  rejection of JSON-looking text and an unexpected native tool step.
- Mock Gemini selects a random number. The guest returns a synchronous Fleet
  `ToolCall` in `ResponseEnd`. Only Fleet's square tool creates `effect.json`
  (exclusive create outside the cwd) and returns structured output without
  text. Before the next generation the fixture checks the result against the
  latest committed event. Gemini answers from the second request's result.
  Rust asserts the five stored events through `TurnEnd::Completed`.
- `check.py` checks both Gemini requests including schema, call ID, argument
  and result against the receipt. It requires an unchanged empty workspace,
  exactly two POSTs and only the test and two agy execs under `strace -f`.
  File tracing showed unsuccessful PATH lookups for `clip.exe`,
  `termux-clipboard-set`, `xclip` and `xsel`. DNS saw `play.googleapis.com`
  (unresolved). The CLI also probes the absent nscd socket. It advertises
  `manage_task` alongside `finish`; no such step was observed. These are
  observations, **not** proof against arbitrary in-process effects. The host
  child is same-UID, outside WASI confinement. agy writes its private HOME;
  `/proc` and parts of the host filesystem are still visible.

Limited to this two-generation shape, fixed IDs, one known schema, fixture
context limits and buffered output. Both the Fleet system prompt and history
are labeled JSON **in user text**, not native Gemini roles, tool responses or
continuation state. No general replay, compaction, retries, async calls,
authentication, live inference, remote provisioning or production workspace grant.
