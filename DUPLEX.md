# One live child for host and workspace commands

**Scratch, not an upgrade.** This replaces `exec` rather than adding interactive exec alongside it. No changes to core or agent scheduling. It breaks the Wasm ABI and changes host workspace process ownership to groups (Linux/macOS). Sprites launches are **offline only**, behind `fleet-plugin-sprites/probe` and a test-only linker. Its private buffered provisioning and file commands still exist. Do not install these plugins into a real Fleet deployment.

## Sprites seam

This combines the child in `8aa0536` with the WebSocket framing in `06c3ec6`. The same [two prompt calls](fleet-wasm/tests/fixtures/session.rs) and [private worker](fleet-wasm/tests/worker/src/component/duplex.rs) run against both backends. No second model import, backend export or cross-Store stream bridge.

```text
prompt A, then B → worker.wasm → workspace-access.open / spawn → imported child
  → fixed binding → WasmRegistry → WasmWorkspaces → Sprites.wasm exported child
  → imported WebSocket → TCP 127.0.0.1 → scripted double (does not run argv)
```

- [Sprites](fleet-plugin-sprites/src/sprites/child.rs) owns argv encoding, headers, greeting and non-TTY framing. In the fixture an unset `api_beta` selects legacy (`path`, `stdin=true`, asynchronous greeting); `2026-12-01` selects the version header and mandatory greeting, not the HTTP beta header. `00` prefixes stdin in chunks up to 32 KiB, `04` alone closes it. `01` and `02` distinguish stdout and stderr, `03` needs exactly one status byte. No inferred success on close. The profile assumptions come from the earlier probe, not live verification.
- Only the Sprites provider gets a fake `offline` bearer and a [test socket grant](fleet-wasm/src/wasm/sprites/transport.rs) for one port. No DNS, TLS, redirect, HTTP grant or general socket import. A send waits for WebSocket flush, **not** remote delivery. Independent halves, 1 MiB message limit, 16 KiB requested TCP buffer sizes to force backpressure. No heartbeat while the worker is parked between calls.
- [The double](fleet-wasm/src/wasm/sprites.rs) reads one of sixteen data frames, then sends 512 KiB of binary stderr before draining the remaining stdin. It splits a fresh 16-byte challenge over three stdout messages. Only the second call sends the challenge back with the next request, EOF and no more input. The worker verifies post-EOF output and exit 7. Other launches exercise exit 9 **without the peer reading more or closing**, abandonment with both directions pending, and a leaked child at worker shutdown. The peer checks incomplete input rather than just a timer. A native caller also drops a blocked `next` after ping/pong proves the receive is active, and checks missing grant, unsafe retry, malformed exit and socket loss.
- **Required proxy change:** a terminal read ends the provider driver after replying, even if its writer is blocked. Otherwise a caller joining the two operations could wait forever after observing exit. A write failure alone does not end observation. This is a property of the Wasm workspace proxy, not a guarantee for raw `process.spawn`. There is no replay.
- **Not a lifecycle solution.** The binding represents an already-open workspace. No provisioning, launcher or signal path tested. Only public fixture argv belongs in this URL; nondefault cwd, repos and env are rejected. Disconnect is observable, termination is not. This backend falls short of the drop contract. Cancellation by ID explicitly errors, rather than calling the unrelated buffered wrapper. Solve launch privacy, late starts, cancellation and expiry separately.

**Would one `exec` stream be simpler?** For fixed input and streamed output, yes. For this conversation, no: `06c3ec6`'s single `run` still has input and output streams, two bounded Store bridges, explicit EOF distinct from cancellation, and a task that owns the backend. Input stream acceptance doesn't tell the worker that the WebSocket write finished. Getting that back needs acknowledgements. The child already has one ordered event source and per-write completion. Its costs are two request queues, one retained Store/task and a round trip per chunk. The earlier stream driver could stay alive to try KILL; aborting the child driver cannot. This is a design comparison, not a throughput benchmark.

## Recommendation

Use one child if a caller really needs to answer a live process. Give Bash capture policy, and let a provider's private worker own a conversation with a long-running CLI. Do not add a session service, PID lookup or socket to the workspace port. If the only requirement is a prompt and streamed previews per generation, ship fixed input first. Don't migrate existing deployments to this prototype until a real remote backend can meet the contract.

```text
workspace-access.open() -> binding
workspace-access.spawn(binding, is-retry, command) -> child
child.send(some(bytes))    # await transport acceptance; repeat
child.send(none)           # explicit stdin EOF, once
child.next()               # stdout(bytes) | stderr(bytes) | exit(status)
drop(child)                # request cleanup; not rollback or proof of death
```

[process.wit](fleet-wasm/wit/process.wit) defines the resource once. Direct `process.spawn` and `spawn-group`, workspace imports and provider exports use that exact interface. Launch authority stays separate: host paths, env inheritance/removal and command grants vs a selected environment, view-relative cwd, additions to its environment and execution identity. Importing `children` doesn't grant host execution. The host plugin implements its exported child by wrapping an imported child. Kit mirrors this as two operations on a live object, independent of Wasmtime and Tokio. `read` and conditional `write` didn't turn into shell scripts.

