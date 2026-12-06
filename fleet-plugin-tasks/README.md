# Tasks plugin

Provides `wait` and `cancel` for an agent's tasks: its tool calls that bind a task
handle, such as `oneshot_agent_async` calls in the
[agents plugin](../fleet-plugin-agents) and calls that an [MCP](../fleet-plugin-mcp#tasks)
server runs as tasks. The plugin needs tool call access. It does
not need process, filesystem or HTTP access. Its
[toolkit](../fleet/README.md#toolkits) `default` has both tools, each aliased by its
name.

- `wait` returns once the named tasks finish, or any of them with `"until": "any"`.
  It also returns once a steering message arrives that the agent had not seen when
  it called `wait`, and the message is read after the wait. Queued messages do not
  end a wait: they are delivered once the turn ends, and the wait is part of the
  turn. Each task's result arrives as its own tool result.
- `cancel` interrupts the named tasks that are still running and returns once they
  stop. Tasks that already finished are reported as such.

Both tools are synchronous and have no timeout. Send a steering message or
interrupt the call to stop a wait early. To wait for whichever comes first, a task
or a queued message, a model can end its turn instead: both start a new turn.

Tasks are looked up among the calls the model could see when it called the tool.
A reused name refers to its running call, or to the call that finished last once
all have finished. A name no call holds is not found until each other running
call has bound a name, detached, read tasks or is being interrupted, so a task
started in the same response is found whichever call runs first. A finished name
is not found until the other running calls in the same response have done so,
since one of them may start a task with that name. `wait` keeps waiting for names
that are not found and a steering message still ends it, while `cancel` waits
until they are found. A name no call holds after that is unknown, and unknown
names are returned as errors without waiting or cancelling anything. A misspelled
name may only be reported once calls that never bind a name finish, and a finished
name once such calls in the same response finish. A name that a call binds after
its first can be unknown or finished before it is bound. Finished tasks stay
finished, unless another call the model could see takes the name, and arrived
messages stay counted, so a retried wait also returns.

## Build

From the repository root, with `wasm32-unknown-unknown` installed:

```sh
cargo build -p fleet-plugin-tasks --release --target wasm32-unknown-unknown
```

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
