# MCP plugin

Provides the tools of a [Model Context Protocol](https://modelcontextprotocol.io) server.
Each provider is one server, reached over HTTP with MCP revision `2026-07-28`. The plugin
keeps no state between calls: every request is a standalone HTTP POST, and Fleet keeps the
tool list.

## Build

From the repository root, with `wasm32-unknown-unknown` installed:

```sh
cargo build -p fleet-plugin-mcp --release --target wasm32-unknown-unknown
```

## Configure

Copy `target/wasm32-unknown-unknown/release/fleet_plugin_mcp.wasm` into Fleet's config
directory as `plugins/mcp.wasm`, then add it to `config.json`:

```json
{
  "plugins": {
    "mcp": {
      "path": "./plugins/mcp.wasm"
    }
  }
}
```

Then create a provider for each server, such as `PUT /providers/linear`:

```json
{
  "plugin": "mcp",
  "config": {
    "url": "https://mcp.linear.app/mcp"
  },
  "capabilities": {
    "http": ["https://mcp.linear.app"],
    "credentials": true,
    "blobs": true
  }
}
```

The config accepts:

- `url`, required: the MCP endpoint, used exactly as given. It uses `http` or `https`,
  without credentials, a wildcard host or a fragment.
- `trust_annotations`: whether the server's tool annotations are trusted for retries.
  Defaults to `false`.
- `tool_list_max_age_seconds`: how long a tool list is reused when the server gives no
  positive lifetime, from 0 to 86400. Defaults to 900.
- `timeout_seconds`: the time limit of one request, including reading a streamed
  response, from 1 to 86400. Defaults to 300.

Other fields are rejected. The plugin's [setup](../fleet/README.md#setup) schema describes
this config. Its requirements are HTTP to the origin of `url`, credentials and blobs, and
an invalid config is rejected.

## Signing in

The provider declares one connection, `server`, titled with the server's host and port.
It offers two methods:

- `oauth` signs in with OAuth. The URL is the protected resource, so Fleet discovers its
  authorization server, identifies itself as an automatic client and requests the
  scopes the server advertises or asks for.
- `api-key` takes a key, which is sent as a Bearer token.

Without a credential, requests carry no `Authorization` header, so servers that need no
sign-in work without one. When the server answers 401, or 403 with a Bearer challenge,
the plugin reports the rejection to Fleet with the token it sent and the
`WWW-Authenticate` value, and sends the request once more if Fleet renewed the
credential. A second rejection is also reported, so Fleet learns of any scopes it asks
for, but the request is not sent again. A 401 then fails as final with a message to
sign in to the `server` connection, and a 403 fails as final with the server's own
error.

## Tools

The plugin lists every tool the server offers and declares two
[toolkits](../fleet/README.md#toolkits), each aliasing its tools by their names:

- `default` has every tool.
- `read_only` has the tools whose annotations set `readOnlyHint` to `true`. It
  follows the server's annotations whether or not `trust_annotations` is set, and
  may be empty.

A role names tools on their own or lists a toolkit:

```json
{
  "tools": {
    "create_issue": { "name": "linear:create_issue" }
  },
  "toolkits": {
    "linear": { "name": "linear:read_only" }
  }
}
```

Each tool keeps its MCP name and input schema, including `x-mcp-header` annotations, and
its output schema. The description is the tool's `description`, or its title when it has
none. The title is in the `fleet.title` extension and the server's annotations, as
given, in `mcp.annotations`. Tools are not async and take no config, but a call can
continue in the background as a [task](#tasks).

The plugin fetches every page of `tools/list`, at most 100 pages and 8 MiB together.
Exceeding either fails the listing as final rather than returning part of the list.
The pages are fetched with one credential. When it changes between pages, as after a
renewal, listing starts over within the same limits. A tool is left out when its name
is missing or empty, its input schema is not of type `object`, a field has the wrong
type or its `x-mcp-header` annotations are invalid, and so is a tool named by an
earlier one. The rest of the list is kept.

Fleet reuses the list for the smallest positive `ttlMs` of its pages, up to a day. When
no page gives a positive lifetime, the list is reused for `tool_list_max_age_seconds`.

## Calls

A call sends the tool's name in `Mcp-Name` and mirrors annotated arguments into
`Mcp-Param-*` headers, following the definition Fleet passes from its latest list.
Without one, no arguments are mirrored. Values that are not plain ASCII use the Base64
form. When the server reports a header mismatch, the plugin lists the tools again and
sends the call once more with headers from the new definition. This is the only time a
call lists tools. A call Fleet retries is sent again only if the new definition still
allows the retry. An argument that cannot be mirrored, such as a string for an integer
property, goes back to the model as a tool error without calling the server.

The server may answer with JSON or an event stream. Notifications in the stream, such as
progress, are ignored, and the call ends at its response. A request from the server in
the stream means it does not support this revision. Responses may have at most 32 MiB.

Results keep the order of their content:

- Text is returned as text.
- Images are stored as blobs for the agent. An image Fleet cannot store or does not
  recognize, such as one in an unsupported format, is replaced by a note.
- Embedded text resources are returned as their text, and resource links as their name
  and URI.
- Audio and embedded binary resources are replaced by a note naming their type.
- Other content types are not part of this revision and make the result invalid.

`structuredContent` is returned as structured content, including `null`. Models see only
content, so when a result has structured content but no text, its JSON is added as text.
`isError` is kept.

Calls that need something Fleet does not support yet return a tool error that says so, so
the model can try another approach: input requests such as elicitation, sampling or roots,
and missing client capabilities. Invalid params, including an unknown tool, return
the server's message and any details as a tool error.

Other failures fail the call:

- As final, which stalls the agent until a person acts: missing sign-in, refused
  requests, servers that do not support MCP `2026-07-28` at the URL, including the
  versions they support, a repeated header mismatch, responses over the size limit,
  other HTTP errors and JSON-RPC errors that say the request is invalid: parse errors,
  invalid requests and, outside tool calls, invalid params.
- Until a later time, which stalls the agent until then: HTTP 429 and 503 whose
  `Retry-After` names a later time.
- Otherwise, so Fleet retries: other HTTP 408, 425, 429 and 5xx, network failures, the
  time limit, streams that end before the response, other JSON-RPC errors and invalid
  responses.

Cancelling a call drops its request, which MCP treats as cancellation. The server may
still have acted.

## Tasks

Calls declare the [Tasks extension](https://modelcontextprotocol.io/extensions/tasks/overview),
`io.modelcontextprotocol/tasks`, and the server decides for each call whether to run it as
a task. Following a task needs no tool call access, since binding a
[task handle](../fleet/README.md#tool-calls) needs no approval.

When the server starts a task, the call binds the task's ID as its
[task handle](../fleet/README.md#tool-calls) and then
[detaches](../fleet/README.md#detached-tool-calls) with an output such as
`Running in the background as task 786f.`, followed by the server's status message if
it gives one. The model can pass the ID to the [tasks plugin's](../fleet-plugin-tasks)
`wait` and `cancel`, and to the server's own tools. The call polls `tasks/get`, waiting
the server's `pollIntervalMs` between polls, from 1 second to 5 minutes, or 5 seconds
when it gives none. Requests about a task carry its ID in `Mcp-Name`. The call ends when
the task does:

- `completed`: the task's result is the call's output, as for a direct result, so
  `isError` is kept.
- `failed`: a tool error names the server's JSON-RPC error and any details. A direct
  call with such an error can fail so that Fleet retries it, but the task has ended, and
  retrying would only read the failure again.
- `cancelled`: a tool error says so.
- `input_required`: the plugin cancels the task and returns a tool error naming what
  the server asked for, since Fleet cannot answer input requests yet.

A server that no longer knows the task, for example because it expired, ends the call
with a tool error saying its result is lost. Other failures of `tasks/get` fail the call
as for other requests.

Fleet keeps the task ID as the call's resume value. A retry, for example after a
restart, binds the ID again and resumes polling without calling the tool. Interrupting
the call sends `tasks/cancel` and then returns the interrupted output. Cancellation only
asks the server to stop, and a server that no longer knows the task needs no
cancelling. Both use the provider's current config, so after its `url` changes they send
the ID to the new server.

If another running call of the agent holds the task's ID, the plugin cancels the task
and returns a tool error without detaching. Another failure to bind the ID before the
detach also cancels the task and fails the call. A failure to bind it again on a retry
fails the call and leaves the task running. If Fleet stops after the server starts a task
but before the detach is stored, a retry calls the tool again, as for any retry, and may
start a second task.

Calls through tool access ignore detaches, so they poll until the task ends, and Fleet
keeps no resume value for them. A retry of such a call, for example after a failed poll,
calls the tool again as any retry does, and interrupting the driving call does not
cancel the task.

Task IDs are recorded in the agent's history like any tool output. The specification
lets servers use them as bearer tokens, but also requires servers to authorize each
request about a task.

## Retries

MCP has no idempotency key, and the specification treats tool annotations as untrusted.
A call Fleet retries, which may already have run, fails as unsafe to retry unless
`trust_annotations` is `true` and the definition marks the tool `readOnlyHint` or
`idempotentHint`. Without a definition, a retry is unsafe. A retry of a call that
detached as a task resumes the task instead. An interrupted call returns a tool error
saying its effects may have occurred.

## Not supported

- Earlier MCP revisions, the initialization handshake, sessions and stdio.
- Elicitation, sampling and roots. The client declares no capabilities other than the
  Tasks extension.
- Input for tasks with `tasks/update`, task status notifications and the experimental
  tasks of MCP `2025-11-25`.
- Resources, prompts, subscriptions and change notifications.
- Audio and binary resource content, which become notes.
- Following redirects.