### Why these two methods

- `send` takes an owned chunk, not a stream writer. Empty bytes are not EOF. On host, success waits for **all** bytes to enter the OS pipe, or for its writer to close. Enqueueing a message to the other Store is not success. A remote provider would need to define its transport acceptance point. None of this proves that the application read, applied or durably committed anything. Never retry a failed/cancelled write blindly. Use explicit lengths, end records and application acknowledgements if partial input is dangerous. On abrupt teardown even an OS pipe can look like EOF.
- `next` merges **readiness**, not bytes. Output retains its pipe, not write boundaries or a total order across pipes. Exit is a terminal event, not stream EOF. A read error or lost Store is not exit 0. The host polls leader status while draining both pipes, so in-group descendants cannot hold output open after the leader exits. `spawn` alone doesn't own descendants. There is no independent wait, PID, PTY, resize, signal ladder, or kill-and-then-drain. If someone needs to observe leader death separately from EOF this interface is too small.
- Use at most one call per direction at a time. Overlap writes and reads for a general protocol, including fixed input. A child filling stderr before reading stdin deadlocks a sequential writer. Never repeatedly cancel the losing half of a read/write race and reuse the child. Keep both operations alive, or abandon the session. A send failure can coexist with an observable exit code.
- No command-wide buffers or push-to-an-unbounded-queue. [The proxy](fleet-wasm/src/wasm_workspaces.rs) has two single-slot request queues with individual replies. No output is requested until `next`. [Local reads](fleet-wasm/src/wasm_process.rs) return at most 16 KiB each. This is not zero-copy or a bound on guest memory: lists are copied at crossings, callers choose write size, and a rogue guest can allocate or issue concurrent imports before rejection. Production needs admission control, memory/byte limits and runtime diagnostics. The price vs WIT byte streams is one async round trip per chunk; the benefit is unambiguous per-call completion and no separate stream, result-future and half-close bridges.

### Ownership, authority and recovery

```text
prompt Store A or B --> private worker Store (same component, different engine)
                              | workspace-access.spawn / child.send / child.next
                              v
                     host grant -> kit -> registry
                              v
                     workspace provider Store (host.wasm)
                              | process.spawn-group / child.send / child.next
                              v
                     OS pipes -> Python relay -> Unix socket -> fixture
```

Resources do **not** move between Stores. The guest-facing host resource owns a proxy. Each successful workspace launch retains its own provider Store and one Tokio task driving two concurrent exported method loops. Serializing access behind a single lock would prevent reading during a blocked send. Even the local path pays for this; a native workspace could implement Kit directly. Exit or read failure frees the provider instance. A hung or forgotten handle without a terminal read can pin the Store until the caller is torn down.

The proxy aborts its task on drop. Destroying the provider Store drops its host resources, including the group guard, even without guest destructors. Cancellation is asynchronous; there is no cleanup acknowledgement, and guest `Drop` cannot reliably perform network cleanup. The ordinary host provider's by-ID `cancel` remains a no-op: the live owner does cleanup. Keep `cancel(binding,id)` for interrupted calls, late starts and remote fencing, plus `is-retry` and the stable original command ID. A retry that could repeat effects is still unsafe. A remote implementation needs independent bounded cancellation and an expiring lease for abandoned sessions, including failure during spawn. This prototype does not automatically call a second Store on every abandoned handle. Runtime failure may surface only as loss of the process.

A workspace ID identifies an environment, the command ID identifies one execution within it, a resource identifies a live owner in one Store, and a PID is a reusable number local to an OS namespace. Bash can display `$$`; don't treat it as authority. A backend session ID belongs in the provider's mapping, not in a portable PID field. Worker keys route to an incarnation, not to a durable process. Reconnect needs an application session identity and a recovery decision, not automatic replay.

[WasmWorkspaceAccess::fixed](fleet-wasm/src/wasm_workspace_access.rs) supplies the **same** workspace surface without an active tool call. It is a provider-wide grant, including workers, not a snapshot of whichever role called first. The fixture pins a separate context and checks the binding on every use. Existing agent factories still resolve per tool call and give no such worker access. There is no product configuration, provisioning policy, or new grants by default. Production must validate untrusted bindings, assign an appropriate principal (the fixture uses a synthetic agent ID), prevent recursive routing, hold environment leases while children live, and order shutdown/release. Do not use a role-derived binding as an enduring provider grant.

Ordinary model Stores go away when generation ends or is dropped. A private worker can retain the child while each new provider call gets its own Store and connection. It cannot move that child into a different plugin, and it is not durable across restart. The fixture deliberately parks only when the protocol is waiting for a reply. An unsolicited-output protocol needs a worker continuously driving `next`, limits and idle retirement. A closed worker connection doesn't resolve an uncertain operation.

### Bash and remote transports

