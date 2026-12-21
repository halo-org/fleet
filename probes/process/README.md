# A remote process behind the model provider

**Start with one fixed input per generation and stream stdout, stderr and exit.** This is enough if a generation can send one complete request and consume previews and a final answer or tool proposals. It does not implement an interactive CLI. If a live program really needs replies during the generation, the Wasm bridge works, but I would use non-TTY Sprites WebSocket exec, not bet on bidirectional POST. Neither transport by itself preserves a process across generations.

This is a scratch experiment, not a Fleet feature. No changes to core, kit, the workspace contract, agent scheduling, grants or the production linker. No real Sprites, model, SDK, remote proxy or credentials in the test. In particular, **HTTP behavior here is the fixture's**, not a measurement of Fly's network.

## Reproduce

Linux, Rust 1.98.1 and Python 3.11+ (tested with 3.14). Child processes use only `/usr/bin:/bin` for Python 3, Bash, `mkfifo`, `flock` and other standard commands. Run from the repository root with the default target directory. Fetch/build dependencies first. The last step needs only loopback; `fixture.py` starts the server, runs the ignored Rust test with Cargo offline and checks the remote outcomes too.

```sh
rustup target add wasm32-unknown-unknown
cargo build --locked --release --target wasm32-unknown-unknown \
  -p fleet-plugin-sprites -p probe-model --features fleet-plugin-sprites/probe
cargo test --locked -p fleet-wasm --lib --no-run
unshare -rn sh -c 'ip link set lo up && python3 probes/process/fixture.py'
# Or without user namespaces: python3 probes/process/fixture.py
```

Don't rebuild Sprites without `probe` between those commands; it overwrites the same wasm file. **Do rebuild without `probe` before installing that file in Fleet.** No need to install the plugin, start Fleet, set up a VM or expose a service. The listener is a test double for the Sprites API, **not** a proposed server to deploy. It allows just two checked scripts and known argument lists, runs them in a private temporary directory with a minimal environment, and substitutes that directory for `/tmp` in both scripts.

## What actually runs

```text
WasmModels::generate → model.wasm (models.generate)
  → remote.fixed or remote.duplex → host bridge → another Store
  → Sprites.wasm (backend) → wasi:http/client@0.3.0 → Wasmtime HTTP/1.1
  → loopback POST /v1/sprites/fixture/exec → Bash → peer.py
```

* [WIT](wit/probe.wit) separates the model import from the workspace plugin's optional export. The [test linker](host.rs) selects the provider, a named already-open environment and a command ID. The [model](model/src/lib.rs) gets no API key, network, host process, workspace selector or role workspace. It uses the model name to choose a scenario and the system prompt as payload. No real inference, history handling, compaction or tool execution.
* The [feature build](sprites/plugin.wit) includes Sprites' normal exports. The [extra export](../../fleet-plugin-sprites/src/sprites/probe.rs) reuses configuration parsing, the credential import, URL and WASI request construction, response consumption and the original cancellation script. Only this test's Sprites Store rewrites the destination to loopback and supplies `offline`. No real API calls. The backend uses a new [streaming wrapper](run.sh), not `workspaces.exec`, which spools output to files until completion. The normal client also joins upload with header acquisition **before** reading the body; that would block this exchange. We drive upload and response consumption concurrently.
* Wasmtime stream readers are Store-local. Each crossing here uses a `StreamConsumer`, a single-sender capacity-zero futures channel (one reserved item), and a `StreamProducer` in the other Store. One typed event stream keeps stderr draining even if the caller only wants stdout. Exit or error is terminal; EOF alone isn't success. There is a 1 MiB per-frame decoder cap, not a total output limit. Queues bound items, not arbitrary guest allocations or HTTP buffers. In an earlier experiment consuming our own WIT event stream inside the same Sprites instance trapped on Wasmtime 50.0.1 (intra-component non-numeric stream). Cancel instead calls the transport directly.
* Fixed input is a list, copied across both component boundaries. Duplex adds the reverse bridge, stdin half-close, simultaneous pumping, short-write and early-exit handling. Half-close here is ambiguous on Store loss (see `abandon`). A write is not an application acknowledgement. The model here does lockstep small writes; big simultaneous writes require ongoing reads in both directions. A stopped model consumer can stall the remote process.
* A host task drives a fresh Sprites instance and races backend completion against loss of the model's reader, including entire Store drop. Before observed exit, loss or failure triggers `backend.cancel` in a fresh Store with the same target and ID. It runs a second exec that fences late starts and signals a FIFO. The watchdog signals the child's process group on cancel or after 15 s. Cancellation diagnostics go to the test, not a dead guest. A protocol error, including early exit before input EOF, also requests cleanup conservatively. No automatic replay, including auth retries.

