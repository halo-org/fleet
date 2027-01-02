# Talking to a running script

Exploration against `79fa656`. No new Fleet functionality. Run from the repo root:

```sh
node --test scratch/script-exchanges/compare.test.mjs
bash scratch/script-exchanges/store.sh
```

- Node (tested on 26): 10 tests. [Host](host.mjs), [browser](browser.mjs), [comparisons](compare.test.mjs). One in-memory agent, ordinary JS closures in place of snapshots, JSON calls in place of model inference, simulated tab history, no network. Uses the actual Code Mode prelude for `agent.send` with a queue stub. No WASM or scheduler. These are behavioral probes, not throughput measurements.
- Rust: 61 passed, one existing scale test ignored. [Child](child.rs) and [SQL](sql.rs) run on **real Fleet Store** with deterministic model outputs, plus the existing agent-access, tool-call and tool-access suites. The runner adds the two probes to the private fixtures in a temporary archive of HEAD and runs Clippy. No product checkout edits.

## Smallest useful delta

For a fixed browser provider with its own sessions, **none**. Use a normal role tool. For language delegation, use `message_agent`. The missing case is a new caller addressing an **already running arbitrary script** with private state.

Try one opt-in task inbox. Submit a JSON value to a visible, published owner. For a request, the submitting tool's result is the single reply. Give only the recipient a scoped reply operation on that delivery. For a notification, return on admission and omit the reply operation. Same routing and queue, two different completion points. If only browser commands and model progress are needed, ship neither a public one-way send nor explicit reply handles initially: a serial request handler and `agent.send` suffice.

Dynamic invocation is a script adapter over this exchange: `method` and `args` are just input; dispatch to **explicitly exported** handlers and reply with the return value or a tool error. `serve` in [host.mjs](host.mjs) does this. No live tool-catalog mutation, no global actor IDs, no new core events. The adapters are deliberately not independent transports. The experiment asks which semantics can be removed, not which implementation is faster.

## Same browser, three surfaces

A model without Code Mode needs ordinary role tools. In the prototype the harness starts a preconfigured browser script, equivalent to an approved `start_browser({task:"web"})` tool detaching with readiness. This starter and the following exchange tools are **hypothetical**. No `execute`, JS source, or hidden tool access is required of the model. An already running service works too. A purely model-authored script would still require a separate authoring path.

```json
{ "tool": "invoke", "input": { "task": "web", "method": "open", "args": { "page": "docs" } } }
```

```json
{ "tool": "request", "input": { "task": "web", "message": { "method": "open", "args": { "page": "docs" } } } }
```

A later script can call the same alias through tool access, not a dynamically injected `tools.web`:

```js
await tools.invoke({task: 'web', method: 'open', args: {page: 'api'}});
return await tools.invoke({task: 'web', method: 'read'}); // {page:'api', visits:2}
// Mailbox equivalent: await tools.request({task:'web', message:{method:'read'}})
```

With an existing provider the equivalent is `tools.browser({session:'tab1', method:'read'})`. This is a control with a mock session map, not a bundled browser tool. A dedicated tool can have a much better schema than a generic envelope. The provider must maintain the tab outside individual calls. `ToolAccess.call` starts an invocation or replays its output; it does not enter a sibling's private `CallState`.

### Observations

