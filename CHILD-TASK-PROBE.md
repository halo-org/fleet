# Messaging a long-lived child (scratch, not a shipping API)

Base `9442ba6`. No core, kit, plugin or WIT changes. The store experiments use
real transactions. The Code Mode test uses the shipped JS component and a
native test tool, not a new public `message` tool. It fails after the first
send commits but before tool access saves the output, then retries the script.
Three nested executions leave exactly two follow-ups after the initial prompt.

## Keep the owner, not the execution

Use one **direct** async spawn call per child. The scope already lasts through
turn ends, retries and restarts. Neither a final tool output nor a detached
output followed by a final one can keep it open. A direct synchronous call
could instead detach with a ready acknowledgement after publication; the
prototype requires the call already be async. Nested tool access ignores
detach, rejects suspension and owns effects under the outermost driver. Don't
promise an independent lifetime for a spawn inside JS. Nested **send** works.

Keep the call unresolved, not a Wasm execution waiting forever. The prototype
uses `suspend_tool_call(..., u64::MAX)` to model the existing timed suspension
contract. This is a real deadline, not a proposed sentinel. Interruption still
runs. A plain parent turn interrupt can spare async calls; targeted cancellation,
inclusive interruption, ancestor closure and a committed tool result close
access. Reconciliation withdraws pending input, interrupts work and schedules
workspace release after settlement. Enqueue isn't consumption or a reply.

`explore/park-child-owner` (`c5b2625`) separately demonstrates store-only
parking without an alarm, including reopening and cancellation. Its test also
passed here. This isn't a supported tool event. A true cancellation-only park
needs a scheduling contract decision. Neither variant alone lets Fleet idle
out: `run_agent_scopes` keeps a mutation guard while any scope remains.
For timed suspension, `Fleet::run` also skips shutdown when `next_tool_call_wake`
returns any alarm. `run_deadlines` checks the clock at least every 60 seconds
with a pending deadline. Investigate
quiescent open scopes separately from those needing cleanup before changing
shutdown policy.

## Targeting

- Use a required declared task name. A handle locates a **call**, not one of
  its potentially many children. A normal bind can precede validation and
  creation. `spawn_task` instead commits the first binding, scoped create,
  initial queue and publication receipt together. The receipt key includes
  parent, owner call and handle, in a namespace ordinary create cannot write.
  This reuses the creation receipt rather than indexing every child or scanning
  history. No ready window with a missing child or reordered first prompt.
- `pending_task` checks only pending calls through the sender's response.
  Earlier unresolved calls survive compaction. On a miss use normal
  `PluginToolCalls::state` with declarations. Omitted means re-read after its
  revision, not unknown; don't wait for task completion to send. A pending
  one-shot is not published. The JS probe exercises the hit path only. Waiting
  for declarations, mapping tool errors and role validation remain host/tool work.
- `send_task` treats the resolved owner as a hint. It checks same parent,
  response cutoff, current binding, publication, open sender/ancestors and
  open owner/child scope at enqueue. Never rewrite the scope to the
  sender. Operation identity includes the outer sender and nested generations
  and keys. Replaying the same name/content consults the receipt before checking
  liveness, even after reuse. A retry can supply no hint for a previously
  committed delivery. Uncommitted attempts don't reserve a generation: if two
  calls in the *same visible context* successively bind a name, fresh resolution
  can change. Use a generation token if stronger pinning is required.
- Do not broaden ordinary `Agents::send`, grant arbitrary agent-ID writes,
  or let a task binding alone confer permission. Prefer a narrow host operation
  behind a messaging grant. Resolve in the host rather than requiring a plugin
  to receive full `tool_calls` (including interrupt). Code Mode only needed
  tool access and private checkpoints; the role can expose a hidden message tool.
  Existing descendant-history reads are separate. No new grants implemented here.

## Local observations and reproduction

Release, in-memory redb, means of 100 operations, three pending calls, no
compaction. At 0/100/1000 completed calls, full store state took 36/356/3221 µs,
pending lookup 24/24/25 µs and validated enqueue 107/123/131 µs. These aren't
end-to-end timings. Lookup still scales with pending calls.

A bigger cost is scope reconciliation, even with no running guests. Mean of
50 sweeps over idle children under one parent (µs):

| Unresolved owners | 1 | 32 | 128 | 512 |
| --- | ---: | ---: | ---: | ---: |
| Unsuspended control | 44 | 231 | 557 | 1838 |
| Suspended | 33 | 299 | 3345 | 50993 |

`open_scope` decodes the parent once **per child**, including the entire
`suspended_tool_calls` set. That's quadratic work for many parked siblings.
Removing alarms alone won't remove it. There is no per-child polling, but
`Worker::mutate_in` notifies the global scope listener even for unrelated
agent mutations. Notifications can coalesce. A sweep takes a write transaction
on the shared store worker. First try reusing parent reads within a sweep
(invalidate on writes), then consider more selective invalidation.

Linux RSS with 1/32/128 waiting executions of the real one-shot Wasm tool:
107976/111328/123464 KiB, then 115388 KiB after release. This holds one child and
its receipts fixed and varies concurrent attempts to isolate execution cost.
Roughly 122 KiB per additional attempt in this run, not a per-child guarantee.
A suspension ends execution; durable history, scope, workspace and alarm costs
remain. The restart test closes and reopens redb, not a process kill test.

```sh
cargo test --release -p fleet-store --features subagents,tool-calls --test tool_calls tasks:: -- --include-ignored --nocapture --test-threads=1
cargo test -p fleet-core --test runtime suspend
cargo build --release --target wasm32-unknown-unknown -p fleet-plugin-codemode -p fleet-plugin-agents -p fleet-plugin-tools
export FLEET_TEST_WASM=$PWD/target/wasm32-unknown-unknown/release
cargo test -p fleet plugin_tool_access::tests -- --include-ignored
cargo test -p fleet-wasm --test subagents live_owner_cost -- --ignored --nocapture
```
