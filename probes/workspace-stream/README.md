# Stream workspace exec into Bash

Scratch experiment, **not an upgrade or a deployment recipe**. Based on `3bf1e09` and informed by `explore/provider-process` (`ce7fab5`, `probes/process/README.md`). No production PR, live services, credentials, models or real Sprites. The test executes local commands. The workspace ABI is replaced, not extended. Rebuild host and guests together; the WIT package version has not been bumped.

## Recommendation

Use one fixed input and **one backpressured sequence of stdout, stderr and a mandatory outcome** for a command. This works both for Bash and for a client parsing a protocol as bytes arrive. Don't introduce a second, buffered exec. Put capture next to the consumer. Keep host process and workspace as separate capabilities. Don't change core or expose raw chunks as Fleet tool events.

[Kit](../../fleet-kit/src/workspaces.rs) and [WIT](../../fleet-wasm/wit/workspaces.wit) retain the same command ID, retry flag, environment, view, timeout and cancellation operation. No `output-limit`, head, omission count or tail on either workspace interface. The command supplies all stdin, including an empty list for immediate EOF. Fixed doesn't imply atomic delivery. The host guest still treats incomplete writes (including broken pipe if the child stops reading) as errors even if a child status is available. This is not a terminal or a session spanning tool calls.

```text
exec(context or binding, is-retry, command)
    -> result<stream<result<workspace-event, workspaces-error>>, workspaces-error>
workspace-event = stdout(bytes) | stderr(bytes) | exit(code(i32) | terminated | timed-out)
```

* The outer result admits or rejects the operation (e.g. permission or unsafe retry). Getting a stream doesn't guarantee a child was started. An observation error can occur even after useful bytes. Neither kind of error proves nothing ran. A stream-only signature would remove a layer but force every immediate denial, lookup and binding failure through a producer. Worth reconsidering if callers consistently erase that distinction.
* Preserve byte order per channel, **not** write boundaries or relative timing between channels. Drain one stream through the first exit or error, even if you don't care about one channel. No second wait, no waiting for EOF after a terminal event. EOF alone is loss, not exit zero. Timeout is an outcome, not a transport error. On host the deadline covers delivery, including waiting on a slow reader, as well as running the program. Backpressure can therefore lead to a timeout and partial output **even if the child already exited normally**. The outcome is for the operation, not proof that the process was still alive. Don't automatically restart after loss.
* Two byte streams could reduce component copying, but require every client to drive both pipes, reconcile two read results with a separate exit, and decide what to do if the child exits before a pipe closes. A single ordered stream avoids those failure modes for callers. A consumer that stops reading can still stall **both** pipes. Fixed input avoids coordinating another writer and avoids treating disappearance of an incremental input producer as a successful commit. It does not support interactive replies.

## What runs

```text
WasmRegistry.execute → tools.wasm / Bash → workspace-access.exec
  → AgentWorkspaces → WasmRegistry.exec → host.wasm / workspaces.exec
  → process.spawn → local Bash
```

[Host guest](../../fleet-plugin-host/src/process.rs) pumps stdin, reads both pipes fairly, checks both pipe results and waits concurrently, racing the whole operation against its deadline. Reads are at most 16 KiB. It still uses `spawn`, not `spawn-group`. [Provider bridge](../../fleet-wasm/src/wasm_workspaces.rs) runs the provider Store on a Tokio task so deadlines can advance while a caller isn't pulling. A single sender on `mpsc::channel(0)` has one reserved item. The consumer checks space before lifting another item. The terminal result comes from the driver **after** queued bytes, including explicit failure for a lost writer. The [access bridge](../../fleet-wasm/src/wasm_workspace_access.rs) polls the Kit stream directly into the other Store. No unbounded forwarding queue. This bounds items, not arbitrary guest allocations, kernel buffers or the size of fixed stdin. Kit uses a boxed owned stream so wrappers don't borrow temporary commands or views.

[Bash](../../fleet-plugin-tools/src/bash/output.rs) keeps a bounded head and rolling tail per channel, counting discarded bytes. `exec 2>&1` still merges at the shell, not by guessing pipe order. The UTF-8 boundary adjustment, exit text, final host tool output ceiling and model-visible event types are unchanged. Streaming costs more copies and component crossings than capturing inside the provider, especially for huge output that Bash will discard. No throughput or RSS claim.

[Detach](../../fleet-plugin-tools/src/bash/background.rs) races **draining through termination**, not stream acquisition, against the delay. It keeps the wrapper's marker, log and PID file, checkpoint before detach, and separate bounded log collection. Why not `tee` or a host buffer? The path must be readable inside the workspace, even after detach. A pipeline can change exit status, child ownership and how long a descendant keeps pipes open. Logging from the start keeps the full prefix. This still costs disk and another exec. Detached logs are not capped or cleaned up by the tool.

