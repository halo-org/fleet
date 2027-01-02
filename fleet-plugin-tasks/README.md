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

- `wait` returns once all named tasks finish, or any of them with `"until": "any"`.
  Each result arrives as its own tool result. Steering always wakes a wait. Queued
  client messages never do. Set `"messages": true` to also accept a message from
  one of this agent's tool calls, even without naming a task.
- `cancel` interrupts the named tasks that are still running and returns once they
  stop. Tasks that already finished are reported as such. A call cannot cancel itself.

A direct `spawn_agent` detaches when ready. `wait` waits for it to **stop**,
not for readiness or a response. Cancel its task to stop the child. Children
spawned through tool access have only local names, not task handles.

Both tools are synchronous and have no timeout. Send a steering message or
interrupt the call to stop a wait early.

## Accepting messages

Pass one of these inputs to `wait` directly or through foreground Code Mode:

```json
{ "messages": true }
```

```json
{ "tasks": ["build", "test"], "until": "all", "messages": true }
```

The second example waits for both tasks **or** one self-message. With `"any"`,
either task or the message is enough. Name at least one task unless `messages`
is true. An unknown task still fails. If the tasks are already done or steering
has arrived, the wait need not take anything from the queue.

The first queued [tool message](../fleet/README.md#messages-from-tool-calls) in
queue order wins, even behind client messages. It need not come from a named task.
It becomes ordinary input in this turn, not the wait's return value. A script
gets status text, not the message. Return from the script to let the model respond.
`agent.consumed(id)` acknowledges committed input, not inference. A later error or
interrupt does not undo that input. Remaining messages still arrive normally,
including the flush just before their producer's final result.

The baseline is the model response that started the outermost call, not when a
script reaches `await`. A message already delivered since then, even with its
producer's result, also wakes the wait. Concurrent waits, repeated waits within
one script and retries share that wake. Use a new model call to accept another
message. Async and detached calls cannot accept messages. Omit `task` and
`background_after_ms` on the outer `execute`, even for a long delay.

## Dependencies and names

Fleet returns a tool error rather than waiting in a cycle, for example when a
call waits for itself or two tasks wait for each other. With `"until": "any"`,
one task that can finish independently is enough to keep waiting. If a foreground
wait would block the agent from consuming input a task needs, Fleet ends that
wait with an error, even if the task starts waiting for consumption later. With
`messages: true`, Fleet checks for eligible input before waiting on those tasks.
Without it, even a self-message delivered with a result cannot satisfy the wait
on its own.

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

## Upgrading

Remove `tasks:yield`, `tasks:withdraw_yield`, `tasks:turns` and instructions to
use them from roles and scripts. A message wait leaves the turn open. It is not a
silent completion. See the [host rollout](../fleet/README.md#tool-calls) before
replacing plugins. The `default` toolkit and required grant are unchanged.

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
