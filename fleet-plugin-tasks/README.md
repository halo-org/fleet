# Tasks plugin

Provides `wait` and `cancel` for an agent's tasks: its tool calls that bind a task
handle, such as [background Bash commands](../fleet-plugin-tools#background-commands),
named `execute` calls in [code mode](../fleet-plugin-codemode#background-tasks),
`oneshot_agent_async` and direct `spawn_agent` calls in the
[agents plugin](../fleet-plugin-agents) and calls that an
[MCP](../fleet-plugin-mcp#tasks) server runs as tasks. The plugin needs
tool call access. It does not need process, filesystem or HTTP access. Its
[toolkit](../fleet/README.md#toolkits) `default` has both tools, each aliased by its
name.

- `wait` returns once the named tasks finish, or any of them with `"until": "any"`.
  It also returns once a steering message arrives that the agent had not seen when
  it called `wait`, and the message is read after the wait. Queued messages do not
  end a wait: they are delivered once the turn ends, and the wait is part of the
  turn. Each task's result arrives as its own tool result.
- `cancel` interrupts the named tasks that are still running and returns once they
  stop. Tasks that already finished are reported as such. A call cannot cancel itself.

A direct `spawn_agent` detaches when ready. `wait` waits for it to **stop**,
not for readiness or a response. Cancel its task to stop the child. Children
spawned through tool access have only local names, not task handles.

Both tools are synchronous and have no timeout. Send a steering message or
interrupt the call to stop a wait early. To wait for whichever comes first, a task
or a queued message, a model can end its turn instead: both start a new turn.

Fleet returns a tool error rather than waiting in a cycle, for example when a
call waits for itself or two tasks wait for each other. With `"until": "any"`,
one task that can finish independently is enough to keep waiting. If a foreground
wait would block the agent from consuming input a task needs, Fleet ends that
wait with an error, even if the task starts waiting for consumption later. An
unrelated queued message does not end the wait.

Nested tools belong to their outermost call. Every live task or consumption wait
counts, even if its caller isn't awaiting it. This can reject a wait
that could otherwise escape, for example through a concurrent withdrawal. Fleet
doesn't track arbitrary JavaScript, external resources or waits between agents.

Tasks are looked up among the calls the model could see when it called the tool.
A reused name refers to its running call, or to the call that finished last once
all have finished. A name that another running call declares but has not yet taken,
such as the `task` of an `oneshot_agent_async` call, is not found until that call
takes it or finishes, so a task started in the same response is found whichever call
runs first. `wait` keeps waiting for names that are not found and a steering message
still ends it, while `cancel` waits until they are found. Other names are looked up
at once. A name no call holds is unknown, even while other calls are running, and
unknown names are returned as errors without waiting or cancelling anything. A name
that a tool takes without declaring it, such as one taken through code mode, can be
unknown or finished until it is taken. Finished tasks stay finished unless another
call the model could see takes the name, or a role or tool change makes such a call
declare it. Arrived messages stay counted, so a retried wait also returns, unless a
message was withdrawn before it was consumed.

## Build

From the repository root, with `wasm32-unknown-unknown` installed:

```sh
cargo build -p fleet-plugin-tasks --release --target wasm32-unknown-unknown
```

## Silent turn completion

Opt in with `tasks:turns` or individual aliases. `tasks:default` still has only
`wait` and `cancel`. For a monitor that coordinates work through Code Mode, add
these hidden tools and instructions to its role:

```yaml
tools:
  execute:
    name: codemode:execute
  yield:
    name: tasks:yield
    hidden: true
  withdraw_yield:
    name: tasks:withdraw_yield
    hidden: true
system_prompt: |
  After arranging a wakeup, if no reply is needed, call await tools.yield()
  in a single foreground execute. This requests a silent end, not a pause.
  The script continues. Withdraw the request if you need another inference.
  Do not yield if you still owe the user a response.
```

```js
const id = await tools.yield();
// The ID is an opaque string. The script can still log, call tools or return.
await tools.withdraw_yield({id});
```

Each call creates an independent request. Withdraw all of them to cancel the
request to end the turn. Withdrawal is repeatable within the same outer call.
A failed nested script contributes neither requests nor withdrawals, even if
its caller catches the error. If you prefer a hidden toolkit named `turns`,
use `tools.turns.yield()` and `tools.turns.withdraw_yield({id})` instead.

Fleet [checks eligibility](../fleet/README.md#tool-calls) when the outer call
finishes. An error, interruption, detach, parallel foreground call, intervening
event or pending steering leaves inference enabled. Yield does not cancel
background tasks or wait for them. Queued input can start the next turn.

## Configure

Copy `target/wasm32-unknown-unknown/release/fleet_plugin_tasks.wasm` into Fleet's
config directory as `plugins/tasks.wasm` and add it to `config.json`:

```json
{
  "plugins": {
    "tasks": {
      "path": "./plugins/tasks.wasm"
    }
  }
}
```

Then create the provider with `PUT /providers/tasks`:

```json
{
  "plugin": "tasks",
  "capabilities": {
    "tool_calls": true
  }
}
```

The plugin's [setup](../fleet/README.md#setup) schema describes no provider config, and its
requirements are tool call access.

Give the calling role the tools:

```yaml
tools:
  wait:
    name: tasks:wait
  cancel:
    name: tasks:cancel
```
