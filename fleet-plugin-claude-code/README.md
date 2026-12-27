# Claude Code plugin

Runs one Fleet model step using the TypeScript Claude Agent SDK and its unmodified
Claude Code executable. Fleet owns the conversation, scheduling and tool execution.

Model lookup needs no workspace. Setup requests `blobs`, private `workers` and
one [provider workspace](../fleet/README.md#provider-workspaces). Select the
backend and its config when reviewing access. A role's `workspaces` grant cannot
enable this. The binding does not install software, isolate a machine or sign in.
Use `oci://ghcr.io/halo-org/fleet-plugin-claude-code:<commit>` with the full `main`
commit hash matching Fleet, or [build locally](#build).

## Deployment prerequisites

- Grant provider-private `workers`. Bind `workspace-access` **in the worker**
  to a private environment owned by one configured provider and account. Both
  `generate` and `compact` use it. Approval must cover the exact plugin, backend
  and account. Do not follow the calling agent's workspace, grant host process
  access to the model, or share a machine, home or CLI profile with agent tools.
  A directory or workspace ID alone is not isolation.
- Supply Node 24+ and the official, unmodified native Claude Code **2.1.353**
  executable (`claude`) on a trusted absolute `PATH`. The adapter resolves the
  real path, checks `--version` and passes `pathToClaudeCodeExecutable` to the SDK.
  It also checks the initialization message. Keep executables immutable.
- Install Claude Agent SDK **0.3.353** in the [provider workspace](#provider-workspace-setup).
  The component does not bundle the SDK, Node or the CLI.
- Use a clean environment, writable private workspace and persistent private `HOME`.
  Only trusted provider processes may write there. The backend must support commands
  without a deadline and kill the whole process group on leader exit, cancellation,
  client loss or revocation, including a lost spawn response. Killing only the
  direct child on drop is insufficient. Drain workers before disposal.
  Limit disk, memory, processes and network access. Forks copy history. Agent
  directories separate sessions but are not a security boundary.
- Provide authorized native authentication only where permitted. Claude Code uses
  `$HOME/.claude`. The adapter allows `ANTHROPIC_API_KEY` and `ANTHROPIC_BASE_URL`
  from the **private workspace** environment, not Fleet config or the calling agent.
  Do not inherit host secrets, untrusted endpoint overrides or Node options. There
  is no login UI, token extraction or Fleet connection. Subscription eligibility,
  account acceptance and credential refresh are unverified. Review authorization
  separately. Factual outputs may be inaccurate and should be independently checked.

## Provider workspace setup

Before starting workers, copy `runtime/package.json` and `runtime/package-lock.json`
from the same revision into the dedicated private workspace root. Run there:

```sh
npm ci --ignore-scripts --omit=dev --omit=optional --no-audit --no-fund
```

This installs the SDK and its peers without the optional native binaries. See the
[SDK license](https://github.com/anthropics/claude-agent-sdk-typescript/blob/v0.3.353/LICENSE.md)
and [Anthropic Commercial Terms](https://www.anthropic.com/legal/commercial-terms).
Keep `node_modules` beside the staged adapter, not in the calling agent's
workspace. The worker checks the SDK version and its declared Claude Code version
before loading it. Nothing is installed or fetched on first use. The worker does
not need npm.

## Build

From the repository root with Node, npm and the `wasm32-unknown-unknown` target:

```sh
cargo build --locked --release --target wasm32-unknown-unknown -p fleet-plugin-claude-code
```

Fleet accepts `target/wasm32-unknown-unknown/release/fleet_plugin_claude_code.wasm`
directly. `cargo plugins --locked` builds the same plugin. The flake's
`wasmComponents.x86_64-linux.fleet-plugin-claude-code` builds the wrapped component.
The guest build runs `npm ci` in Cargo's output directory from `runtime/package-lock.json`
without lifecycle scripts or optional native binaries. Nix supplies integrity-pinned
local tarballs for offline builds. Locked `esbuild-wasm` bundles the adapter,
MCP SDK 1.32.3 and its required JS dependencies into one embedded ES module.
The build checks that the Claude Agent SDK stays external, checks package
licenses and embeds the bundled dependencies' license texts and notices at the
head of the staged module.

Example provider **config only**, not a grant:

```json
{
  "provider_id": "personal",
  "models": [
    {
      "name": "claude-sonnet-4-6",
      "context_window": 200000,
      "compaction_threshold": 150000
    }
  ]
}
```

Use explicit model IDs and limits appropriate for the account. Entries also accept
an `extensions` object. Keep `provider_id` stable for compatible state and change it
when changing accounts. Grant read-only model blob access for images.

## Roles

An empty model config enables no built-in tools. To opt into Claude Code's
`WebSearch`, set the **role's** model config:

```json
{
  "model": {
    "name": "personal:claude-sonnet-4-6",
    "config": {
      "tools": [{ "type": "web_search" }]
    }
  }
}
```

Missing, null or empty `tools` leaves search off. No other tools, options or
repeated entries are accepted. Compaction never enables tools.

The CLI orchestrates [WebSearch](https://code.claude.com/docs/en/tools-reference#websearch-tool-behavior)
through the existing provider connection. The pinned CLI sends another Messages
request with Anthropic's hosted `web_search_20250305` tool. Search queries leave
the provider workspace. The CLI receives results without visiting the links.
Availability and charges depend on the provider, model and account. This grants
no additional workspace or process access and requires no separate search key.
Claude Code's `WebFetch` is **not** a hosted substitute for the API's fetch tool:
[the CLI can connect to the target itself](https://code.claude.com/docs/en/network-config).
It remains denied, as do shell and file tools.

Fleet records `WebSearch` as a provider call with the query, not as a Fleet tool
proposal. The CLI supplies the result to the model. A search can lead to more
model messages within the same step. Fleet proposals still pause the query at
the end of their batch. If a search in that same batch has not finished yet,
the adapter rejects the step. The CLI can defer the search until it gets a Fleet
tool result, but Fleet cannot commit an unfinished provider call. Changing the
opt-in requires rebuilding from readable history, which omits search results.

## Model steps

Each disposable generation connects to a private Wasm worker keyed by agent.
On startup the worker atomically replaces `fleet-claude-code-<sha256>.mjs` in the
workspace with the embedded bytes. It never trusts a cached file. Concurrent
writers publish identical bytes and upgrades use different paths. Old bundles
can be removed after draining. No untrusted writer may race execution.

Each worker holds a Node process and can keep a CLI process alive between steps.
Fleet permits 64 workers and 64 connections per provider. It rejects excess work
rather than evicting another agent's idle session. Fleet can retry with backoff.

The worker starts Node once with a fresh command ID. No daemon, detached child
or socket is involved. Each connection carries one request (up to 64 MiB) and
streams previews. Node reads one JSON line at a time and terminates each sequence
of response lines with NUL. The Wasm guest requires a complete response and
successful transport before `ResponseEnd`. Responses are limited to 32 MiB.
A worker serializes its agent's steps and retires after 30 idle seconds. It drops
and cancels the command on retirement, shutdown, transport failure or in-flight
disconnect. Fleet sets no worker lifetime or step deadline. A stuck query can
wait indefinitely. Native, service and transport limits still apply. Fleet handles
retries, not the transport. Cancellation does not prove remote inference stopped.

The adapter disables other built-in tools, ambient settings and MCP discovery, hooks from
settings, memory, automatic compaction, tool search and slash commands. It uses
verbatim composed input and a custom system prompt. These are not security boundaries.
Managed policy and CLI reminders, including environment details, may still apply.
Only compaction sets `maxTurns` (one). Normal queries have no Fleet turn cap.
Reduced retries do **not** guarantee a single HTTP request or bound charges.
The adapter rejects extra visible model streams unless continuing after search,
but cannot undo inference. Incomplete, truncated or unexpected stops are errors,
not completed Fleet turns. Usage sums the step's visible streamed messages,
including cache reads and writes. Context comes from the last message. With
search enabled, the SDK reports internal request usage only in cumulative totals
at end-turn. Fleet adds the difference beyond the main loop then, not while
paused for Fleet tools. These tokens may go uncounted if the query is discarded
or on the first result after a fork, where the starting total is unknown.

Fleet tools use their JSON schemas with an in-process MCP server. Names use Fleet's
alias and `toolkit__alias` rules within 52 characters plus `mcp__fleet__`. Collisions
fail the request. At `message_stop` the assistant blocks identify the entire batch,
including siblings whose callbacks **have not started**. Fleet gets the original
keys, async flags and call IDs. MCP callbacks do not execute tools or acknowledge
proposals. They wait for the **next** Fleet generation with the matching token
and committed results. The worker checks each invocation's ID, name and arguments
and answers by ID, even when Claude invokes the siblings serially. An async-only
batch ends the turn normally. There is no request just to close the callbacks.
A text-only response also requires the SDK's successful end-turn result.

## History and recovery

- A continuation identifies an exact session and last assistant UUID. Local
  transcript writes can lag `message_stop`. Before issuing a token, the worker
  reads back the saved prefix and every new assistant block, with bounded retries.
  It omits the token if it cannot verify the prefix or the served model differs
  from the configured model. This tests process loss, not power loss.
- Even a warm resume validates a digest of the SDK-visible prefix, open batch,
  agent, provider config, model, system prompt, role extensions and tool catalog.
  This relies on trusted storage, not an authenticated transcript. Fleet does not
  expose role identity or private tool configuration to Models. Use a different
  provider identity for incompatible changes outside the visible context.
- Only the exact parked token can advance a live query. Reuse it for a new prompt
  after end-turn or for a complete batch of short, successful single-text results
  (including structured JSON rendered as text). This conservative cutoff of 8,000
  characters avoids relying on native MCP rendering of large, multipart or error
  results. Discard the live query on cancellation or after 30 seconds parked.
  The lease does not run during generation. The adapter sets no MCP callback
  timeout. Claude Code can send progress heartbeats for a Fleet call while
  still streaming sibling calls. These do not complete or cancel the step.
  Native cancellation still closes the query. If a client loses the
  response, an identical request with a continuation can replay the last
  parked step without reopening the gate. There is no durable generation ID.
  Without a parent token, identical input need not
  identify the same step. Those requests, and retries after expiry or restart,
  can repeat inference.
  Only Fleet commits proposals and runs tools. A new proposal for the same action
  is not automatically an idempotent business operation.
- After worker loss or for incompatible input, fork **through the validated UUID**,
  never the latest session tail. This also handles older checkpoints, pending or
  detached calls, errors, media and steering during a batch. Sending steering to a
  held query could fold it into a tool result. Instead supply committed results by
  ID followed by separate user blocks. Missing async results get a nonfinal pending
  marker. Detach output takes the result slot. Later output is labeled data, not a
  second native result. This can reorder results ahead of steering or late data.
  Fork behavior and CLI additions such as reminders are version-sensitive.
- Missing or incompatible continuations, including intervening assistant history,
  request a rebuild from Fleet. Cold input sends readable history as labeled data
  in one composed user message, not genuine historical roles. It omits opaque
  reasoning and provider payloads. New client input follows the history. This is
  lossy, and labels are not a trust boundary. No stored events are changed.
- Compaction requests explicit history and uses a fresh, tool-free summary query
  with the role's instructions. Adjacent history entries share a text block,
  one labeled JSON record per line. Images stay in order. The replacement is a
  readable summary with a final client message retained separately when summarizing
  earlier assistant history. Unreadable checkpoints request recompaction.
- Rebuilding without a foreign checkpoint can expose much more history than the
  last model's token count suggests. Claude Code can reject it **before HTTP**
  with `terminal_reason: blocking_limit` and `api_error: prompt_too_long`.
  An explicit `prompt_too_long` API error or terminal reason maps to `ContextTooLong`.
  Fleet can then compact or, during compaction, trim tool text and eventually omit
  older messages from the summary input. Omitted details may be lost to subsequent
  turns. The original events are unchanged.
- Neither `blocking_limit` nor `invalid_request` alone triggers input reduction.
  For other query failures, check the reported HTTP status and error categories
  when available (for example, `image_error` points to attachments). Counts are
  for top-level blocks in the composed prompt, not cached session history, system
  instructions, nested tool results or the final HTTP body. Text bytes are not
  tokens. The adapter does not log raw provider error text.
- Explicit PNG, JPEG, GIF and WebP attachments use blob metadata and bounded reads
  (3 MiB each, 8 MiB per input, newest messages first). Error outputs, unsupported,
  missing and over-budget media keep references. Bare blob URIs are never fetched.
  This budget excludes previously cached session history.

## Offline checks

```sh
cargo test --locked -p fleet-plugin-claude-code
CLAUDE_BIN=/absolute/path/to/claude fleet-plugin-claude-code/tests/isolated.sh
```

The build needs registry access or cached dependencies. The integration script
needs Python 3, `ip`, `timeout` and Linux user, network and PID namespaces. It
provisions the locked SDK in a disposable private workspace, then runs the real
SDK and CLI with loopback only, a disposable home, a cleared environment, only
Node and Claude on `PATH` and a dummy key.
A synthetic Messages endpoint checks the requests, including the CLI's hosted
search request and result handoff. A separate loopback listener fails the test
if Claude connects to the search result URL. The ignored tests bind a
fixed workspace using the host plugin for files and Fleet's process group runner
for commands. The fixture kills Node after Fleet commits a batch, checks that its
CLI dies too and inspects the restored request. It also checks a step longer than
the idle lease, warm reuse beyond 64 calls, stale bundle replacement,
cancellation, expiry, queue, role changes, usage, compaction and streaming.
Further checks drive the staged module directly. This same-user
fixture is **not** a deployment backend. No live inference, sign-in or cloud is tested.
