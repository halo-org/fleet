# Yielding a generation without ending the turn

Scratch experiment on `9442ba6`. **Fleet can resume a committed segment of a cooperative provider.** This does not make the provider's private effects durable. Let the native agent decide what to do, how many private steps to take, where it can safely stop and when it has answered. Let Fleet decide which progress committed and when the next segment may start. This is steering *inside the native turn*, not injection into an arbitrary running inference.

The only new public primitive is `ModelResponseChunk::Yield(ModelResponse)`. It ends one `Models::generate` stream. It asks the runtime to append that response **without** a `TurnEnd`, even for text, provider tools, or async-only output. The next segment is a fresh `generate` call, not the tail of the same Rust stream. A provider can retain a live session as an optimization. A process, stream or borrowed handle isn't the recovery mechanism.

```text
client                Fleet                                  native provider
research ───────────► Input ── generate(history) ───────────► private search
                      preview ◄───────────────────────────── draft
steer: only b ──────► pending                                still searching
queue: later ───────► pending
                      ModelResponse ◄─────────────────────── Yield(hits, token A)
                      Input: only b
                      generate(A, [only b]) ───────────────► select b
                      ModelResponse ◄─────────────────────── Yield(progress, token B)
                      generate(B, []) ─────────────────────► finish
                      ModelResponse + Completed ◄─────────── ResponseEnd(answer)
                      park; Input: later                     next turn
```

## Why this fits the existing scheduler

- On main, `ResponseEnd` without a synchronous `ToolCall` completes the turn. A continuation is a prefix optimization, **not** a request for more work. Neither a preview nor `ModelOutput::Opaque` changes scheduling. EOF without a terminal is incomplete, not a checkpoint.
- [`generate_model_response`](fleet-core/src/runtime.rs) publishes previews as before. The new terminal selects `ends_turn = false` at the existing `append_model_response` call. The store atomically records output, usage, provenance, optional continuation and real Fleet calls against the expected event cursor. No new event, stored flag, migration, wake, loop, queue, timer or provider identity in core. Clients can render the committed segments together until `TurnEnd`. They must not infer completion from text or a preview. Report usage per segment, not running totals; `usage.context` is the current context size.
- Without a turn end the agent is unparked with unprocessed events. Normal reconciliation runs again, including on startup via `RuntimeStore::wakes`. An interrupt, stall, synchronous tool or compaction can intervene. `consume_messages(..., false)` moves pending steering into the log before generation. Ordinary queued client input waits for the turn end. The existing rule for messages consumed with their originating tool's result still applies.
- The cut is the store's consume check, **not** an atomic check-and-start. A later send waits for another boundary. A normal wake doesn't abort an in-flight stream. If a provider does not yield until its final answer, steering may become next-turn input. A live adapter must actually gate its next action until Fleet re-enters it with the delta. Dribbling out checkpoints from a process running ahead doesn't do that.

## Costs and compatibility

- There is no signal that a steer is pending. Every voluntary yield means another append, role/model/tool lookups, message checks and input reconstruction. Replaying the growing history each time can make total work quadratic. There is **no yield limit**: a no-progress loop can grow the log, spend money and starve queued input without ever triggering backoff. Require real progress at every boundary. Before exposing this to untrusted providers, decide how to enforce a turn budget and recover on exhaustion. Don't treat a repeated token alone as proof of no progress.
- [`ModelRequest`](fleet-core/src/model_request.rs) can offer a prefix token plus the suffix, or rebuild input. A yield can rely on history alone. A late detached result can force replay past a token. `InvalidContinuation` retries without tokens; `InvalidCompaction` rebuilds and recompacts. **Even a different model** selected mid-turn must handle a continuation with an empty suffix or a rebuilt conversation ending with one or more assistant responses. A provider that expects a final user message may need a lossy input adaptation or may retry or stall. A switch preserves the log, not necessarily private work.
- **Compaction is part of the resume contract.** The role can override the model threshold. Immediately after a yield, Fleet may call `compact(token, [])` before consuming steering. The committed replacement input then stands in for the whole prefix, including that token. The fake carries its checkpoint in a provenance-tagged compaction; the next call gets no token, just the compaction and steer. A generic summary might lose the checkpoint. There is no defer-compaction signal. Skipping compaction would be a separate scheduling decision.

## Recovery and ownership

The commit, not emitting `Yield`, is the boundary. Before it, a crash, conflicting append or lost attempt can repeat the whole segment. After it, Fleet has the response even if the caller never learned the outcome. After steering is consumed, the input events survive too. Normal optimistic conflicts reload state; other errors use the existing retry, recovery and stall policy. Don't acknowledge a Fleet operation based on a preview or use a draft as a receipt.

The fake encodes small immutable state in a provenance-tagged continuation. A real adapter needs an immutable snapshot or durable reference bound to the correct agent, history and compatible configuration. Save it **before** yielding. A losing append can leave an orphan. Re-entry can repeat or fork from the same prefix with different input. An adapter must validate the delta and isolate divergent attempts, not advance a shared mutable session twice. A missing session ID cannot recover hidden state. Credentials and authority don't belong in a token. Never replay side effects just to reconstruct a transcript.

