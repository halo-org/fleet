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

## Optional discovery

`list_tasks({})` returns a sorted JSON array of names bound to unfinished calls
in the same context as `wait` and `cancel`. It does not wait for declarations to
bind. It includes the driving call's own bound names, even though a call cannot
wait for or cancel itself. A long-running script cannot see later calls or their
reused names. Start a new `execute` for a fresh view. A name can finish or be
reused between discovery and a later call.

This tool is outside `default`. For example, create a separate provider with
`PUT /providers/running`:

```json
{
  "plugin": "tasks",
  "capabilities": { "list_tasks": true }
}
```

Add `list_tasks: { name: running:list_tasks, hidden: true }` under `tools` in
an approved role. In [Code Mode](../fleet-plugin-codemode), use
`return await tools.list_tasks({})`. The grant is separate from `tool_calls`
and [must be set manually](../fleet/README.md#opt-in-discovery).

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
