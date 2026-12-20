# A harness behind `Models` (scratch)

Can an external agent own the model loop while Fleet still owns its tools? **Yes for a cooperative, serial loop.** The useful boundary is the harness waiting for a tool answer, not an individual model inference. There are no changes to core, kit, WIT, the server or the parent Cargo workspace.

Run on Unix with the repository's Rust toolchain and Python 3:

```sh
cd experiments/harness
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
cargo fmt --check
```

This nested workspace resolves its own lockfile and uses default Clippy lints, not the parent's extra lint groups. Run the checks here, not at the repository root.

The tests use `fleet_core::run`, the simulator store with faults and suspensions disabled, a deterministic Fleet tool and real local subprocesses. No external model, service, credentials, network transport or Claude installation. This tests a protocol shape, **not** compatibility with Claude Code or a production MCP transport.

## Where the loop lives

```text
Fleet runtime     Models adapter          private workspace           fake harness
                  WorkspaceAccess::exec   relay -> supervisor        child process
   generate  ------ start(history, system, tools) ------------------> bootstrap
                                          <------------------------- initialize/list
                                          -------------------------> visible tools
                                          <------------------------- tools/call #3
   persist   <----- ResponseEnd(ToolCall, continuation)               blocked
   run tool
   persist result
   generate  ------ resume(continuation, ToolResult) ---------------> RPC answer #3
                                          <------------------------- next call or final
   persist   <----- ResponseEnd(ToolCall or Text)
```

* `src/lib.rs` is an agent-bound `Models` implementation. It projects the visible synchronous catalog using Fleet's `ToolNames`, maps only offered names back to exact `ToolKey`s and returns a single `ResponseEnd` per yield. Fleet runs the role's tool through `Tools`, not through a second executor inside the adapter. Error outputs, text and structured content travel back as results. Transport failures are not tool answers.
* `WorkspaceAccess::exec` writes stdin once and waits for exit. Keeping that command open is not a bidirectional channel. Instead each generation opens the binding and runs a **new** short-lived relay command. A preinstalled supervisor (`host.py serve`) on the workspace side owns the pipes across commands. There is no inbound connection to Fleet. `tests/workspace` supplies a local stand-in with a private temp directory and Unix socket, not an actual remote deployment. Command IDs identify relay executions, not logical resumes; retrying the same workspace command is not assumed safe.
* `fake.py` decides when to finish, which tool to request and whether to call again based on the result. The supervisor answers a small MCP-shaped JSON-RPC subset over the child's pipes; bootstrap and final are private frames. This inverts normal server launch for the test. A real CLI could instead launch a stdio MCP shim connected to the supervisor, with separate CLI input/output. The existing Fleet MCP plugin consumes external tools, not the reverse. A real integration would need verified CLI lifecycle, noninteractive permissions, native tool restrictions, authentication and sandboxing. Never install this trusted supervisor in a checkout writable by untrusted programs.

## Failure experiment

The supervisor mints the pending call's random Fleet ID, which doubles as the opaque continuation. It is a correlation handle, not authorization. Keeping the ID at the supervisor makes it stable across a lost resume response. In this fixture the child shares the supervisor's uid and directory. It is trusted: a malicious child could replace the relay or socket, forge IDs or bypass supervisor-side replay checks, deadlines and budgets. The adapter independently checks offered names, not supervisor authenticity. A real deployment needs a protected control channel and isolation from the child. RPC request IDs are private to the child. Resume requires matching provenance and exactly that call's result, the same agent binding, system prompt and tool catalog. A final answer has no token. Core may still find an older token on the next turn; a non-result delta declines it with `InvalidContinuation` so core supplies history.

The restart test drops the runtime **after** the supervisor has answered the first RPC and received a second call, but **before** Fleet commits that second call. It takes a new partition on the same store and constructs a new adapter:

