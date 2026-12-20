# Native callbacks behind `Models` (scratch)

**Keep Fleet's scheduler. Treat a blocked native process as a disposable cache of the conversation, not the owner of a Fleet turn.** Yield a whole batch of calls in one `ResponseEnd`. Don't answer even an async-only callback until Fleet asks for another generation. Never have a tool-completion listener drive the child. If the new input can't be represented by the waiting callbacks, start a fresh child with history instead.

This extends `scratch/harness-yield-resume` without changing core, kit, WIT, the server or the parent Cargo workspace. It replaces the serial replay tape with transcript import. It's viable for a **cooperative** harness, not proof that a particular CLI has these capabilities.

Run on Unix with the repository's Rust toolchain and Python 3:

```sh
cd experiments/harness
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
cargo fmt --check
```

This nested workspace resolves its own lockfile and uses default Clippy lints, not the parent's extra lint groups. Run the checks here, not at the repository root.

[Scheduling tests](tests/scheduling/mod.rs) use `fleet_core::run`, the simulator store (random faults and delays off), scripted `Tools` streams and real local subprocesses. They check the persisted events, relay traffic, supervisor trace of flushed callback writes and the child's answers. Explicit tool suspensions, clock advances and barriers put races on specific sides of an append. [Loop tests](tests/loop.rs) also exercise the provider directly. No external models, credentials, services or paid calls.

## Where the loop lives

```text
Fleet runtime     Models adapter          private workspace           fake harness
                  WorkspaceAccess::exec   relay -> supervisor        child process
   generate  ------ start(history, system, tools) ------------------> bootstrap
                                          <------------------------- initialize/list
                                          -------------------------> visible tools
                                          <------------------------- batch: #3 async, #4 sync
   persist   <----- ResponseEnd([A, B], token)                        both blocked
   run tools; commit B's result
   generate  ------ resume(token, result B) ------------------------> #4 result, #3 pending
                                          <------------------------- next batch or final
   persist   <----- ResponseEnd(Text) + core appends Completed
   commit A's result
   generate  ------ old token + assistant text + result A
             <----- InvalidContinuation
   generate  ------ start(history including A's result) ------------> new child, no RPC replay
```

* [The adapter](src/lib.rs) maps only offered names back through `ToolNames` to exact `ToolKey`s and takes `is_async` from Fleet's catalog, never the child. Only the runtime executes tools, after committing their calls. Error outputs, text and structured content travel back as results. Transport failures are not tool answers.
* `WorkspaceAccess::exec` writes stdin once and waits for exit. Keeping that command open is not a bidirectional channel. Instead each generation opens the binding and runs a **new** short-lived relay command. A preinstalled supervisor (`host.py serve`) on the workspace side owns the pipes across commands. There is no inbound connection to Fleet. `tests/workspace` supplies a local stand-in with a private temp directory and Unix socket, not an actual remote deployment. Command IDs identify relay executions, not logical resumes; retrying the same workspace command is not assumed safe.
* [The child](fake.py) chooses requests and follow-ups. Bootstrap, **complete batch** and final are private frames around MCP-shaped JSON-RPC. There is no timer to guess which parallel calls belong together. If a CLI only emits unrelated RPCs, require a serial mode or a real batch boundary. Yielding the first async RPC could otherwise end a turn that also contains sync work. This is not a production MCP transport.

## What counts as an exact continuation?

[The supervisor](host.py) mints a random single-use batch token and separate Fleet call IDs mapped to child RPC IDs. Check provider/model provenance, token, live process, agent binding, system prompt, role extensions digest and full visible catalog (including async flags). The only supported model config is empty. Validate the **whole** nonempty delta before writing any callback. Reject duplicate, unknown or missing required IDs. Order replies by events, not request position.

| Fleet input | Decision |
| --- | --- |
| Async only | Fleet commits `Completed` with the calls and can park or consume another message immediately. No eager ACK. If a later `generate` carries exactly all results, answer the RPCs then. The first of two results alone forces import rather than delaying Fleet or releasing a partial batch. |
| Sync or mixed | Wait for Fleet to generate. Each sync call must have a result or detach. Return actual async results if present. Only for missing async siblings send a clearly tagged `pending` with its ID. This is a native notification, **not** a stored result or proof that execution started. |
| Detach | The initial sync call kept the turn open. Its detach output can satisfy the callback now. Its eventual result is separate history. Detach and final together for one ID cannot fit one RPC and force import. |
| New user or assistant input, unrelated late output, foreign/expired token, changed context | `InvalidContinuation`. Core rebuilds; the full-history start kills the previous child and imports the transcript without asking for historical tools again. No second answer to an acknowledged RPC. If no start follows, the blocked child ages out. |