[Bash](fleet-plugin-tools/src/bash/capture.rs) now owns head/tail truncation, stdin EOF and the wall timer. The timer covers spawn too, not workspace open. Timeout drops the pending operation and child, requests cancellation by the original binding and ID, then returns retained output and a timeout **if cancellation succeeds**. This isn't a hard upper bound on cleanup. A separate provider deadline can also report timeout. Backgrounding still detaches the tool while its call runs, not the child from its owner. The existing shell log, PID file, checkpoint and collection command support inspection after detach. `2>&1` in the shell gives intentional merged ordering. Group cleanup is stronger than the previous child-only workspace behavior and can kill intentional background descendants; it isn't containment. Decide that policy before shipping.

A harness can be a workspace executable using stdio directly or relaying to a private socket in the environment. The host test opens no network port and gives the worker no sockets, process grant or credentials. The socket is used by the executable, **not** by WASI. There is no always-on service requirement for stdio. A daemon adds deployment, socket permissions, reconnect, TTL and cleanup responsibilities. A caller deadline, socket connect/read timeout, remote command lease and worker shutdown grace are different limits. An idle interactive session isn't necessarily stuck.

Compare `origin/explore/provider-process` at `ce7fab5`, especially `probes/process/README.md`:

| | Fixed request, streamed response | This prototype |
|---|---|---|
| Works when | One complete request, including checkpoint/resume per generation | The same child needs a reply after a preview, tool result or challenge |
| Input lifetime | One list; buffering until request EOF is fine | Explicit half-close; backpressure and simultaneous I/O required |
| Cross-Store work | Can drive once and relay events | Live proxy, retained Store, two concurrent operations; no WIT stream forwarding |
| Between calls | Restart/restore or external daemon | Worker can keep a live query, not guarantee its recovery |
| Failure | Delivery still uncertain | Partial sends, ambiguous EOF and ambiguous peer state too |

The reference tests a model and a Sprites HTTP double. A proxy buffering POST until EOF makes interactive replies impossible. Don't silently spool output or try another launch after inconclusive negotiation. Fleet's existing HTTP linker isn't a WebSocket transport. Verify actual forwarding, early exit, idle behavior, close semantics and loss of connectivity before promising support.

## Reproduce

Tested on Linux with Rust 1.98.1, `/bin/sh`, Bash and `/usr/bin/python3`. After installing the target and fetching dependencies the test is offline:

```sh
rustup target add wasm32-unknown-unknown
export CARGO_PROFILE_DEV_DEBUG=0
cargo build --locked --release --target wasm32-unknown-unknown \
  -p fleet-plugin-host -p fleet-plugin-tools -p fleet-wasm-test-worker
export FLEET_TEST_WASM="$PWD/target/wasm32-unknown-unknown/release"
cargo test --locked --offline -p fleet-wasm --test process

# Separate scratch artifact. Linux network namespace with loopback only.
cargo build --locked --release --target wasm32-unknown-unknown \
  -p fleet-plugin-sprites --features probe
cargo test --locked -p fleet-wasm --lib --no-run
unshare -rn sh -ec 'ip link set lo up; cargo test --locked --offline -p fleet-wasm --lib websocket_workspace_child -- --ignored --nocapture'
```

The feature build overwrites `fleet_plugin_sprites.wasm`. Rebuild without `probe` before running other suites.

- [Native caller through host.wasm](fleet-wasm/tests/process.rs): grant denials, fixed input and EOF produce a preview then exit 8; two writes separated by that preview succeed through to exit 7. Empty write, closed stdin, and an early exit 9 concurrent with a failing 512 KiB write. A descendant in a separate session keeps stdin open until hangup or a safety timeout. The proxy must release the stalled writer without waiting for the descendant.
- [Two fresh prompt Stores](fleet-wasm/tests/fixtures/duplex.rs) call the [same worker](fleet-wasm/tests/worker/src/component/duplex.rs). The [relay](fleet-wasm/tests/fixtures/relay.py) writes 512 KiB of binary stderr **before** reading 512 KiB of input. The peer then generates 16 random bytes. The worker reads them via stdout, finishes the first call and waits for a second request before replying on the same stdin. The peer verifies the nonce and second request after half-close. The worker checks post-EOF output and exit 7. No model inference, live VM, auth or SDK is involved.
- The worker checks exit 9 during a 512 KiB write. A different child acknowledges a prefix of a 512 KiB send, then stops reading. The worker cancels both pending directions after 50 ms and drops that child. It leaves a different live handle deliberately undropped at worker shutdown. The real tools plugin truncates merged output and times out a group at 300 ms. The test checks absence of all three delayed writes. The tool Store is also dropped when the Bash call returns, so the missing Bash marker cannot distinguish timer cleanup from Store cleanup. These are regression checks, not timing or isolation guarantees.
- For the product path, rebuild all `fleet-plugin-*` packages in the same directory and run `cargo test --locked -p fleet -- bash scripted_agents_use_tools_in_an_in_memory_workspace`. This covers live background logs, immediate detach, timeout, cancellation and sandbox simulation.
