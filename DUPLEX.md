# One live child for host and workspace commands

**Scratch, not an upgrade.** This replaces `exec` rather than adding interactive exec alongside it. No changes to core or agent scheduling. It breaks the Wasm ABI, changes host workspace process ownership to groups (Linux/macOS), and **disables Sprites workspace launches**. Its private buffered provisioning and file commands still exist. Do not install these plugins into a real Fleet deployment.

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
- No command-wide buffers or push-to-an-unbounded-queue. [The proxy](fleet-wasm/src/wasm_workspaces.rs) has two single-slot request queues with individual replies. No output is requested until `next`. [Local reads](fleet-wasm/src/wasm_process.rs) now use 64 KiB buffers (16 KiB in `8aa0536`). This is not zero-copy or a bound on guest memory: lists are copied at crossings, callers choose write size, and a rogue guest can allocate or issue concurrent imports before rejection. Production needs admission control, memory/byte limits and runtime diagnostics. The price vs WIT byte streams is one async round trip per chunk; the benefit is unambiguous per-call completion and no separate stream, result-future and half-close bridges.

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

Resources do **not** move between Stores. The guest-facing host resource owns a proxy. Each successful workspace launch retains its own provider Store and one Tokio task driving two concurrent exported method loops. Serializing access behind a single lock would prevent reading during a blocked send. Even the local path pays for this; a native workspace could implement Kit directly. Drop the child after exit to free the instance. A hung or forgotten handle can pin the Store until the caller is torn down.

The proxy aborts its task on drop. Destroying the provider Store drops its host resources, including the group guard, even without guest destructors. Cancellation is asynchronous; there is no cleanup acknowledgement, and guest `Drop` cannot reliably perform network cleanup. The ordinary host provider's by-ID `cancel` remains a no-op: the live owner does cleanup. Keep `cancel(binding,id)` for interrupted calls, late starts and remote fencing, plus `is-retry` and the stable original command ID. A retry that could repeat effects is still unsafe. A remote implementation needs independent bounded cancellation and an expiring lease for abandoned sessions, including failure during spawn. This prototype does not automatically call a second Store on every abandoned handle. Runtime failure may surface only as loss of the process.

A workspace ID identifies an environment, the command ID identifies one execution within it, a resource identifies a live owner in one Store, and a PID is a reusable number local to an OS namespace. Bash can display `$$`; don't treat it as authority. A backend session ID belongs in the provider's mapping, not in a portable PID field. Worker keys route to an incarnation, not to a durable process. Reconnect needs an application session identity and a recovery decision, not automatic replay.

[WasmWorkspaceAccess::fixed](fleet-wasm/src/wasm_workspace_access.rs) supplies the **same** workspace surface without an active tool call. It is a provider-wide grant, including workers, not a snapshot of whichever role called first. The fixture pins a separate context and checks the binding on every use. Existing agent factories still resolve per tool call and give no such worker access. There is no product configuration, provisioning policy, or new grants by default. Production must validate untrusted bindings, assign an appropriate principal (the fixture uses a synthetic agent ID), prevent recursive routing, hold environment leases while children live, and order shutdown/release. Do not use a role-derived binding as an enduring provider grant.

Ordinary model Stores go away when generation ends or is dropped. A private worker can retain the child while each new provider call gets its own Store and connection. It cannot move that child into a different plugin, and it is not durable across restart. The fixture deliberately parks only when the protocol is waiting for a reply. An unsolicited-output protocol needs a worker continuously driving `next`, limits and idle retirement. A closed worker connection doesn't resolve an uncertain operation.

### Bash and remote transports

[Bash](fleet-plugin-tools/src/bash/capture.rs) now owns head/tail truncation, stdin EOF and the wall timer. The timer covers spawn too, not workspace open. Timeout drops the pending operation and child, requests cancellation by the original binding and ID, then returns retained output and a timeout **if cancellation succeeds**. This isn't a hard upper bound on cleanup. A separate provider deadline can also report timeout. Backgrounding still detaches the tool while its call runs, not the child from its owner. The existing shell log, PID file, checkpoint and collection command support inspection after detach. `2>&1` in the shell gives intentional merged ordering. Group cleanup is stronger than the previous child-only workspace behavior and can kill intentional background descendants; it isn't containment. Decide that policy before shipping.