## Evidence

One isolated run, elapsed from the start of each `generate`, after component compilation. Timings include local Python launch, debug host and scheduling; the first case includes cold costs. Neither a benchmark nor a Sprites latency estimate. Assertions use causal gates, not those timings.

| Case | Check / observation |
|---|---|
| `duplex` | Child reads prompt, sends a fresh 128-bit challenge, requires it back on the **same** stdin, requires EOF, then emits more output. Model delta at 634 ms, success at 678 ms. Cannot pass by precomputing the second write. |
| `fixed` | Server buffers all 262,151 bytes before spawn. Child requires EOF, emits `preview`, refuses to finish until the Rust consumer sees the delta and touches a test-only latch. Preview at 160 ms, success at 210 ms. |
| Both successes | Model checks 1 MiB of binary stderr including channel marker bytes, plus stdout and successful exit before `ResponseEnd`. Fixture splits frame headers across HTTP chunks. |
| `buffered` | Same duplex guest, server waits for request EOF before starting. After 500 ms waiting for more input the fixture returns 408 to break the circular wait. Not a platform timeout. |
| `unframed`, `truncated` | Missing negotiation rejected even though execution may have started. Partial exit frame fails even after a `done` preview. No fallback second start. |
| `nonzero`, `early` | Exit 7 is a process result, interpreted by this model as failure. This is really the wrapper's status: 125 (e.g. fenced start) and 137 (e.g. watchdog kill) are indistinguishable from those program codes. Exit 9 with stdin still open errors instead of hanging on the input pump. |
| `cancel` | Drop `generate` immediately after `running` (137 ms). Independent cancel finished at 149 ms. Wrapper reported 137; an in-group descendant did not perform its delayed write. |
| `abandon` | Drop with duplex stdin **still open** after the child says it needs more input. The fixture delays cleanup by 50 ms and logs whether the peer saw EOF before being killed. This is an observation, not a guaranteed ordering. |

**Cancellation is not a safe half-close.** Dropping the model Store can drop the input sender, which the backend treats as a normal end of input. We observed a clean HTTP terminating chunk and a child that read EOF before the cancel request stopped it. A peer that acts on EOF could commit partial input. A real duplex protocol needs an explicit end/commit record, checked by the peer, and should distinguish aborted uploads from clean ones at the WIT/HTTP boundary too. The probe deliberately exposes the race. Fixed input removes the producer lifetime problem, not uncertainty about whether the remote received the request. Fixed mid-upload drop wasn't tested.

Nine start POSTs, six cleanup POSTs. One extra Sprites Store and one task per in-flight generation, plus a new Store on cancellation. Local release guest sizes: Sprites 544,350 bytes without versus 629,594 with both paths (+85,244); model 144,308 bytes. No new third-party packages. No memory or production throughput measurements.

## What Sprites supports

Public references checked December 21, 2026. Don't combine these APIs into a single contract:

