# One delegated loop, no parent inference

Scratch on `origin/main` at `9442ba6`. Run `cargo test --locked -p fleet agentic::` (add `--offline` with dependencies cached). [Adapter and probes](../agentic.rs), [fixture](fixture.rs). Real `fleet_core::run`, Fleet `TaskModels`, `PluginToolAccess`, `PluginToolCalls`, scoped `Agents` and role/agent store. Mock models, native session and callback tools. No server, credentials, SDK, subprocess, WASM execution or network required. No new core, store or WIT behavior.

**Use one async driver plus a synchronous wait in the same response.** Only the wait needs to finish for core to admit steering. The original driver, its scope and its nested calls stay alive. The extra model calls are deterministic routing, not inference. This works with existing scoped access, at the cost of visible wait traffic and async interruption semantics.

## What happens

1. Select `native` as the role model. Its `Models::generate` emits `drive` (async) and `wait(driver ID)` (sync) in one `ResponseEnd`. Core commits both before execution. There is no `Completed` because of the sync call. A model stream that instead awaited its own uncommitted Fleet tool request would deadlock.
2. `drive` owns the session. The mock resolves a part and uses the resulting SKU for inventory. These are actual keyed `ToolAccess::call` invocations through two fixed role aliases. Only `drive` and `wait` are visible. Don't forward all of `list`: it includes hidden tools and the driver itself. Nested calls wait through detach, can't suspend and aren't scheduled or logged as separate top-level calls.
3. `wait` uses `ToolCalls::state` and `wait(revision, TaskWait::All([driver]))`. Return when that ID resolves or steering arrives, **not** on queue. This models the task wait tool by ID rather than by handle. No task plugin required. After the waiter result, normal reconciliation consumes steering. If the driver hasn't returned, the adapter emits just another sync waiter for that ID, not another driver.
4. The driver races its **pinned** work against `ToolCalls::state` changes. Counts include already consumed messages and carry no payload. On a gap, read `Agents::events` after the saved **event cursor**. The first cursor is the response creating this call, not the head at first execution. Take committed client inputs up to the replacement waiter, which marks a batch for this driver. If it isn't there yet, wait for a newer **revision** and recheck. Never act on an editable, withdrawable pending snapshot. Save mock session and applied cursor together with `CallState::checkpoint`.
5. When the driver result commits, the waiter finishes too. Find the result by the original call ID, not the last result (that's usually `wait`). Return assistant text. Core records `Completed` and only now admits queued input. This logs wrapper calls, wait results and both the driver result and final text. A client can project these; they aren't independent assistant answers.

Actual live trace, with the first nested lookup held until the checkpoint is read back:

```text
gasket → drive-1 + wait-1                 # client queues gasket, steers east
       → waited → east → wait-4           # same drive-1, east checkpointed
       → east 17 → waited → east 17 → Completed
gasket → drive-9 + wait-9
       → east 17, west 9 → waited → east 17, west 9 → Completed
```

The test gates specific operations. No sleep releases a tool; the timeout only fails deadlocks.

## Failure cuts and model switching

* Hold `stock`, apply `east`, then stop after `brief` and the next waiter commit but **before** checkpointing that batch. Abort the runtime, drop the store, reopen the database with new providers. Recover `brief` from committed history. The SKU checkpoint atomically forgot the `lookup` receipt via `ToolAccess::checkpoint`; the mock skips that step. Unfinished `stock` runs with `is_retry=true`.
* Stop again after the `stock` receipt commits but **before** outer output. Reopen again. Neither callback executes. The single driver returns `17` (east only, brief format). Its checkpoint is inaccessible after resolution. This tests runtime loss at durable boundaries, not power loss or rollback of external work. Stable logical keys matter. An effect before its receipt, or native input acceptance before Fleet checkpoint, can repeat. A real harness must support mid-loop delivery and either a restorable snapshot or reconciliation with durable operation IDs.
* Change the persisted role to `plain`, remove its tools and send `repeat` on the same agent. `plain` rejects the foreign continuation. Core rebuilds the conversation including the matched driver call/result, wait traffic, both steering inputs and assistant answer. Restore the original role and repeat again. The new native call uses the intervening plain answer, not just its old continuation. The fixture uses transcript offsets as mock tokens and position IDs, assumes untrimmed input and imports only the previous text for `repeat`. It doesn't translate opaque native state or model a real cache.

## Alternatives and gaps

* **Single synchronous call:** `reconcile_step` waits before `reconcile_conversation` can admit messages. `Suspended` releases execution but not the barrier; a steer and a fresh run leave the call suspended and the message pending. `agents.send` queues input and `agents.consumed` waits for one's own message, not client input. Async alone ends the turn; detach alone removes the barrier. The synchronous waiter is the difference.
* **Cooperative yield:** another test returns the SKU as structured output on a steering count. Core admits `east` and the adapter starts a new call with that handoff in the same turn. Simpler if the harness can stop there. It loses the old call's private checkpoint, receipts and owned resources. Don't put secrets in the handoff.
* **Trusted host:** an earlier local version also passed the live and restart probes with one synchronous driver and `RuntimeStore::consume_messages(..., false)` plus log replay. Not needed by this version. That operation is not a plugin capability. It checks the cursor and agent interrupt, not authority, tool-only interruption or exclusive ownership. Don't give tools raw store access.
* **Interrupt:** `interrupt_agent(..., false, ...)` interrupts the waiter, **not** the async driver. The test lets its blocked callback complete after `Interrupted`. Including async calls would also stop unrelated tasks. Don't change that policy implicitly. If strict foreground cancellation and a single wrapper call are mandatory, first consider scoped steering admission in the host/store transaction, guarded by an authorized, sole, unresolved, non-interrupted synchronous call. If only the scheduler may admit input, the narrow core semantic to explore is opt-in admission of steering while that call remains unresolved. Keep queue, ordinary tool behavior and turn completion unchanged. No core change is required for the tested live behavior.
* **Not production:** bounded script, one history page per read, no compaction, unrelated async results, public inner progress, native usage, real cancellation cleanup or mid-call role changes. An input racing final output may be logged without influencing that answer. A production router needs an acknowledged input boundary and to handle any unacknowledged tail instead of blindly finalizing. It must also handle withdrawn triggers, interrupt boundaries, orphaned drivers, stable unique IDs across rebuilds, pagination, access grants, failures and budget limits. The test fails fast outside its scripted cases.