Dropping the tool Store drops the reader. Just aborting a Tokio task was **not sufficient**: review reproduced a live direct child after interrupt returned because abort had not run yet. Here the stream owns a `JoinSet` and shares the pinned driver future with its task, behind a mutex. Either side can synchronously drop the provider Store between polls. The access bridge holds the access object (including Fleet's workspace locks) through stream drop. Releasing the local process resource requests a direct-child kill inline, not a wait for reaping. The tradeoff is synchronization on every driver poll, and drop can block behind an in-progress Wasm poll. The local cancellation regression checks for death without giving the Tokio driver a chance to run its abort. No contention or release-race stress test. Explicit interrupt uses the saved binding and original ID, not a PID or a fresh role lookup. The host's separate cancel remains a no-op; remote cancel can require a new call. Neither drop nor interrupt rolls back effects. The tool still forwards `is_retry`, re-emits a checkpointed detach when needed and renders `UnsafeToRetry` as interrupted. No changes to scheduling, retries, persistence or turn completion.

## Should `process` and `workspaces` unify?

No, not as one port or permission. [Process](../../fleet-wasm/wit/process.wit) is lower level: host paths and grants, environment inheritance/removal, a Store-local child, streamed stdin, separate pipes and explicit wait/kill, optional group ownership. Workspace is an already authorized environment and view with a command identity usable by a **different** instance after interruption. It need not have PIDs, duplex transport, process groups or host filesystem access. The host plugin can implement one using the other; a workspace grant must not imply a process grant. If another host consumer needs this exact one-shot pump, factor that implementation, not a shared child resource. A model-side fixed adapter could share event semantics, not implicit access to the acting agent's workspace. Live conversations with a still-running CLI need a different lifetime and protocol.

## Other providers and limits

Sandbox emits simulated bytes then exit. The [Sprites sketch](../../fleet-plugin-sprites/src/exec.rs) tries the prior probe's legacy-compatible alternative: one remote Python 3 helper multiplexes two FIFOs into tagged base64 lines on wrapper stdout, with keepalives and a checked final status. [Guest](../../fleet-plugin-sprites/src/sprites.rs) decodes incrementally, bounds records and checks HTTP trailers before returning the final result. No fallback launch. The private setup, cancellation helper and file operations still use their original captured reports; these aren't an alternate workspace exec API.

This is **only locally tested**. It adds a remote Linux/Python dependency, URL script size, polling, encoding CPU and roughly a third more wire bytes. Descendants keeping output open, mux death, lost cleanup and watchdog races need more work. As before, signal deaths can look like ordinary shell codes. The existing HTTP sender joins request upload and header acquisition before consuming the response. If the service streams both ways and a child writes before consuming a large input, this could stall. Don't infer real negotiation, flushing, request limits, auth recovery or cancellation reliability from the local wrapper tests. Prefer a proven binary framed transport over this shim if available. No live transport was exercised.

## Reproduce

Linux, Rust 1.98.1, Python 3 and ordinary Bash/coreutils. From the repository root with dependencies and the `wasm32-unknown-unknown` target installed:

```sh
export CARGO_NET_OFFLINE=true CARGO_PROFILE_DEV_DEBUG=0
cargo plugins --locked -p fleet-wasm-test-worker
export FLEET_TEST_WASM="$PWD/target/wasm32-unknown-unknown/release"
cargo test --locked -p fleet-wasm --lib --test process --test subagents
cargo test --locked -p fleet bash
cargo test --locked -p fleet-plugin-host -p fleet-plugin-tools -p fleet-plugin-sandbox \
    -p fleet-plugin-sprites -p fleet-kit -p fleet-workspaces
```

* [Host Wasm](../../fleet-wasm/tests/process.rs): the child prints `x` and waits for a file only created after the reader sees it. Pause the reader: the child cannot finish 4 MiB of binary stderr. Resume, check every byte, 256 KiB binary stdin echoed through EOF, and exit 7. A second child floods a stalled reader past its deadline; queued data precedes `timed-out`.
* [Tools + host Wasm](../../fleet-wasm/tests/subagents/bash.rs): 8 MiB omitted between a five-byte head and four-byte tail, merged stderr, exit 7, retry without repeating a side effect, timeout with prefix, delayed foreground collection, immediate detach with full retained log and exit 9, and interrupt of a confirmed running direct child. Uses real role resolution with test checkpoint and handle stores, not the Fleet scheduler.
* [Fleet sandbox](../../fleet/src/sandbox/tests.rs): the existing scripted-model tests cover background completion, timeout and cancellation through the scheduler with the rebuilt components.
* [Tools Wasm + fixture](../../fleet-wasm/tests/subagents.rs): partial bytes followed by bare EOF fail; retry re-emits a lost detach. Native tests include split UTF-8, odd/zero limits, local Sprites wrapper with binary channel markers, split records, nonzero exit and truncated final status.
