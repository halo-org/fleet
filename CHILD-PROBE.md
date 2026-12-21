# Child lifetimes in Code Mode (scratch, not a patch to land)

**Keep one unresolved owner.** Use hidden `agents:scoped_spawn` and `agents:message`
for local work. For independent long-lived children use a *direct* async `agents:spawn`
per child, and let other calls message explicitly published children. Keep the
oneshots private. No core change, new scheduler, independent nested tool calls or
persistent JS context needed. Text only here, not a replacement for the agents plugin.

## What actually ran

[Sandbox tests](fleet/src/sandbox/tests/child_probe.rs), scripted model, Wasm
plugins including QuickJS. Each successful path got `You said: one`, then `You said: two`
from **one child** (input → response → turn end twice). Sending again after closure
failed. Each persistent path had one pending async call with one child after the two
borrowers finished. `tasks:cancel` on the driver ended the child.

| Driver | How the caller learns the child ID | Idle between scripts | Parent events / model responses |
|---|---|---|---:|
| Ordinary `execute` | Nested result, local to the script | Already ended on return | 5 / 2 |
| Async `spawn` | Queued ready message from the call | Suspended | 22 / 8 |
| Detached `execute` + `sleep(60000)` | Queued ready message from JS | Still executing | 24 / 9 |
| `execute` + experimental `park` | Script return as detach output | Suspended | 21 / 8 |

Control: I also ran the two success scenarios on `9442ba6` with only the agents
plugin prototype and sandbox tests copied in. Scoped passed. The async child was
idle and its ID known, but the first borrowing script got `Child unavailable.`
That failure is expected on the unmodified store.

One run, not a latency or billing comparison. The local row packs both exchanges into
one request. Persistent rows use separate client turns to start, ask twice and cancel;
counts include cancellation but exclude the late send. The ready message adds a
parent turn. Driver checkpoint payload after the two asks: 0 bytes for spawn and
park, 236 in one sleeping run (varies with IDs). Not total storage: parked scripts
keep nested receipts, and agent operation receipts including text outlive the call.
Sleep retains the VM; repeating sleeps adds checkpoints and replays from the beginning.
The script budget shares 64 MiB by default with nested receipts. Suspensions retain a
wake record and prevent idle shutdown. `u64::MAX` is a probe deadline, not a new
forever contract. Open scopes keep resources and add work to reconciliation.

## Where the boundary is

```js
const child = await tools.scoped_spawn({role: 'helper'});
const ask = text => tools.message({child, text});
return [await ask('one'), await ask('two')];
```

* **Scoped** only needs the [agents plugin](fleet-plugin-agents/src/probe.rs).
  Tool access namespaces nested keys but shares the outermost owner. The returned
  decimal string avoids JS number loss. `execute`'s durable result or accepted
  interruption closes the scope, not a child response, parent turn end or lost attempt.
* **Direct** `spawn({role,task})` declares and binds the task before creation, creates
  idle, queues `{task,child}` to the caller and suspends. The task is for cancellation,
  not the address. `tasks.wait` waits for termination, not readiness. An already async
  call cannot advertise its ID via detach. Ready can be delayed behind queued input
  or stale by delivery. Don't assume same-response messaging works. If required,
  resolve a declared task in the caller's context, handle bind-before-create, and pin
  the exact child for retry. Reusable task names alone aren't durable identities.
* **Persistent from JS**: use a named outer `execute` with `park:true` and
  `return await tools.scoped_spawn({role:'helper', publish:true})`. On success,
  detach with that ID then suspend. No extra ready input or sleeping VM, but a new
  opt-in call mode, replay window between detach and suspend, and one cancellation
  unit for **all** children. No JS state survives. The background comparison uses
  the existing timer + `agent.send` (requires agents access on Code Mode) and is
  bounded by sleep. The other paths need no agents grant on Code Mode.
* **Negative control**: `await tools.spawn(...)` inside `execute` actually stalled
  `codemode:execute` after creating the child. [Tool access](fleet/src/plugin_tool_access.rs)
  ignores `is_async` and detach, waits for output, and rejects suspension with
  `Recovery::Never`. Binding names the outer call. Dropping a promise doesn't make
  an independent owner either. Hidden tools are still script-visible. Reject direct-only
  operations before effects or route nested spawn to the scoped form before shipping.

## The one authority change to decide

[Agents](fleet-kit/src/agent_access.rs) allows descendant history but only the creating
call can send to its child. Persistence needs more than keeping that call alive.
The scratch [store diff](fleet-store/src/agent_access.rs) deliberately tests a change
outside that contract: `scratch.parent_text` opts in to a single text block from
**any** agents-capable call of the same direct parent. This is not provider isolation
or a proposed wire format. Decide who may publish and send before making this an
explicit kit/host capability. Don't relax writes to all descendants or oneshots.

* In one write, check the sender and actual owner including ancestors and interruption,
  leave `SCOPES` untouched on send (previously rewritten!), and keep idempotency keys
  under the sender's own nested path. Replay a matching receipt even after closure;
  reject changed arguments. [Store tests](fleet-store/tests/agent_access.rs) reopen
  a suspended owner and again after cancellation before cleanup.
* Queue, then `wait_for_turn_end(child, message_id)`; use the response at that end,
  not the latest text or `agent.consumed`. Reject self-targets. An owner interrupt
  in the sandbox released both concurrent waiters: interrupted turn for consumed
  input, withdrawn input for the pending send. Cancelling a borrower doesn't undo
  a committed send. Don't turn storage failures into JS errors. Stalls and cross-agent
  dependencies can still block; concurrent JS results are delivered in call order.

## Reproduce

Use the repository Rust toolchain with `wasm32-unknown-unknown`, clang and llvm-ar.
Fetch dependencies first; the sandbox builds local plugins offline. Unset `FLEET_TEST_WASM`.

```sh
cargo fetch --locked
export CC_wasm32_unknown_unknown=clang AR_wasm32_unknown_unknown=llvm-ar
cargo test -p fleet child_probe -- --nocapture
cargo test -p fleet-store --features subagents --test agent_access
```

The nested suspension probe intentionally logs a runtime error and interrupts the
stalled driver. No hosted model, external workspace or production load test.