A harness can be a workspace executable using stdio directly or relaying to a private socket in the environment. The test opens no network port and gives the worker no sockets, process grant or credentials. The socket is used by the executable, **not** by WASI. There is no always-on service requirement for stdio. A daemon adds deployment, socket permissions, reconnect, TTL and cleanup responsibilities. A caller deadline, socket connect/read timeout, remote command lease and worker shutdown grace are different limits. An idle interactive session isn't necessarily stuck.

Compare `origin/explore/provider-process` at `ce7fab5`, especially `probes/process/README.md`:

| | Fixed request, streamed response | This prototype |
|---|---|---|
| Works when | One complete request, including checkpoint/resume per generation | The same child needs a reply after a preview, tool result or challenge |
| Input lifetime | One list; buffering until request EOF is fine | Explicit half-close; backpressure and simultaneous I/O required |
| Cross-Store work | Can drive once and relay events | Live proxy, retained Store, two concurrent operations; no WIT stream forwarding |
| Between calls | Restart/restore or external daemon | Worker can keep a live query, not guarantee its recovery |
| Failure | Delivery still uncertain | Partial sends, ambiguous EOF and ambiguous peer state too |

The reference tests a model and a Sprites HTTP double. This tests real host pipes, tool calls and a private worker with an offline socket peer. Neither proves a production remote path. A proxy buffering POST until EOF makes interactive replies impossible. Don't silently spool output or try another launch after inconclusive negotiation. For Sprites investigate a non-TTY framed full-duplex transport (e.g. WebSocket) with explicit stdin EOF, exit, signal and bounded frames. Fleet's existing HTTP linker isn't that transport. Keep provider framing out of Kit. Verify actual forwarding, early exit, idle behavior, close semantics and loss of connectivity before promising support. If fixed-only is the actual deployment constraint, don't pretend to satisfy duplex.

## Pressure test on Linux

Use the release plugins and `FLEET_TEST_WASM` below, then run this [probe](fleet-wasm/tests/fixtures/pressure.rs) by itself with `/proc`, coreutils and at least 1024 open files allowed:

```sh
cargo test --release --locked --offline -p fleet-wasm --test process -- --ignored --nocapture
```

One VM, current-thread Tokio, release host and guests, local pipes. Wall time ranges from three alternating runs per implementation (nine samples for Bash) plus one verification run of this branch. Includes spawn and checking every echo byte, excludes component compilation. VM scheduling was noisy. The probe now logs cumulative VM-wide CPU steal ticks alongside RSS to help spot contention.

| Path | `8aa0536` | 64 KiB reads |
|---|---:|---:|
| Kit → host.wasm → cat, 64 MiB in 16 KiB sends | 251–303 ms | 161–299 ms |
| Same, 16 children × 4 MiB | 369–508 ms | 289–450 ms |
| Same, 1 MiB in 64-byte sends | 487–549 ms | 307–540 ms |
| tools.wasm Bash → host.wasm, 64 MiB stdout, retain 8 bytes | 185–262 ms | 67–157 ms |

The strongest signal was bulk Bash output: median **315 → 558 MiB/s** in the alternating runs. Echo needed fewer reads (4096 → 2435–2827 for one large echo), not a reliable speedup. With the same Bash fixture adapted to buffered `exec` on `3bf1e09`, five samples took 77–88 ms, overlapping the duplex rerun. Don't infer a ranking. That path streams **within** host.wasm and returns only captured output across Stores. It also differs in process ownership and where the timer runs. This isn't a comparison to forwarding WIT streams between Stores.