**Interruption is a hard limit of this experiment.** `TurnEnd` and message mode are absent from `ModelInput`. After an interrupt a later request can carry the same token and a user delta indistinguishable from steering. Even a tokenless final response can leave an older continuation eligible. Treat a token as context, never an instruction to revive an operation. An independently running native job requiring explicit stop, fencing, or acknowledgement needs a separate ownership contract. Dropping the stream isn't remote cancellation. No exactly-once native effects, billing, crash-proof mutable CLI sessions or bounded steering latency are claimed.

## Tools and alternatives

| Approach | What it buys and where it stops |
| --- | --- |
| Ordinary `ResponseEnd` with real synchronous Fleet calls | Already a boundary. Commit the calls first, let Fleet prepare and execute them, and resume from the results. Waiting inside `generate` for an uncommitted call deadlocks. A fake no-op tool just to force a boundary pollutes roles, history, recovery and interrupts. |
| `Yield` | Also works with no calls or only background calls. Synchronous calls still block until result or detach. Async and detached work doesn't have to finish first. A `ProviderToolCall` reports private activity, never asks Fleet to execute it. Each segment costs a commit and reconciliation. |
| A delegated driving tool with kit `ToolAccess` | Useful for private nested work and keyed receipts. Not a top-level provider. A synchronous driver blocks normal steering consumption; an async one can outlive the turn. Nested calls aren't top-level history. |
| Request a yield on pending steering | Could avoid some blind checkpoints. A hint needs a delivery and lifetime contract, cannot force a safe pause, and still needs the same commit boundary. |
| Live duplex stream or dedicated turn driver | Can expose turn identity, control input, acknowledgement and explicit session lifetime. Needs a durable commit/replay protocol, stop behavior and ordering with tool results. Reading the pending queue directly or sending steering on a side channel alone bypasses the durable consumption boundary. |

[`ToolAccess`](fleet-kit/src/tool_access.rs) belongs to an unresolved driving **call**, not a generation. Its receipts survive retries and suspension, and resolution removes them. Interruption closes normal access; the host can inspect pending work for cleanup. The scope test uses the store directly as a probe, not a model grant. A `Models` adapter receives visible tool definitions, not this capability. Don't lend an unrelated call's scope, execute through `Tools` out of band or keep Rust borrows across streams. If a native callback asks for a Fleet action, prefer a real `ToolCall` with a durable correlation ID and resume only from committed history. For private effects outside Fleet, the provider must own recovery and interruption. Giving a model private nested Fleet tools would require deciding what durable owner authorizes them, keys retries and cleans up pending children on interrupt, switch or completion. This spike does not add that owner.

## Reproduce

```sh
cargo test --locked -p fleet-store --features tool-access --test generation_yield
```

[`generation_yield.rs`](fleet-store/tests/generation_yield.rs) runs `fleet_core::run` with a fake Rust provider, real `ClientStore` sends between preview and terminal, and the transactional store. It checks:

1. Child process exits without destructors during the next preview, after the first yield and consumed steer. Reopen the file without any pending message or in-memory session, select from the recovered hits using the steer, yield again, resume with empty input, finish once.
2. Two steers overtake a queued message. A transient failure picks up a third steer before retry; the queued message starts only after completion.
3. Threshold compaction replaces the token before steering. The fake explicitly preserves private progress in the replacement input.
4. A competing append wins after the first yield. The stale yield is discarded and rejection of the winning token rebuilds the committed transcript.
5. Interrupt drops the in-flight segment and records `Interrupted`. The next turn still sees the old prefix.
6. Yield with only an async Fleet call still resumes. Its access scope outlives turn completion and closes when the driving call resolves.

Rust only. No app or WIT changes. The exhaustive OpenAI plugin conversion rejects the unsupported Rust variant rather than translating it to completion. Its provider doesn't emit it. No agy, live service, UI or WASM execution tested. This is deterministic fault injection, not simulator partition coverage. For a next spike, compose a trusted native `Models` alongside the registry behind `TaskModels` in the binary. A plugin would instead need WIT, host conversions, stream termination handling and rebuilt plugins.

## What to verify next for agy

Earlier local scratch reports (not rerun here) describe two traps on 1.6.1. The first MCP call could hide the rest of the batch, and submitting another prompt could finish the original prompt RPC before the tool finished (`8e958dc`, `probes/agy/README.md`). Hooks could expose a pause, but when both gates failed an extra inference ran despite a successful exit (`5cbd326`, `probes/README.md`). Neither RPC completion nor silence proves quiescence.

Test whether the adapter can positively confirm a pause *before* further effects, ingest a delta at that point, and recover that same point in a fresh process. If not, this boundary alone cannot make it a durable top-level provider.
