# Code mode plugin

Provides `execute`, which runs JavaScript written by a model. The script calls the other
tools of the agent's role as async functions through [tool access](../fleet/README.md#tool-access),
so a model can chain calls and process their results without returning each result to its
context. The plugin embeds [QuickJS](https://github.com/quickjs-ng/quickjs) through
[rquickjs](https://github.com/DelSkayn/rquickjs). It needs tool access, and blob access to return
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
a separate provider and expose its tools to the role. Run each independent
monitor in its own detached `execute`. Results still arrive in call order;
`Promise.race` is not a way to multiplex waits. `agent.send` queues to the
caller and requires the usual `agents` grant on Code Mode.

## Scripts

The input's `code` is the body of an async function, so it can use `await` and `return`. It is
plain JavaScript in strict mode, not TypeScript. Scripts have no modules, `setTimeout`, network or
filesystem. Besides the standard built-in objects, they can use:

- `tools`, with a function for each tool of the role, hidden or not, listed when the run starts. A
  tool with alias `read` is `tools.read`, a tool `create` of toolkit `linear` is
  `tools.linear.create`, and an alias that is not an identifier is reached with brackets, as in
  `tools["my-tool"]`. Each function takes one object and returns a promise of the tool's result.
  `Object.keys(tools)` lists the tools and toolkits. The running `execute` tool is listed too.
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
update. A foreground `await tools.tasks.wait({messages: true})` (with `tasks:default`
exposed as `tasks`) can accept one queued tool message before the turn ends. The input goes
to the model, not your script. Waits within one outer `execute` share the same wake. Omit
`background_after_ms` on that call. See [accepting messages](../fleet-plugin-tasks#accepting-messages).

In a foreground call, `consumed` rejects if the input is still pending when the host checks
it, even if a concurrent withdrawal or acceptance could release the wait. If the withdrawal
already took effect, the answer is `false` as usual.
A detach timer on the outermost `execute` lets the turn continue, whether the delay is zero or
positive. A nested timer does not.
If a foreground `tasks.wait` depends on consumption, even through other tasks, Fleet rejects
the foreground wait so the producer can keep running.

Fleet counts live waits even if JavaScript hasn't awaited their promises. It doesn't detect
cycles involving arbitrary code, other resources or other agents. A stall can leave a wait
pending indefinitely. Cancelling a task stops its wait without withdrawing the message. If still
pending, the message is consumed immediately before the task's result.

`Date.now()`, `new Date()` without arguments, `Date()` and `Math.random()` throw, since a run must
be reproducible. Other uses of `Date` work.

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

Tools, sleeps and consumption waits can run concurrently. Message changes run in call order.
A background wait does not prevent a concurrent withdrawal within the 64-call limit. All results
reach the script one at a time in call order. A later result cannot reach JavaScript until the
wait settles, so do not rely on that result to decide whether to withdraw.
After each result, the script runs until it waits again. A run therefore makes the same calls
in the same order when the role lists the same tools and the calls return the same results.
Tool keys still count only tool calls, not sleeps or messages. When Fleet retries `execute`, the
script runs again from the start, tool access returns the stored outputs of the calls that
completed, and the script continues past the call that failed. A call that was still running
when an attempt failed runs again as a retry, so a tool that is unsafe to retry returns an
error output to the script. `Promise.race` settles with the call made first, not the one
that finishes first. In particular, racing a tool against `sleep` is not a timeout.

The plugin records absolute deadlines for positive detach delays and sleeps in private
[call state](../fleet/README.md#call-state). A retry waits only the remaining time, including
after a restart. It repeats a due detach before replaying the script. Fleet counts only the
first detach. Clock changes can affect the remaining time. Message changes use stable operation
keys based on the operation's position so a retry between the effect and the checkpoint does not
repeat the effect. The checkpoint keeps a digest of each message request and the result,
including `false` and rejections, for replay. A retry repeats a consumption wait if its result
was not yet checkpointed, checking the durable message state again.

If a retried run makes a different call under the key of a call an earlier attempt made, as can
happen after a change to the role, the run stops with an error saying that some calls may already
have taken effect. A retried run that diverges only after the calls of earlier attempts makes new
calls instead. Calls whose results have not reached the script when its function settles are
cancelled, though they may already have taken effect.

Keep runs bounded. Replay starts at the beginning, not at the last sleep. The checkpoint grows
with the operations and is rewritten in full. It shares `tool_access_budget_bytes` (64 MiB by
default) with all nested tool receipts. An oversized checkpoint or a new tool call over budget
ends the run with an error. No receipts are forgotten to make room. Fleet removes call state and
tool access receipts when the driving call resolves. Messaging receipts are separate, retain
request content and outlive the call. A long-running script can therefore cost increasing time
and storage even with a small JavaScript heap.

## Limits

- Memory: 64 MiB, and as much again to describe the result.
- Calls: 64 run at once. Later calls start as earlier results reach the script.
- Log: 1 Mi UTF-16 code units, after which `console` methods throw.
- Stack: 16 KiB, about 50 nested JavaScript calls, or about 15 levels through callbacks such as
  `Array.prototype.map`. The host's WebAssembly stack runs out at about twice this.
- Computation: QuickJS checks for interruption every 10,000 function calls, loop iterations or
  regular expression steps, and a run may be checked 5,000 times. That allows about ten seconds
  of typical array and string processing, and less for tight loops. Time spent waiting for tools
  does not count. A message result or short sleep costs one check. A sleep of at least one
  second refreshes the budget when delivered, at most once per second of recorded deadlines,
  including on replay. `sleep(0)` never refreshes it. Built-in functions that do much work in
  one call, such as sorting a large array, are counted as one step.

Exceeding a limit ends the script with an error, as an uncaught exception or `The script
computed for too long.`

## Build

From the repository root, with `wasm32-unknown-unknown` installed and a clang that targets it:

```sh
CC_wasm32_unknown_unknown=clang AR_wasm32_unknown_unknown=llvm-ar \
  cargo build -p fleet-plugin-codemode --release --target wasm32-unknown-unknown
```

The Nix development shell sets both variables.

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