Keep `send`/`next` for interactive use. Larger reads into spare capacity cut bulk round trips without waiting for a full chunk. They reserve up to four times as much space per pending pipe and don't fix tiny writes or reliably help concurrent echoes. Batch writes where the protocol allows. A stream bridge would still need separate acceptance/error and exit signals, explicit EOF and a lifetime owner. A closed stream alone doesn't say whether a send succeeded or a child exited.

- Three waves per run: 96 children, all blocked sending 256 KiB, half also waiting on `next`, half flooding unread stdout. Unread writers stopped at 64 KiB of pipe output. Both versions showed a similar host RSS rise: ~8 MiB on first launch and ~56–58 MiB total under load, excluding children and kernel buffers. Post-teardown RSS was up to ~27 MiB above warm, not another 56 MiB per wave. This stresses blocked writes, not filled read buffers. These are samples, not a memory guarantee. No global admission or input byte limit.
- 14 → 398 → 14 host descriptors, all tracked PIDs gone (including zombies) about 50–106 ms after mass drop in these runs. A concurrent busy Bash with a 250 ms timer returned in 254–261 ms. Under heavier VM contention a later run took 128–756 ms to reclaim, 269–271 ms to time out and 251–414 ms for the same 64 MiB Bash transfer. Review runs saw timeouts up to 327 ms. Drop is still asynchronous, not a cleanup acknowledgement.
- **A stalled outer reader is different.** Stop polling the tool after 100 ms and the child is still present at 600 ms despite a 300 ms Bash timer. The timeout is processed on resume. The probe also drives one foreground Bash call in a `JoinSet` while its result goes unread: the PID disappears before collection at 600 ms. Dropping the owner aborts its pending task rather than detaching it. This is a caller experiment, not automatic background execution or by-ID cancellation. It doesn't solve a stalled runtime or forwarding a full queue of tool events. An independent hard deadline needs a separate ownership decision.

## Reproduce

Tested on Linux with Rust 1.98.1, `/bin/sh`, Bash and `/usr/bin/python3`. After installing the target and fetching dependencies the test is offline:

```sh
rustup target add wasm32-unknown-unknown
export CARGO_PROFILE_DEV_DEBUG=0
cargo build --locked --release --target wasm32-unknown-unknown \
  -p fleet-plugin-host -p fleet-plugin-tools -p fleet-wasm-test-worker
export FLEET_TEST_WASM="$PWD/target/wasm32-unknown-unknown/release"
cargo test --locked --offline -p fleet-wasm --test process
```

- [Native caller through host.wasm](fleet-wasm/tests/process.rs): grant denials, fixed input and EOF produce a preview then exit 8; two writes separated by that preview succeed through to exit 7. Empty write, closed stdin, and an early exit 9 concurrent with a failing 512 KiB write.
- [Two fresh prompt Stores](fleet-wasm/tests/fixtures/duplex.rs) call the [same worker](fleet-wasm/tests/worker/src/component/duplex.rs). The [relay](fleet-wasm/tests/fixtures/relay.py) writes 512 KiB of binary stderr **before** reading 512 KiB of input. The peer then generates 16 random bytes. The worker reads them via stdout, finishes the first call and waits for a second request before replying on the same stdin. The peer verifies the nonce and second request after half-close. The worker checks post-EOF output and exit 7. No model inference, live VM, auth or SDK is involved.
- The worker cancels a pending 512 KiB send and `next` together after 50 ms and drops that child. It leaves a different live handle deliberately undropped at worker shutdown. On Linux the test checks the first PID disappears while the second is still present, then that the second disappears after shutdown. The real tools plugin truncates merged output and times out a group at 300 ms. The test checks absence of all three delayed writes. The tool Store is also dropped when the Bash call returns, so the missing Bash marker cannot distinguish timer cleanup from Store cleanup. These are regression checks, not timing or isolation guarantees.
- For the product path, rebuild all `fleet-plugin-*` packages in the same directory and run `cargo test --locked -p fleet -- bash scripted_agents_use_tools_in_an_in_memory_workspace`. This covers live background logs, immediate detach, timeout, cancellation and sandbox simulation.
