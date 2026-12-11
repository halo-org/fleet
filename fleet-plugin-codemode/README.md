# Code mode plugin

Provides `execute`, which runs JavaScript written by a model. The script calls the other
tools of the agent's role as async functions through [tool access](../fleet/README.md#tool-access),
so a model can chain calls and process their results without returning each result to its
context. It also provides [`loop`](#loops), which runs such a script repeatedly in the background
and messages the agent when something happens. The plugin embeds
[QuickJS](https://github.com/quickjs-ng/quickjs) through
[rquickjs](https://github.com/DelSkayn/rquickjs). It needs tool access, blob access to return the
images of the tools it calls, and agents access for loops to message their agent. It does not need
process, filesystem or HTTP access.

## Scripts

The input's `code` is the body of an async function, so it can use `await` and `return`. It is
plain JavaScript in strict mode, not TypeScript. Scripts have no modules, timers, network or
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
Fleet then retries the call or stalls the agent.

## Replay and ordering

Calls run concurrently, but their results reach the script one at a time, in the order the
script made the calls. After each result, the script runs until it waits again. A run therefore
makes the same calls in the same order when the role lists the same tools and the calls return
the same results, and each call is keyed by its position. When Fleet retries `execute`, the
script runs again from the start, tool access returns the stored outputs of the calls that
completed, and the script continues past the call that failed. A call that was still running
when an attempt failed runs again as a retry, so a tool that is unsafe to retry returns its
interrupted output to the script. `Promise.race` settles with the call made first, not the one
that finishes first.

If a retried run makes a different call under the key of a call an earlier attempt made, as can
happen after a change to the role, the run stops with an error saying that some calls may already
have taken effect. A retried run that diverges only after the calls of earlier attempts makes new
calls instead. If the outputs of a run's calls exceed `tool_access_budget_bytes`, it stops with an
error suggesting smaller runs. Calls whose results have not reached the script when its function
settles are cancelled, though they may already have taken effect.

## Loops

`loop` runs a script repeatedly at times the script chooses, and sends the agent a message when
something needs its attention. Schedules, polling and monitors are loops: a cheap check runs
often, and the model is involved only when the check finds something. Nothing runs between
iterations. Its input has:

- `task`, a [task handle](../fleet/README.md#tool-calls) that names the call, so that the
  [tasks plugin](../fleet-plugin-tasks)'s `wait` and `cancel` find it. A name that another
  unresolved call of the agent holds returns an error.
- `code`, the body of an async function that runs once per iteration. Besides what an `execute`
  script can use, it receives `state` and `now`, the time of the iteration in Unix milliseconds.
- `state`, the JSON value the first iteration receives as `state`, `null` by default.
- `queue`, what a message does while the loop's previous message is still pending. `each`, the
  default, sends another message. `replace` replaces the content of the pending message, and
  `append` adds the new text after a blank line to the text the loop sent, replacing any change a
  client made to the pending message. Once the previous message was read or withdrawn, the loop
  sends a new one.

An iteration returns an object with these properties:

- `next`, when the next iteration runs, in Unix milliseconds, such as `now + 60_000`. A time that
  has passed, including `now`, runs the next iteration as soon as Fleet wakes the call, with no
  minimum interval. It is required unless the loop is done.
- `state`, the state of the next iteration. The current state is kept if it is omitted.
- `message`, text to send the agent now as a
  [message from the tool call](../fleet/README.md#messages-from-tool-calls). An idle agent starts a
  turn for it.
- `done`, which ends the loop with this value as the call's output, shown as `execute` shows a
  returned value.

`message` and `next` count as omitted when they are `null`. Other properties and values of the
wrong type end the loop with an error.

The first execution binds the task, detaches with the output
`Running in the background as task {task}.` and [suspends](../fleet/README.md#suspended-tool-calls)
until the current time, so that no iteration runs before the call is in the background. The first
iteration runs as soon as Fleet executes the call again, which can be after the model's current
response finishes. After each iteration, the loop sends its message, keeps its state and suspends
until `next`. A call that wakes while its agent is stalled waits until the stall clears, and the
iteration then runs once with the time it actually runs. Interrupting the call or cancelling its
task ends it with an interrupted output. Messages it sent that are still pending stay queued.

Each iteration runs as an `execute` script does, with the same limits. Its log is shown only if it
ends the loop. An uncaught exception or an invalid returned value ends the loop with the
iteration's log and the error as an error output, which reaches the agent as any result of a
detached call does. A tool that fails with an error rather than an output fails the call with the
same error and recovery, as for `execute`, and so does a failure to message the agent. A provider
without agents access stalls the agent once a loop sends a message, until access is granted and the
agent is resumed.

An iteration keeps its time in [tool access](../fleet/README.md#tool-access) state before it runs,
and the message it returned before sending it. Its tool calls and message operations are keyed by
the iteration's number. After sending the message, the loop keeps the next iteration's state and
forgets the iteration's tool calls in one checkpoint. A retried iteration therefore runs with the
same `now` and the stored results of its calls, and sends the message an earlier attempt returned
with the same operations, so the message is neither lost nor sent twice, even if the retried script
returns another. A retried run that makes fewer calls than an earlier attempt, as can happen after
a change to the role, leaves the earlier attempt's other results stored until the call ends.

The state a loop keeps stays the size of its `state`, the message of the current iteration and, for
`append`, the text of its pending message. Fleet keeps a receipt of each message operation, with
its content, until the agent is deleted, so that storage grows with the messages a loop sends or
changes, and with the full text of each `append`.

Calls through tool access cannot suspend. A `loop` called from `execute` or another tool binds its
task to the driving call and then fails with recovery `never` when it first suspends, before it
runs any iteration or sends a message. `execute` fails with the same error, which stalls the agent.
Call `loop` directly.

## Limits

- Memory: 64 MiB, and as much again to describe the result.
- Calls: 64 run at once. Later calls start as earlier results reach the script.
- Log: 1 Mi UTF-16 code units, after which `console` methods throw.
- Stack: 16 KiB, about 50 nested JavaScript calls, or about 15 levels through callbacks such as
  `Array.prototype.map`. The host's WebAssembly stack runs out at about twice this.
- Computation: QuickJS checks for interruption every 10,000 function calls, loop iterations or
  regular expression steps, and a run may be checked 5,000 times. That allows about ten seconds
  of typical array and string processing, and less for tight loops. Time spent waiting for tools
  does not count. Built-in functions that do much work in one call, such as sorting a large
  array, are counted as one step.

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
    "agents": true,
    "blobs": true,
    "tool_access": true
  }
}
```

The plugin's [setup](../fleet/README.md#setup) schema describes no provider config, and its
requirements are agents, blob and tool access.

Give the role `execute` and `loop`, with the tasks plugin's `cancel` to stop loops, and hide the
tools that scripts should call instead, here a tool and the toolkit of an
[MCP](../fleet-plugin-mcp) provider named `linear`:

```json
{
  "tools": {
    "execute": { "name": "codemode:execute" },
    "loop": { "name": "codemode:loop" },
    "cancel": { "name": "tasks:cancel" },
    "read": { "name": "tools:read", "hidden": true }
  },
  "toolkits": {
    "linear": { "name": "linear:default", "hidden": true }
  }
}
```
