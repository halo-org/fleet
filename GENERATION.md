# Scratch: a generation that can checkpoint and listen

Based on `9442ba6`. Run `cargo test -p fleet-store --features queries --test generation`.
These are local tests of `fleet_core::run` with a native mock as the top-level `Models`,
not a tool, child agent, CLI adapter or service. No plugin or product wiring.

## One exchange

Suppose a provider runs a whole turn and can pause at a **replayable prefix**.
It can keep its request, process, or internal tool loop alive across that pause.
The runtime lends it `Generation<'_>` for one call to `generate_scoped`:

```rust
// At a safe boundary. The token covers the prefix, not the steering returned here.
let messages = generation.checkpoint(Some(segment)).await;
// Apply these in order before producing more output.
// While idle, race provider activity with generation.changed(). At a clean
// boundary with no new output, generation.checkpoint(None).await drains steering.
```

`changed` is a coalescing hint from the existing reconcile wake, not a read, reservation
or promise that a message is pending. It can also mean queued input or tool activity.
Only the checkpoint mutates state. Don't race the checkpoint itself against other work.
Providers choose when they can actually accept input. No forced injection into partial
blocks. A steer arriving after the last drain can still start another turn.

The runtime drives the stream and a backpressured request/reply channel together. It
keeps the agent ID, event cursor and store authority. The only new store operation checks
the expected cursor and active scope, appends an optional `ModelResponse` without a turn
end, then consumes **only steering**, all in one transaction. It returns the exact
messages and resulting cursor. This gives one kit revision, not one event cursor.
The provider only gets the messages after commit. An advance resets preview sequence
numbers and moves the precondition for subsequent checkpoints and the final response.
Only `ResponseEnd` hands control back for the usual Fleet tools and completion decision.
Checkpoints may contain finished provider tools, not Fleet calls.

Example history for two invocations, with a queued message arriving before the steer:

```
Input 1 -> ModelResponse(prefix) -> Input 3 -> ModelResponse(answer) -> Completed
Input 2 -> ModelResponse(next) -> Completed
```

## What remains true on failure

- No new event or storage format. Output and usage are deltas. Context size is the
  latest size. No turn end means work remains after restart. A compatible continuation
  gets just the suffix (possibly empty). Invalid continuations can rebuild from ordinary
  assistant and user history, including the provider call and provenance. A replacement
  provider may omit incompatible details. This does not recover hidden execution state.
- Keep the generation cursor separate from reconciliation's tool scan. Never retry a
  changed generation from the old `ModelRequest`. On retry reload the log, role and model.
  Stalling uses the advanced cursor and original stall token. Existing request recovery
  applies to the fresh request, not stale input. A live stream does not automatically
  compact at each checkpoint, reload configuration or incorporate async tool results.
- A lost store reply is not a rollback. Retrying the same checkpoint at the old cursor
  conflicts if anything was appended. On conflict abandon the stream and reconcile;
  never adopt a head that may include somebody else's work. No-op drains may repeat.
  In this store even an empty drain commits a revision and notifies listeners. Wait for
  a hint rather than polling.
- Agent interrupt and release still drop the in-flight stream. An interrupt intent
  fences the new operation even before settlement changes the cursor. A transaction
  committed first stays in history. Normal interrupt settlement and the existing final
  append race are unchanged. Interrupting one tool is not a turn interrupt.

## Why not just use the existing APIs?

- Preview chunks (even `OutputEnd`) are transient, can be invalidated and have no
  continuation or commit acknowledgement. `ResponseEnd` without a synchronous Fleet
  call normally completes the turn. A fake tool would acquire real scheduling,
  interruption, replay and result obligations. Kit `CallState` belongs to an unresolved
  driving tool, not the top-level model.
- Reading `Queries::messages` doesn't consume anything. Contents and order can change,
  or the message can be withdrawn. `append_model_response(false)` and
  `consume_messages(false)` can make **separate** durable boundaries, but return `()`
  and `bool`. Neither yields the new frontier and exact batch. The former doesn't even
  fence an interrupt intent. Re-reading the latest cursor is unsafe under overlapping
  consumers. A store-side atomic exchange avoids guessing what this call committed.
- A simpler alternative is to return a nonterminal response and re-enter `generate`
  with the continuation. Prefer that if the provider can cheaply suspend and resume.
  It naturally runs scheduling, recovery and compaction at each boundary. It still
  needs a nonterminal signal and cannot by itself wake a quiet live provider for input.

## Limits before adoption

This is a feasibility branch, not a proposed stable API. `generate_scoped` defaults to
`generate` to isolate this trial. Requiring a second method is awkward; the extra
channel allocation also affects ordinary requests. The store method is mandatory.
The Fleet product's `TaskModels` wrapper does not forward this access or transform
live tool-originated messages. WIT `models.generate` and the WASM bridge still stream
one way until one `response-end`. A future bridge would need a per-generation host
capability, sequencing with preview delivery, and revocation on drop. No generic
agent or store access is needed.

A continuation here must represent a reusable **conversation prefix**, not permission
to resume an external job. `ModelRequest` skips turn ends, so the token may also be
present after interruption. It may disappear through compaction, rejection or switching.
It is not private call state. The log protects Fleet history, not exactly-once external
effects: a process may outlive a drop, two consumers may begin work, or an accepted
steer may be replayed after a crash. Live messages have IDs; rebuilt `ModelInput::User`
doesn't. A real adapter needs its own reattachment, deduplication and cancellation
contract. If it needs durable stop/cleanup like `Tools::interrupt`, design that separately.

Each segment counts as a model response in usage and appears as a separate assistant
message. Don't checkpoint tokens, partial provider tools or cumulative usage. If the
provider has only private mutable job state or can't produce replayable segments,
this experiment does not solve that problem. Validate those properties before adding
core surface area.
