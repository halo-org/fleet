# Spawn-time handlers: scratch experiment for Josh

Run with Python 3.11+ (stdlib only, assertions on) from repo root:

```sh
python3 scratch/handlers/swarm.py
python3 scratch/handlers/replay.py
```

Not a Fleet change or benchmark. Each worker requests one delegated tool before it can reply. The parent joins all replies (think `message_agent`, not `wait` on a spawn task, which waits for termination). A factory captures each worker's offset at spawn. Each level awaits another worker; the leaf awaits I/O. No other messages, timers or escapes. Stuck means the FIFO scheduler drained with an unresolved join, not a timeout. `peak` counts admitted invocations including suspended ones, not memory or running threads.

- Parent inbox waits behind the join. Pumping callbacks but putting leaf I/O delivery behind the first worker response also sticks. A separate lane works but loses updates in an intentionally racy shared read/await/write. This isn't inevitable: serialize mutations, not whole invocations.
- Independent hosts holding eight permits stall even on one chain with nine frames. Release execution capacity on await and reacquire on resume. Separately bound outstanding work: rejecting overflow settles callers but all nested requests can fail at saturation. A root window of 42 fits 3 frames each under 128 for this known depth, not arbitrary fanout.
- Explicit single-target wait rings need rejection even with free capacity. The check assumes one live edge per worker, not arbitrary JS, locks, multiple simultaneous waits or wait-any. Seeds vary submission order, not every interleaving.
- `replay.py` installs two durable add handlers (version + capture), kills subprocesses after admission, independent sink commit and receipt commit, then retries the same call. Stable nested keys only prevent duplicate effects if honored at the sink. The cancellation cuts model close winning vs completion winning, not external termination. Parent callback positions conflict on reordered delivery; independent invocation keys don't recover shared heap order either.

## Fleet fit at 79fa656

`fleet-core/src/runtime.rs::reconcile_step` gates conversation progress on synchronous calls. `fleet-plugin-codemode/src/script.rs` uses `FuturesOrdered` with a 64-call window. Its README describes restart from the beginning and no surviving context. The pump modes are hypothetical, not existing callback support. `fleet-plugin-tasks/README.md` excludes cross-agent cycles. `fleet-store/src/agent_access/tasks.rs::spawn_task` publishes scope and request receipt transactionally. `fleet/README.md` (Subagents, Tool access) distinguishes sender cancellation from scope closure and describes nested receipt lifetime. `fleet-core/src/ports.rs::Tools` allows earlier attempts to still be running.

Prefer hosted, immutable definitions with explicit captures and narrow capabilities, not ambient parent authority. Pin definition, schema and capture identity in spawn replay checks. Scope visibility to the child; drive execution and nested keys from the invoking child call, not the parent's result queue or mutable task name. Fence admission and late completion on scope close. Start without synchronous back-edges to waiting agents. A future JS snapshot could instantiate isolated handlers, not replace durable receipts, effect reconciliation or scheduler capacity. A true shared live closure would need a separately specified reentrant lane and replay of callback ordering.

No real VM, store integration, simultaneous attempt arbitration, subtree cleanup, fairness guarantees or preemption tests. SQLite is a toy journal, not Fleet storage. No measurements of production throughput or latency.
