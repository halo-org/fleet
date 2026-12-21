# One Claude step per Fleet generation

**Works for the tested scheduling paths, not a hard one-inference bound or a lossless tool protocol.** Scratch `Models` adapter, no parent workspace, server, WIT or scheduler changes. Extends the live gate in `explore/claude-fleet-checkpoint` with the disposable process approach from `explore/provider-step` and `scratch/provider-bootstrap-53664d4d`. Uses the scheduling cases in `scratch/native-async-01278de2` rather than assuming that a CLI can import arbitrary history.

## Reproduce

Linux x64 with user/network/PID namespaces and iproute2, Rust 1.98.1, Node 26.10.0, npm 11. SDK 0.3.353 and bundled Claude Code 2.1.353, unmodified. Run **from this directory** so Cargo picks up the [isolated runner](isolate.sh).

```sh
cd probes/claude-step
npm ci --ignore-scripts --no-audit --no-fund
cargo fetch --locked
cargo test --locked --offline -- --test-threads=3 --nocapture
cargo fmt --check
cargo clippy --locked --offline --all-targets -- -D warnings
```

Only dependency preparation needs network access. Cargo launches the tests via `env -i` and `unshare -rn --pid --fork` with only loopback up. Each case has its own disposable HOME, cwd and CLI config retained across steps. Each step starts fresh Node and CLI processes with cleared environments and a dummy key. The only HTTP server is a [fake Messages SSE endpoint](messages.mjs). No sign-in, live inference or cloud service. This isolates network traffic, not filesystem access by untrusted code.

## Mapping

1. [step.mjs](step.mjs) offers only fixed in-process MCP stubs. **Hold their replies until `message_stop`** (`includePartialMessages`), not until every callback starts. Later calls can be serial. Acknowledge proposals privately, never execute tools. Collect all assistant blocks; check each call's name, arguments and `tool_use.id` against the observed MCP metadata `claudecode/toolUseId` and the single `PostToolBatch` hook. Return `continue: false`, also set `maxTurns: 1`. Validate the finished query before emitting one `ResponseEnd`. Fleet owns commit, execution and when to generate again. No suspended RPC crosses a generation boundary.
2. [The adapter](tests/sdk/mod.rs) uses the offered Fleet key and async flag, keeping the native call ID as `ToolCallId`. Fork the saved session at the **last assistant block UUID**, before private receipts. The CLI copies earlier assistant UUIDs, message IDs and calls into a **different** session. The tests check this in disposable JSONL (read only), as well as the complete request messages except initial CLI environment reminders and cache markers. No receipts or hook reminders in the checked messages. The prompt uses `client_composed: true` to avoid slash commands and `@path` expansion. This CLI also skips its turn-start attachment pass; don't assume other versions will.
3. Answer the open batch by ID, not position. Send committed results including `is_error`, detach output, or an explicit nonfinal pending marker **only** for missing async calls. After a detach or pending marker, subsequent output is labeled JSON **text** with call ID and error bit. Native results go first, then text in relative event order, including user input. This can move an earlier late result behind a newer native result. Pending is not a Fleet result, proof of execution or a native pending state. Late text loses tool attribution and is not a trust boundary for untrusted output.
4. An older continuation can expose a detach even across a newer batch (observed offset 2, fork at 4). Follow only unique matching child checkpoints against the actual `ModelInput` prefix. Never resume “latest”. Missing or ambiguous checkpoints fail the probe. Even identical regenerated text can leave two matching children: `ModelInput::Assistant` carries no checkpoint ID. Core can rebuild after `InvalidContinuation`, but this mapping **cannot import the rebuilt assistant history** without matching checkpoints. Lost state and foreign conversations need a separate, possibly lossy import path.

[Eight runtime cases](tests/gate.rs) use `fleet_core::run`, the simulator store and deterministic tool streams. They check **23 generations, one Messages POST each, 22 committed responses** and the persisted logs. Cases cover queue overtaking async work, same-name siblings finishing out of order, mixed sync/async with steer before queue, detach and final in the same or separate deltas, wait released by completion or steer, tool interruption, agent interruption excluding async (replacement input) or including async (parks without generating), and an interrupt after a speculative fork finished but before yielding it. The last case discards the uncommitted proposal and forks the committed parent again. It does not establish cancellation of an in-flight HTTP request. Wait is a one-task fixture observing store state, not the tasks WASM plugin or dependency graph.

## Counterexamples

[Direct SDK controls](tests/sdk/controls.rs) bypass Fleet projection:

- Multi-tool SSE waits to send the second tool until the first MCP callback starts. In the eager control it waits for the first returned receipt instead. That puts the receipt **before** the last assistant UUID. The next request silently keeps the receipt instead of Fleet's real result. Gating replies on `message_stop` prevents this in the runtime cases.
- Forking discards the private tail via **unvalidated truncation**. Setting `resumeDropsTurn` to the original prompt UUID rejected the fork before any request: the discarded range does not start with the declared prompt. This is a version-specific optimization, not a guaranteed transcript API.
- Omit a sibling: Claude Code inserts `[Tool result missing due to internal error]`. Send detach and final as two results for one ID: only the first survives. Send that final alone after another assistant response: `(no content)` goes on the wire.
- `max_tokens` after partial text: **two successful requests** with an automatic continuation reminder, despite `maxTurns: 1`. The adapter rejects multiple assistant IDs **after** the work. HTTP 529 then success: two attempts, one visible answer. A hard one-request limit needs enforcement before forwarding, not an SDK result check.
- Two forks of identical input can carry different newly issued IDs (scripted by the fake). Stable replay is not retry deduplication. A nonexistent cursor failed before inference. A duplicate call ID or unoffered tool in a response was rejected after one request.

Fixed agent/context and text fixtures only. The fake checks offered names and presence of the system prompt, not full system equivalence or arbitrary Fleet schema conversion. Tool shapes are hand-written Zod fixtures. The checkpoint index is in memory, fork history grows on disk and a fresh inference can repeat work. No durable retry key, process fencing, disk-loss recovery, compaction, provider switching, token accounting, real model behavior or authorization claims.
