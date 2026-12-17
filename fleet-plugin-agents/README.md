# Agents plugin

`oneshot_agent` and `oneshot_agent_async` run a task in a new child agent and
return its response. `parent` resolves a workspace from the parent
agent's current role. The plugin needs agent, blob and read-only role access; it
does not need tool call, workspace I/O, process, filesystem or HTTP access. Its
[toolkit](../fleet/README.md#toolkits) `default` has both tools, each aliased by its
name.

## Calls and responses

Supply `role`, `prompt` and optional `parameters`, `attachments` and `title`. `attachments`
lists up to 20 `fleet://blob/<decimal>` URIs (40 MiB total) to attach after the prompt.
Each gets its media type from the blob. The old `images` name is accepted on replay.
The result is the agent's response text. References in it are just text.
The agent finishes when the call ends, and only that call can message it.

Both tools wait for the first turn end **after the queued message is consumed**.
An earlier unsolicited response does not satisfy the wait. An interruption is
returned as an error result, not skipped in favor of a later response. A final
turn without text is reported explicitly. Async tools do not delay turn completion.
`oneshot_agent_async` is an async tool, so its caller can continue while it waits.
Neither tool steers the child.

`oneshot_agent_async` also requires `task`, a name that tools such as the
[tasks plugin](../fleet-plugin-tasks) use to wait for or cancel the call. The
tool declares `task` as the call's task handle, and the call binds it before it
starts an agent, so a wait in the same response finds the task whichever call runs
first. A call whose name is held by another running call returns an error without
starting an agent. When calls in the same response use one name, the first to bind
it runs. Names of finished calls can be reused. Calls made before `task` existed
still run without a name. Binding a task needs no tool call approval.

The driving tool call owns execution until its result is durably committed or
it is interrupted. Ending a parent turn, retrying a call or dropping an attempt
is not scope closure. When the scope closes, Fleet withdraws unconsumed input
and interrupts remaining work, including nested agent calls. The conversation
remains readable. Scope state and operation receipts survive restarts. Children
do not appear in the root inbox or notifications, but remain available in
`?parent=` scans and collection subscriptions, which report whether each child
is working, idle or ended. Both can be narrowed with `&call=` to the children of
one call, and each call reports how many agents it has created.

The host capability also supports keyed creation and queued sends within a
single driving call. An orchestration plugin can send several messages and keep
background work alive between responses without an explicit close operation.
This plugin provides the simple one-message tools, not a code-mode interpreter.
A standalone oneshot call stops its child's background work when it returns.

Cleanup retries configuration and provider errors rather than treating them as
terminal. Workspace command cancellation still follows the workspace provider's
contract: it is not a guarantee that an external process has stopped.

## Build

From the repository root, with `wasm32-unknown-unknown` installed:

```sh
cargo build -p fleet-plugin-agents --release --target wasm32-unknown-unknown
```

## Configure

With a `host` workspace provider, add the plugins to `config.json`:

```json
{
  "plugins": {
    "agents": { "path": "./plugins/agents.wasm" },
    "tools": { "path": "./plugins/tools.wasm" }
  }
}
```

Then create the providers with `PUT /providers/helpers`:

```json
{
  "plugin": "agents",
  "config": { "roles": ["reviewer", "worker-*"] },
  "capabilities": {
    "agents": true,
    "blobs": true,
    "roles": "read"
  }
}
```

and `PUT /providers/tools`:

```json
{
  "plugin": "tools",
  "capabilities": {
    "blobs": true,
    "workspaces": ["host", "helpers"]
  }
}
```

Provider and tool config accept `roles`, a list of allowed role names. A trailing
`*` matches a prefix. Tool config overrides provider config; no list allows every
role. Unknown roles or parameters return the available choices to the model.
Agent metadata reads are restricted to relatives; conversation reads are
restricted to the caller and its descendants. An agent ID alone grants no access.

The plugin's [setup](../fleet/README.md#setup) schema describes `roles`. Its requirements are
agents, blobs and `"roles": "read"`, and an invalid config is rejected.

Give the calling role a tool:

```yaml
tools:
  delegate:
    name: helpers:oneshot_agent
```

## Parent workspace

A child role can inherit without a parameter or creation-time snapshot:

```yaml
workspace:
  name: helpers:parent
  config:
    directory: src
```

`directory` is optional. It changes relative paths and the default command
working directory, not the underlying environment or its config. Absolute paths
remain environment-absolute; `..` is allowed. A view is not a sandbox.

Each open loads the current role and parameters at every referenced agent.
Several levels compose: a parent's `packages` view and a child's `src` view
become `packages/src`. A tool retains its resolved binding for the operation, so
an edit's read and write use the same workspace. The next open sees role changes.
Missing roles, parent links and workspaces, cycles and inaccessible references
produce errors rather than silently falling back to a different environment.
A child using `parent` owns no environment, so releasing its workspace when its
scope closes leaves the parent's environment in place.

The resolver returns a typed agent reference, not a provider name convention.
`helpers` is an arbitrary registration name. Other resolver plugins can select a
root or ancestor, or return an explicit concrete environment and view. The host
retains the original acting agent and dispatches only through the calling tool
provider's approved workspace providers.
