# Code mode plugin

Provides `execute`, which runs JavaScript written by a model. The script calls the other
tools of the agent's role as async functions through [tool access](../fleet/README.md#tool-access),
so a model can chain calls and process their results without returning each result to its
context. The plugin embeds the [fleet-js interpreter](../fleet-js). It needs tool access,
and blob access to return
the attachments of the tools it calls. Messaging also needs agents access. It does not need process,
filesystem or HTTP access.

## Background tasks

`execute` waits for the result by default. To let it [detach](../fleet/README.md#detached-tool-calls),
supply both `task`, a nonblank name unique among running tasks, and `background_after_ms`, an
integer from 0 to 4294967295. As in Bash, `null` counts as omitted for optional inputs.
The call binds the name before running any code. A name in use
returns an error without starting. Zero detaches immediately, even for a short script. A positive
delay lets the call finish in the foreground if it completes in time. The timer runs alongside
the script but cannot preempt synchronous JavaScript.

```json
{
  "task": "check-build",
  "background_after_ms": 0,
  "code": "await sleep(60000); return await tools.read({ path: 'build.log' });"
}
```

The model sees `Running in the background as task check-build.` and receives the result later.
Give the role the [tasks plugin](../fleet-plugin-tasks) to `wait` for or `cancel` the call with
`{ "tasks": ["check-build"] }`. Cancelling stops the script, including during sleep, but does
not undo its effects. Interrupting just the turn leaves a detached call running. Through tool
access a nested `execute` binds the outermost call and the caller still waits for its result.

## Subagents

Expose `spawn_agent` and `message_agent` from the [agents plugin](../fleet-plugin-agents)
to the role. Grant `agents` and `agent_tasks` to that provider, alongside its
usual blobs and read-only roles. Code Mode only needs its normal tool and blob
access. These tools are different from `agent.send`, which messages the calling
agent itself.

For a child shared across scripts, have the model call `spawn_agent` directly
with `{ "task": "editor", "role": "reviewer" }`. After the readiness acknowledgement,
one `execute` can run:

```js
return await tools.message_agent({agent: 'editor', prompt: 'Review the draft.'});
```

A later `execute` can use the same name:

```js
return await tools.message_agent({agent: 'editor', prompt: 'Which fix matters most?'});
```

Cancel the **spawn** task with `tasks:cancel` when done. Ending a script does not
stop that child. Cancelling a send does not recall accepted work.

For children local to one `execute`, call `spawn_agent` inside the script:

```js
await tools.spawn_agent({task: 'a', role: 'reviewer'});
await tools.spawn_agent({task: 'b', role: 'worker'});
const ask = (agent, prompt) => tools.message_agent({agent, prompt});
const review = await ask('a', 'Review the draft.');
return await ask('b', `Revise the draft using this review: ${review}`);
```

Await each creation before using its name. Local names take precedence over
parent tasks and do not bind task handles. `spawn_agent` now returns `{id, task}`.
Expose `stop_agent` from the same provider to [stop one local child by ID](../fleet-plugin-agents#stopping-local-children).
The outermost call owns remaining children until it resolves or is interrupted,
even if it detaches. No JavaScript context survives between executions. The usual
nested-call ordering and replay rules below apply.

For [inspection waits](../fleet-plugin-inspect#waiting), grant `inspection` on
a separate provider and expose its tools to the role. Supervisors can progress
independently inside one `execute`. For example, given two local children:

```js
const watch = async ({id, task}) => {
  const page = await tools.read_agent({
    agent: id, types: ['turn_end'], reasons: ['refused'], wait: true
  });
  if (!page.ended) await agent.send(`${task} refused at ${page.next}`);
};
await Promise.all([watch(a), watch(b)]);
```

Even if `a` never refuses, `b` can send an update. Run this in a background
task if the caller must make progress. `agent.send` queues to the caller and
requires the usual `agents` grant on Code Mode.

## Scripts

The input's `code` is the body of an async function, so it can use `await` and `return`. It is
a [strict JavaScript subset](../fleet-js#language), not TypeScript. Use ordinary functions,
closures, async control flow, arrays, objects, Map, Set, JSON and promises. There are no modules,
`eval`, `Function`, classes, proxies, `setTimeout`, network or filesystem. Scripts can use:

- `tools`, with a function for each tool of the role, hidden or not, listed when the run starts. A
  tool with alias `read` is `tools.read`, a tool `create` of toolkit `linear` is
  `tools.linear.create`, and an alias that is not an identifier is reached with brackets, as in
  `tools["my-tool"]`. Each function takes one object and returns a promise of the tool's result.
  Omitting the input or passing `undefined` supplies `{}`. Passing a function throws a `TypeError`
  before the tool is called. `Object.keys(tools)` lists the tools and toolkits, including `execute`.
- `search(query, limit)`, which returns up to `limit` tools, 10 by default, as
  `{ path, description, input_schema, output_schema }`. `path` is the expression that calls the
  tool. Tools are ranked by how many words of the query their path or name contains, then by how
  many their description contains, then by path. An empty query matches every tool.
- `console.log`, `console.info`, `console.warn` and `console.error`, which each add a line to the
  log.
- `await sleep(ms)` waits for an integer from 0 to 4294967295 milliseconds and returns `undefined`.
  The VM stays live, including local variables and outstanding calls. This does not suspend the
  tool call or put it in the background.
- `const id = await agent.send(text)` queues a string for the calling agent and returns an opaque
  string ID. This is [queued input from the driving call](../fleet/README.md#messages-from-tool-calls),
  not steering. It can start a new turn but does not clear a stall. Messages still pending when
  the call ends are consumed in queue order immediately before its result, even on cancellation.
- `await agent.edit(id, text)` replaces the message's text without changing its place in the queue.
  `await agent.withdraw(id)` removes it. Both return `true` on success and `false` if the message
  is no longer pending or does not exist. Only pending messages sent by this driving call can be
  changed. Invalid arguments and denied access reject the promise, including when the provider
  lacks agents access.
- `await agent.consumed(id)` waits while the message is pending. It returns `true` once the
  agent commits it to the conversation as input, **not** when the agent responds or the turn
  ends. It returns `false` if the message was withdrawn. Both results hold on later waits. Only
  messages this driving call sent to its own agent qualify, including through nested tools.
  Invalid IDs, unknown IDs, other senders' messages and missing agents access reject the promise.

Use `consumed` for backpressure in a background task, for example before sending another
update. The agent has to finish its turn to take queued input. In a foreground call, `consumed`
rejects if the input is still pending when the host checks it, even if a concurrent withdrawal
could release the wait. If the withdrawal already took effect, the answer is `false` as usual.
A detach timer on the outermost `execute` lets the turn continue, whether the delay is zero or
positive. A nested timer does not.
If a foreground `tasks.wait` depends on consumption, even through other tasks, Fleet rejects
the foreground wait so the producer can keep running.

Fleet counts live waits even if JavaScript hasn't awaited their promises. It doesn't detect
cycles involving arbitrary code, other resources or other agents. A stall can leave a wait
pending indefinitely. Cancelling a task stops its wait without withdrawing the message. If still
pending, the message is consumed immediately before the task's result.

`Date.now()`, `new Date()` without arguments, `Date()` and `Math.random()` throw, since a run must
be reproducible between deliveries. Use `new Date(milliseconds).toISOString()` for UTC output.

## Results and errors

A tool's result is its structured content if it has any, otherwise its text blocks joined with
newlines, otherwise `null`. An output with `is_error` set rejects the promise with an `Error` whose
message is the output's text, as does a tool that is no longer in the role. Scripts can catch
these. Images are not visible to the script and are added to the output of `execute`.

`execute` returns the log, followed by the returned value as JSON, or as it is for a string. An
uncaught exception returns the log and the error's name, message and stack, with line numbers of
the code, as an error. So does a returned value that cannot be converted to JSON. Images follow in
the order of the calls that returned them.

When a tool fails with an error rather than an output, or the role's tools cannot be listed, the
script stops without a chance to catch it, and `execute` fails with the same error and recovery.
Fleet then retries the call or stalls the agent. Host failures accessing checkpoints or the
messaging service also fail the call rather than returning a script result.

## Replay and ordering

Tools, sleeps and consumption waits progress independently. Message changes are serialized
in call order. A background consumption wait does not block a concurrent withdrawal. Host
results reach JavaScript one at a time in observed completion order. Ties can go either way.
The script runs until it settles or waits again after each delivery. Use `Promise.all` for
results in input order, `Promise.race` for the first settlement (including rejection), or
`Promise.any` for the first fulfillment.

**Racing does not cancel the losers.** Racing a tool against sleep can bound how long the
script waits for the result, not how long the tool runs or whether it has effects. Outstanding
requests count even if not awaited. The script stops when its root promise settles. Pending
calls are dropped then, but may already have had effects. Calls may never start if the script
returns without waiting. Await every effect you need. Repeatedly racing against one pending
promise can retain callbacks until it settles.

The plugin saves a VM snapshot and host metadata in private [call state](../fleet/README.md#call-state)
before polling new effects. It also checkpoints each nondeterministic delivery **before**
running its callbacks. The snapshot includes runnable jobs, captured objects, pending inputs,
logs, attachments and remaining budgets. An isolated `sleep(0)` has no external effect or
ordering choice and needs no write. A retry recompiles the same code, restores the last
checkpoint and reissues outstanding operations, not the whole script. An uncommitted completion
can race again. A committed result cannot switch winners on retry.

Tool keys count tool calls only. Fleet returns completed receipts and retries unfinished calls
under the same key. A tool unsafe to repeat can return an error on retry. Message changes use
stable operation IDs so retrying across the gap between a mutation and checkpoint doesn't
repeat it. An outstanding consumption wait rechecks durable state. Positive sleeps and detach
delays use absolute deadlines. A retry waits only the remaining time and repeats a due detach
before running the VM. Fleet counts only the first detach. Clock changes can affect remaining
time. A change in the set of tool paths since the checkpoint stops the script rather than
silently rebinding its functions. Already issued calls may have taken effect.

## Limits

- First 64 outstanding requests admitted, including unobserved promises. The next request
  needs an open slot. Don't fill all slots with waits for work not yet started.
- 1 Mi UTF-16 log units. Up to 256 searches per computation budget, 1,024 bytes per query.
- [VM limits](../fleet-js#bounds-and-checks) include 8 million work units, 128 frames,
  16 MiB estimated machine allocation budget, 2 MiB strings and JSON, and 65,536 array
  elements. The prelude and callbacks use part of these limits. Up to 5,000 short sleeps and
  message results per computation budget.
- Delivering a request that spent at least one second waiting refreshes computation,
  short-operation and search budgets. This includes tools and `agent.consumed`. Count only
  monotonic time waiting for the next completion, not JavaScript or checkpoint writes.
  A pending request accumulates time across other deliveries. A refresh clears that time
  for **all** requests. Separate short waits don't add up. `sleep(0)` earns no time.
- An uninterrupted `sleep(1000)` or longer always qualifies on delivery, even if its saved
  deadline is already due on retry. If other callbacks ran meanwhile, only measured wait
  time counts. Checkpoints save shared wait time and the refresh decision before callbacks.
  Uncommitted intervals and downtime don't earn measured time on retry.
- Waiting still holds live plugin instances and nested host calls. There is **no** Fleet
  suspension here. Every checkpoint rewrites live state. The two-supervisor test with a
  one-tool catalog measured 5,774 checkpoint bytes before the first delivery. Real catalogs,
  logs, inputs, results and attachments add space. This isn't a measure of process memory.
- Checkpoints share `tool_access_budget_bytes` (64 MiB by default) with nested receipts.
  A checkpoint or new tool call over budget ends the script with an error. No receipts are
  forgotten. Even with a small heap, historical receipts can exhaust the budget. Fleet removes
  call state and tool access receipts when the driving call resolves. Messaging receipts are
  separate, retain request content and outlive the call.

## Upgrade from QuickJS

**Drain or cancel all existing `execute` calls before switching binaries**, including detached,
nested, interrupted and stalled calls. Stop new submissions while draining. Don't mix versions
on the same in-flight work or downgrade mid-run. Legacy checkpoints are rejected, not replayed.
Older tool-only executions could have no checkpoint at all and cannot be distinguished from a
fresh attempt. If a version error stalls an agent, restore the original plugin and drain before
retrying the upgrade. No store or WIT migration is needed.

Check scripts against the [language subset](../fleet-js#language) and new limits. Replace
`eval(found.path)` with direct property access such as `tools.kit.echo` or bracket lookup
by known aliases. A tool path is a display expression, not a general path encoding. Don't rely
on call order to sequence effects. Await each dependency explicitly.

## Build

From the repository root with `wasm32-unknown-unknown` installed:

```sh
cargo build -p fleet-plugin-codemode --release --target wasm32-unknown-unknown
```

## Configure

Copy `target/wasm32-unknown-unknown/release/fleet_plugin_codemode.wasm` into Fleet's config
directory as `plugins/codemode.wasm` and add it to `config.json`:

```json
{
  "plugins": {
    "codemode": {
      "path": "./plugins/codemode.wasm"
    }
  }
}
```

Then create the provider with `PUT /providers/codemode`:

```json
{
  "plugin": "codemode",
  "capabilities": {
    "blobs": true,
    "tool_access": true
  }
}
```

The plugin's [setup](../fleet/README.md#setup) schema describes no provider config, and its
requirements are blob and tool access. Sleeping and binding a task need no additional grants.
To allow messaging, explicitly add `"agents": true` to `capabilities`. This grants the provider
[agents access](../fleet/README.md#subagents), not just messaging. The only agent operations
exposed directly to JavaScript are the four methods above.

Give the role `execute` and hide the tools that scripts should call instead, here a tool and the
toolkit of an [MCP](../fleet-plugin-mcp) provider named `linear`:

```json
{
  "tools": {
    "execute": { "name": "codemode:execute" },
    "read": { "name": "tools:read", "hidden": true }
  },
  "toolkits": {
    "linear": { "name": "linear:default", "hidden": true }
  }
}
```