| State remaining | Observed outcome |
| --- | --- |
| Live supervisor | An identical resume gets the last cached reply, including the same second call ID. No second write to the child's stdin. |
| New supervisor, no session | `InvalidContinuation` triggers core's normal history rebuild. A new fake starts from the prior transcript through the user prompt. For each trailing local call/result pair it must request the same tool key and arguments in order. The supervisor answers from the log instead of yielding that call. Only the uncommitted next call gets a fresh ID. |
| Replayed request differs | Stop before returning an unrelated result or yielding a replacement call. Changing the system prompt exercises this case. The adapter reports `Other` with `Recovery::Never` (stall until intervention), not a completed turn. |

Both restart paths preserve the event prefix and run the two Fleet tools once apiece. This is **not exactly-once generation**. There is no durable start key, fencing of competing workers, rollback of external side effects or general model determinism. The cache covers only the last resume. A real harness may need a durable checkpoint or a way to import a transcript without repeating model work. Repeating private actions during replay would be unsafe. A native session ID alone does not establish which pending RPCs survived.

Other tests exercise the tool error path and a subsequent turn, toolkit mapping, foreign provenance, allowlisting at both boundaries, oversized frames, replies and requests (64 KiB), broken pipes, a hung step (2 s), and a two-call ceiling. Exceeding the ceiling stalls without inventing a turn end. Three boundaries matter:

* **Loop, not turn.** Even a fresh host counts replayed calls. But a steer after a result starts a new loop with the earlier calls in its seed transcript instead of the replay suffix. The steering test runs **three** lookups in one Fleet turn under the two-call limit. `ModelInput::User` carries neither queue mode nor turn boundaries. This is not a spend control.
* **Only adjacent pairs.** Switching to this provider on a foreign tool result, or inserting a tool-origin message between a local call and its result, leaves a transcript the fake cannot bootstrap. This stalls rather than sending the wrong answer to a blocked RPC. A real provider could support transcript import ending in a result, or a lossy summary. Earlier turns remain stored either way.
* **Waiting for Fleet counts as idle.** A relay gets 5 s. The supervisor reaps the child after 30 s without connections, so even a healthy slow tool can force replay and possible divergence. Dropping a generation does not signal an interrupt to the child.

## Compared with a dedicated harness port

| Concern | Existing `Models` | Dedicated turn/session port |
| --- | --- | --- |
| Scheduling and log | Reuse reconciliation, tool preparation, interruption, storage conflicts, turn end and provider fallback. Every yield costs a response commit, tool result commit and another generation. | Could keep a live duplex session, but would still need to commit requests before effects and route results through the same scheduler. A direct callback into `Tools::execute` would bypass that contract. |
| Lifecycle | No explicit run lease, attach, cancel acknowledgement or reason for a dropped stream. A continuation normally stands for a prefix, not a mutable blocked process. | Could identify a run and committed step, fence old owners, reattach, acknowledge results and explicitly stop a session. Needs matching store/recovery semantics; a new trait by itself buys none of those guarantees. |
| Interaction | One synchronous call at a time. Steering restarts the loop and its budget. No parallel RPCs, detached results, unsolicited events or live progress in this adapter. | Could deliver steering and late results and distinguish progress, waiting, approval and finish while a turn remains open. Requires explicit ordering and interrupt semantics. |
| History and accounting | Text and tool transcript only. No attachments, opaque reasoning/provider tools, native compaction or token accounting. Zero usage and a disabled default threshold are fake metadata. Foreign continuations are rejected; only this fake's adjacent call/result suffix can be replayed. | Could expose harness checkpoints, per-step usage and transcript import explicitly, but still cannot translate opaque private state or force deterministic replay. |

**Recommendation:** keep a cooperative harness as a provider plus a process host outside core. First validate whether a real harness can isolate all effects behind Fleet tools and recover a blocked request. If Fleet needs durable ownership of an independently running turn, explicit cancellation or bidirectional input during generation, design a dedicated port around those semantics, not around a particular CLI or MCP wire format.
