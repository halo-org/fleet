# Claude MCP gate through Fleet `Models`

Scratch integration test. One real `fleet_core::run` drives one live Claude Agent SDK `query` per test, including bundled Claude Code and SDK MCP. No changes to core or the parent workspace. The store and roles are from `fleet-simulator` with delays and faults disabled. The Fleet `Tools` and loopback Messages SSE responses are deterministic fixtures.

## HTTP host experiment

The Rust model adapter and Claude process need not share a machine. A separate Node service hosts the SDK and its MCP gate. All operational data travels over one HTTP POST per generation (plus injected retries). Test-only parent pipes convey the random loopback address and bearer credential at startup and signal teardown at EOF. No inbound calls to Fleet, general shell endpoint, reverse MCP connection, shared working files, or long-lived socket between steps.

The probe explicitly closes HTTP connections. It drops delivery just after receiving an accepted frame on **both** of the first two steps (including when returning MCP results). It retries each with conflicting content (409), then with the original content. Repeated POSTs attach to the in-progress response or replay a completed one. Every completed step is requested again and the replay is byte-identical. The fake Messages endpoint asserts the original request counts and order. Preview text is emitted as NDJSON; the test adapter checks the frames after collecting the full reply, not as live UI previews.

One trusted session per service here. Step numbers, history offsets and exact request bytes are test stand-ins, not a durable identity protocol. A real deployment needs authenticated HTTPS, bounded requests, frames and sessions, binding to provider/agent/context, a distinct attempt key, expiration, and explicit cancellation/cleanup. A restart loses this in-memory duplicate cache. A retry after loss is not guaranteed to avoid another inference. No production WASM, actual Sprites, live credentials, or remote proxy behavior tested.

## Run

Tested on Linux x64, Node 26.10.0, npm 11.19.1 and Rust 1.98.1. Keep npm optional dependencies enabled for the bundled executable.

```sh
cd probes/claude-fleet
npm ci --ignore-scripts --no-audit --no-fund
cargo test --locked -- --nocapture --test-threads=1
# Or just the key case:
cargo test --locked async_only -- --nocapture
# Optional on Linux with user namespaces and iproute2, after fetching dependencies:
unshare -rn sh -c 'ip link set lo up && cargo test --locked --offline -- --test-threads=1 --nocapture'
```

No account, real key, Claude installation or Fleet server needed. Rust starts Node in a new empty temp directory with only `PATH` and fresh `HOME` and `TMPDIR` paths. The CLI gets an explicit environment with the same private paths, a fresh config directory, dummy key, `ANTHROPIC_BASE_URL` on `127.0.0.1`, and nonessential traffic disabled. No built-ins, settings sources or other MCP servers requested. The fixture checks the dummy key and exact offered tool names on streamed requests. Dependency installation needs registry access. This is not an OS network sandbox.

## Async-only trace

1. The first `Models::generate` sends the initial user input. Claude Code calls the loopback endpoint. Its response proposes `toolu_slow`. The MCP callback may start immediately, but it cannot answer. The worker collects `tool_use` from SDK **assistant** messages and identifies the batch at `message_stop`. For an async-only batch it closes the native tool calls with private proposal receipts, stops via `PostToolBatch` (`onFailure: block`) and checks that the batch stopped without another inference before yielding the proposals. No callback executes Fleet tools.
2. The adapter maps the offered alias to the Fleet key and takes `is_async` from `ModelContext`. It emits `ResponseEnd` with the proposal and a continuation. Core commits the call and `Completed`. Only Fleet executes the tool. When execution starts the test client sends a real `Queue` message. The tool cannot finish until the client releases it.
3. The second `generate` gets **only the queued user input**, not a result. The worker sends it through streaming input to the same query. The server verifies that Messages request 2 has the queued question as its own text block, **outside** the tool result, and no final output. Only then does it answer `answered queue`.
4. The client waits for the stored answer and its turn end and checks that the slow call is still prepared, async and unresolved. It releases the tool. The third `generate` gets the committed `ToolResult`. The adapter sends `Fleet result toolu_slow: slow finished` as **new user text**. Request 3 has that text after the queued answer and still only one native `tool_result`. The server answers `received late result`.

The test checks the complete store trace, not just the worker log:

```text
start probe → async toolu_slow → completed
queued question → answered queue → completed
toolu_slow = slow finished → received late result → completed
```

This preserves Fleet scheduling, **not a one-to-one mapping of turns or results**. On this SDK version stopping the batch adds a hook reminder. The queued question is no longer folded into a tool result. `proposal only` is an adapter acknowledgement, never a Fleet result. Once answered, that MCP call cannot also carry the late output. The text fallback loses native tool attribution and is not a safe general encoding for untrusted results.

## Other cases

| Test | Checks and observations |
| --- | --- |
| `mixed_batch` | One assistant response proposes async slow first, sync fast second. Core supplies the fast result before continuing. Both replies are available by ID at the gate: pending for slow, real output for fast. The fast callback was observed starting only **after** the slow callback returned. Waiting for both invocations to yield would deadlock. The queue runs after continuation and before the slow result. |
| `detached_sync` | `ToolEvent::Detached` supplies the MCP reply. The queue runs before the final output. In the recorded run core selected the earlier proposal continuation (offset 2, not 6) to keep the detach visible. The live adapter verifies and skips four already applied inputs rather than submitting them again. |
| `interrupted_sync` | While the sync tool waits, `interrupt_agent` supplies a replacement queued question. Core commits `Tools::interrupt` output and `Interrupted`. The next generation sends the error result and question; the server checks `is_error` and that the question follows separately after stopping the native batch. This tests Fleet interruption of the tool, not cancellation of an in-flight SDK generation. |

`tests/gate.rs` drives core and checks commits. `tests/sdk/mod.rs` adapts the port to HTTP with line-delimited JSON responses. `worker.mjs` owns the SDK query, MCP gate and prompt stream. `messages.mjs` checks actual HTTP bodies before emitting the next scripted response. A 30 s test deadline bounds deadlocks; elapsed time never releases a tool.

This only tests one tool batch per live worker, fixed tools, empty arguments and text. Continuations are offsets in a matching in-memory history, not restorable sessions. Unexpected inputs fail the test. No retry, crash, commit conflict, stale worker, long idle timeout, provider switch, compaction, real effects, billing or model quality claims. A blocked synchronous tool can still outlast the MCP timeout; a production adapter would need to discard expired workers and handle history recovery.