| Probe | Result |
| --- | --- |
| Both service adapters | Replaying the direct open didn't add a visit. One script opened `api` and read two visits. A different script went back to `docs`. An unexported method failed without killing the service. |
| Progress and reverse question | Both produced `docs`, `api`, `Save this page?` on **two** paths: queued model input via `agent.send`, and another script (`metrics`) via send or invoke. Wrong decision ID rejected; correct decision saved `docs`. No progress completed a request. |
| Correlation | Two identical mailbox requests answered in reverse order reached the right callers. A second reply lost. A later client could ask an older service, but the service could **not** look that client up by task name. A reply is not a reverse name lookup. |
| Busy receiver | Mail `send` returned with the message still queued; stopping the owner discarded it. Serial `invoke` had two outstanding requests (one queued) until the first handler was independently released. `notify() { return 'ok' }` is not an admission ack. |
| Lifetime | Dropping a wait didn't retract an accepted click. Interrupt fenced new sends, released active and queued waiters and rejected late reply. Name reuse failed until finish. An old context couldn't reach the replacement. A successful replay returned the old result and left the new tab blank. |
| Existing child | `spawn_task` + `send_task` from direct and nested paths gave `ok`, `docs` via two child turns, read back in reverse via `wait_for_turn_end(child,message)`. The child monitor's update queued on **the child**, not the parent. Sending to the parent ID was denied. |
| Existing SQL | `DELETE … RETURNING` with `wait:true` claimed once even on replay. Reply 2 didn't satisfy waiter 1. After the owner result, request 3 remained and the wait returned only when another call wrote `closed`. |

## Counterexamples and boundaries

- **Don't wait for a model reply inside a blocking request.** The model needs the tool result before it can proceed and queued input ordinarily waits for turn end. `agent.consumed` means input committed, not a response. The detached browser queues a question and returns `pending`, leaving its receive loop free. After ending the turn the model calls `invoke({task:'web', instance, method:'decide', args:{request, save:true}})`. Tie the question to its original page and incarnation. A later fresh call by name alone can hit a replacement. An unsolicited model notification doesn't need a request at all.
- **A request is not a subscription.** A pre-existing metrics task can receive progress, but a later script caller isn't automatically addressable. Streaming updates back to *that* caller would need a scoped return channel or explicit shared state. For arbitrary worker pools or fan-in today use [SQL waits](../../fleet-plugin-sql/README.md) with explicit request IDs, closure rows and cleanup. A database URI is bearer authority, not a task handle. A crashed owner can't be trusted to write the closure row.
- **Subagents already cover conversational request/reply.** Direct `spawn_agent({task:'web',role:'operator'})`, then `message_agent({agent:'web',prompt:'Read title'})` works from a model or script. Direct spawn is shared; nested spawn is private to its outer driver. Replies are turn-scoped text; a child role still needs a browser tool or a script-backed model and a progress bridge. Don't turn every callback into a child turn. See [agents](../../fleet-plugin-agents/README.md), [store delivery](../../fleet-store/src/agent_access/tasks.rs), [response extraction](../../fleet-plugin-agents/src/lib.rs).
- **Don't overload `wait`, `cancel` or task binding.** Wait is for termination, not readiness, progress or an individual result. Cancel targets the owner, not a per-request stop. Keep reply, owner result and queued progress distinct. A binding alone must not publish an inbox (think Bash). Publish only with explicit authority; the receiver executes with its own grants, not arbitrary sender-selected tools. Restrict callers and exported operations; cap payloads and backlog. A dedicated role alias can expose a narrower schema. [Tool calls](../../fleet-kit/src/tool_calls.rs), [tool access](../../fleet-kit/src/tool_access.rs), [task model wrapping](../../fleet/src/task_models.rs).

## What's not proven

The JS host snapshots already-published tasks at driver creation. It doesn't implement same-response declaration waits, compaction, ACLs, nested local services, durable storage or restart. It uses in-memory promises, exact serialized arguments and unbounded receipts. The store tests of existing paths don't confer durability on this new exchange.

A real host would need atomic check + enqueue + receipt against a live owner in the sender's context (including declaration races), keyed by agent, driving call, nested generation/path and operation. Pin to owner call ID, not mutable task name. Replay before fresh lookup; changed input conflicts. Park and wake without losing an arrival, bound retention, and commit reply with receiver checkpoint or replay the delivery safely. Fence closure and settle outstanding requests even on failure. A snapshot doesn't deduplicate external browser effects. Integrate blocking dependencies or reject cycles: A awaiting B awaiting A still hangs, as can a foreground caller whose receiver needs queued input. No change to turn scheduling or retry policy is assumed.