* [Legacy HTTP exec](https://docs.fly.io/sprites/api/exec/execute-command.md) takes repeated `cmd` and raw stdin. Legacy stream IDs without lengths can't demultiplex arbitrary bytes after HTTP splitting/coalescing ([SDK parser](https://github.com/superfly/sprites-js/blob/1128985d1f30c1d4f8afe1812e9a301f12157918/src/exec.ts#L430-L540)). Fleet's existing Bash wrapper avoids this with encoded output but gives no live previews. A streaming variant could run one remote encoder, keep both child pipes drained and emit safe tagged records on one channel, at additional CPU and ~33% base64 overhead. Still needs response flushing and a checked final record.
* **What we modeled:** [flyctl's Sprites 2 compatibility path](https://github.com/superfly/flyctl/blob/c9332287fea16567012f9fba087dd624e7fae459/internal/command/sprites/exechttp.go#L20-L216) uses unversioned POST with `stdin=true&frames=length`, requires `Sprites-Exec-Frames: length`, then reads a channel byte, big-endian u32 size and payload. 1/2 are stdout/stderr; 3 carries one exit byte. This is client implementation evidence, **not** proof the server accepts, forwards or flushes before request EOF. No version header here, unlike the Fleet plugin's optional `Sprites-Api-Beta`. Test negotiation, buffering, idle behavior and actual limits before relying on this path. Missing header is too late to safely retry via another transport.
* [Versioned HTTP exec](https://docs.fly.io/sprites/api/2026-12-01/exec/run-a-command.md) uses `Sprites-Api-Version: 2026-12-01`, JSON argv/command and NDJSON events. Choose base64 for exact bytes. **No stdin field** ([Go SDK explicitly rejects it](https://github.com/superfly/sprites-go/blob/bdaae857f5c8070afc436184b17038b5700be7d5/exec.go#L178-L249)). Staging a private request file then executing a reader costs another operation and cleanup. 30 s default, 600 s max. Final output retention is 1 MiB default / 10 MiB max per channel, not a cap on streaming events. Separately, [Fleet's existing beta implementation](../../fleet-plugin-sprites/README.md#limitations) budgets 10 MiB **request** and 590 s command + 10 s reporting. Don't project those values onto every transport.
* [Non-TTY WebSocket exec](https://docs.fly.io/sprites/api/2026-12-01/websockets/open-an-exec-session.md) gives a session ID, binary messages (0 stdin, 4 stdin EOF, 1/2 output, 3 exit), signal controls and offset-based reattachment. Last disconnect allows 30 s for reattachment on Sprites 2. [Signal by ID](https://docs.fly.io/sprites/api/2026-12-01/exec/signal-an-exec-session.md) rather than relying on disconnect. Output replay does not acknowledge input. The [JS SDK](https://github.com/superfly/sprites-js/blob/1128985d1f30c1d4f8afe1812e9a301f12157918/src/websocket.ts#L13-L51) chunks at 512 KiB citing a 1 MiB v2 frame limit. [Fly reports](https://docs.fly.io/sprites/sprites-2/troubleshooting.md) large stdin uploads can fail. Fleet links HTTP, not an upgraded socket, WebSocket or raw network interface. Would need a host transport with bounded messages, TLS, ping/close handling and lifecycle, leaving Sprites framing to the plugin. Not tried here.
* [Sprites 2 limits](https://docs.fly.io/sprites/sprites-2/overview.md) include 32 concurrent exec sessions per Sprite. Leave capacity for provisioning, file operations and cancellation by exec. A separate POST per interactive write into a named pipe avoids WebSocket support but adds a round trip, slot contention, ordering, stale writers and an ambiguous-delivery problem per write. Polling workspace files also loses immediate streaming.

## Scope of a next step

A model provider could own a separate, stable workspace binding and use the existing plugin's open/setup to install a pinned bundled adapter in the VM. Send one request over stdin per generation. Keep prompts, keys and data out of argv (in the URL here). The model controls its protocol; the transport only needs bytes, process outcome and cancellation. This avoids a separately deployed HTTP service, public VM port or reverse callback. This probe assumes an open target and a staged peer; provisioning, adapter distribution/upgrades, secret delivery and release are **not** implemented.

For a stateless or checkpointable harness, pay startup/restore per generation, return proposals and resume from committed results next time. For a live SDK query blocked on an MCP result across generations, a one-shot child **cannot** keep that query alive. Possible compromise: a short-lived per-generation relay to a VM-local daemon over a private Unix socket. No external service, but now bootstrap, supervision, idempotent step IDs, result replay, TTL and lost-session recovery are the adapter's job. Alternatively a Fleet private worker can own a long-lived duplex connection; workers today run the same component, not the Sprites plugin, so the bridge must also be available there. Ordinary `generate` loses its Store on response end or drop. Duplex on that Store alone does not solve this.

Prefer the smaller interface unless there is a concrete requirement for a reply before a generation can end. Either way use an explicit timeout, a host-owned cancel path and a remote lease. The scratch IDs are sequential within one run; production needs unique attempts across restarts, bounded cleanup, admission control and handling for abandoned stop directories. This Bash group is not containment or race-free PID ownership. Daemons, host crashes, expired keys, lost cleanup requests and VM restarts can defeat it. Neither a timeout nor a dropped stream proves what executed. Recovery needs an application protocol, not automatic re-execution. No cost or correctness claim for real model retries or persistent sessions.
