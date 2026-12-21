## Follow-up: detach at readiness, suspend without a timer

This scratch variant replaces step 1 of the original notes below. A foreground
spawn detaches with its child's ID then emits `Suspended(None)`. The parent
immediately issues two messages without an extra ready turn. After each restart
point the core runtime finishes both replies, returns idle without running spawn
again, then runs again on targeted cancellation, committing an empty result.
The store has no wake deadline. This uses a scripted native tool, not WASM.

Only the test target below is wired. The changed prototype signatures aren't
propagated through other crates, tests, or WIT. The product's run_agent_scopes
also keeps a mutation guard for every live scope even when core is idle; letting
the binary idle out requires a separate policy change there. Do not merge.

# Scratch: many senders, one child owner

```sh
cargo test -p fleet-store --features subagents --test agent_access inbox::
```

`inbox.rs` runs `fleet_core::run` with a scripted model and native tools against a real
file-backed store. The other tests force particular interleavings at the store ports.
This branch is a scratch experiment. Do not merge. It changes the store's send policy
without defining a production permission schema or updating plugins or WIT.

## Protocol

1. An async spawn call creates one child with a stable key. It sends its own agent a
   keyed ready message with the child ID, then stays pending. Its **durable unresolved
   call**, not the future, keeps the child alive. Use the ID after readiness; the test
   doesn't attempt spawn and first contact in the same model response. A reusable task
   name is useful for cancellation but isn't itself a durable destination.
2. Two foreground message calls in one response each run `send("request", child, …)`.
   Keys already include the parent, driving call and nested invocation path. Allow
   another live call of the same parent to enqueue to an opted-in child of a live async
   owner. Check both calls and the child's scope record in the write transaction. Only
   creation writes ownership. Unmarked children stay private to their creator. Requiring
   an async owner limits sharing to calls that let the parent continue; this includes
   calls after detach. It's a policy choice, not a queue requirement.
3. Each tool waits by `(child, message ID)`. For `Completed`, read **one event backward**
   from the exclusive turn-end cursor, like the oneshot plugin. Don't scan back for
   nonempty text through earlier turns. `Interrupted` is an answer to that wait too.
4. Stop the runtime in two separate runs: with one request consumed and one queued,
   or after both replies but before either message tool commits its result. Reopen and
   rerun. The same calls retry, recover the original receipts and answers,
   and the parent finishes its turn. The child has two inputs and two turn ends. Only
   cancelling spawn and reconciling ends it. No second queue or response table.

## What the boundaries buy

- **Next response after enqueue** gave `news!` from a background call. **Latest response**
  gave `two!`. Neither was the answer to `one`. The child tool's own queued note was
  consumed with its result even though client requests were waiting. In contrast,
  `messages::consume` records the input cursor atomically; `Queries::wait_for_turn_end`
  looks up the first turn end following that input. Reverse-order late reads work.
- **Queue, not steer.** Core admits a single ordinary queued request when parked. The
  store orders these client-origin messages by enqueue, not model declaration order.
  Steering can batch. Async results or other input can join an active turn. This
  correlates turns, not exclusive attention, model intent or exactly-once side effects.
- **Alternatives not implemented.** A single orchestration call can already do all sends itself, but
  independently retried callers would need durable handoff and correlation. An in-memory
  channel loses that on restart. Impersonating spawn loses the sender's cancellation
  check and key namespace. Simply relaxing the old permission check also rewrites
  `SCOPES` on every send, handing lifetime to the last sender.
- **Retry the same operation.** The worker can commit after the future is dropped.
  Matching receipts replay even after closure; changed arguments conflict. Cancelling
  a sender stops waiting, not accepted work. Retraction would need separate semantics.
- **Stopping spawn is not a synchronous drain.** Its accepted interrupt fences new sends,
  but an admitted request can be consumed before `reconcile_agent_scopes` runs. The test
  forces that race. Reconciliation withdraws still-pending messages (`MessageNotFound`)
  and requests interruption of active work (`Interrupted` after settlement in the test).
  A response that wins the race can still complete. Keep running scope reconciliation
  on startup and changes.
- **Stalls (from code inspection).** Waiting alone doesn't recover a stalled child.
  `apply_agent_request` clears stalls on child sends. Granting send access also lets
  sibling calls restart stalled work. This is different from sending to oneself.

For production, decide who may send. `scratch.inbox: true` grants every agent-capable
call of the same parent access; it is deliberately broad and not a WIT contract. A ready
notice can also outlive cancellation, so recheck at send. Distinguish a withdrawn known
request and a closed destination from a transient store failure in the message tool;
blindly copying the oneshot plugin's service-error retry for these can wait forever.
The runtime test uses text-only successful replies and targeted cancellation, not a
WASM provider, process kill or external side effects.