The imported transcript keeps grouped calls, aliases, IDs, arguments, original async flags, detaches, results, text and sender IDs in order. The fake reconstructs pending calls and can continue from a result, even a foreign one. This assumes the target harness can import an open transcript. If it cannot, a lossy projection or narrower tool support is needed. A fresh session loses private reasoning and cache state and can repeat work by choice. Import never edits Fleet history.

## Surprises in the runtime

* **One wake isn't a batch.** In `same_wake_is_not_the_same_as_having_both_results_committed`, two suspended async calls wake together. The runtime generates after the first result, then again after the second: two imports, zero RPC answers, **three** `Completed` events including the original yield. With both results already committed before driving, the same pair resumes live in one generation, even in reverse order. Expect more model work if results arrive separately. Don't coalesce them by waiting inside `generate`.
* **Pending is a compromise.** The mixed path sends an RPC success with pending text and metadata to unblock the harness, not a successful Fleet tool output. The live child has seen a message a fresh child won't see. Import reconstructs outstanding calls from the transcript instead. If the harness cannot distinguish pending from success, use import even for mixed batches.
* **Finished isn't committed.** When the async sibling returns locally while `generate` is paused, this runtime buffers the output. The response and `Completed` commit first, then the result drives another generation. When another writer **commits** the result first, the stale response loses the append conflict. In the latter test the child has already received `pending` and requested a follow-up. Fleet never runs it. The changed delta cannot hit the old cache and the new child sees the winning result.
* **A callback can span turns.** A tool interrupt becomes a result and can resume the child. An agent interrupt including async settles results and parks without resuming. Exclude async from a mixed interrupt and a surviving call can later trigger a perfectly matching delta containing both the interrupted sync result and the survivor. `Models` cannot see `TurnEnd::Interrupted` (or `Completed`). Exact means exact **model input**, not uninterrupted session ownership. Don't infer an interrupt from `is_error`.
* **Steer isn't cancel.** Steer while sync is outstanding joins the open turn after sync clears; queue waits for park, not for async completion. A steer during an already running generation can land after its final answer. A tool-origin queue message can be consumed just before its result. Modes aren't in `ModelInput`. Don't inject messages into the child out of band.
* **The newest token isn't guaranteed.** Core can find an older token past a text answer, or skip a newer token that would hide a detach needed for a late result. Neither authorizes routing by process identity alone. A role edit can also make a matching call ID unsafe. Changes invisible in `ModelContext` (e.g. underlying tool implementation) aren't detectable here.
* **Drop isn't rollback.** Interrupting after remote progress can discard the next uncommitted call but not the preceding pipe write. Restarting on a new partition after a lost reply reuses the last identical resume response and its call IDs if the supervisor survived. A lost host imports committed history and generates the next call afresh. Both tests run each committed lookup once. No durable start key, ownership fencing, transactional multi-write or exactly-once inference guarantee follows from that cache.

## Compared with a dedicated harness port

| Concern | Existing `Models` | Dedicated turn/session port |
| --- | --- | --- |
| Scheduling and log | Reuse reconciliation, tool preparation, interruption, storage conflicts, turn end and provider fallback. Every batch needs a response commit. Only another generation can advance the child. | Could keep a live duplex session, but would still need to commit requests before effects and route results through the same scheduler. A direct callback into `Tools::execute` would bypass that contract. |
| Lifecycle | No explicit run lease, attach, cancel acknowledgement or reason for a dropped stream. A continuation normally stands for a prefix, not a mutable blocked process. | Could identify a run and committed step, fence old owners, reattach, acknowledge results and explicitly stop a session. Needs matching store/recovery semantics; a new trait by itself buys none of those guarantees. |
| Interaction | Can use a live batch or import history at `generate` boundaries. No unsolicited events or active delivery of steering, approvals or late results. | Could support those interactions, but requires explicit ordering and interrupt semantics. |

**Limits.** Text and tool transcript only. No attachments, opaque reasoning/provider tools, native compaction or accounting. Usage is zero. The 64 KiB limits, two batches of up to two calls, 2 s step, 5 s relay and 30 s idle reap are fixture limits. A healthy slow tool can force import. Any user input, including steer and tool-origin messages, can reset the batch budget within a turn. This isn't spend control.

**Before trying a real harness:** verify it can block without timing out or advancing on its own, delimit a batch, import open history and confine all effects to committed Fleet calls. Otherwise prefer discarding sessions at yield over guessing. The child here is trusted and shares a directory and uid with the supervisor. Tokens correlate requests. They don't authorize them. A real host needs protected transport, isolation and explicit lifecycle management. A requirement to stop the native process on every interrupt, even while parked, cannot be met by `Models` alone.
