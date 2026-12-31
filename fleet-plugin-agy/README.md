# agy models

Fleet wraps **one whole stock Antigravity CLI task**, not a model endpoint. agy owns
inference, its internal loop, native conversation and compaction. Fleet supplies the
UI, role and tools. This is a `Models` component, not a tool, nested tool executor,
agent driver or inference proxy. The adapter uses `agy acp` on stdio, command hooks
and stdio MCP. It never reads model traffic, patches agy or edits native history.

Model lookup needs no workspace. Setup requests `blobs`, private `workers` and
one [provider workspace](../fleet/README.md#provider-workspaces). Select the
backend and its config when reviewing access. A role's `workspaces` grant cannot
enable this. The binding does not install software, isolate a machine or sign in.
Use `oci://ghcr.io/halo-org/fleet-plugin-agy:<commit>` with the full `main` commit
hash matching Fleet. For a local build, `cargo plugins --locked` produces
`target/wasm32-unknown-unknown/release/fleet_plugin_agy.wasm`.

Native slash commands are handled by agy. Fleet ignores native title updates.
agy may send the prompt and attachments, including images, to a separate model
for a title. That extra request is not included in reported prompt usage.

## Provisioning prerequisites

- The component embeds its JavaScript modules and a Python lock helper. Both
  use only standard libraries. No npm, package cache, scripts or supervisor to
  provision. Nothing is downloaded or installed on first use. Node, Python
  and the official CLI are **not** bundled.
  Upgrade Fleet and plugins together: `yield` extends the response stream and
  `turn-end` extends model input in `fleet:providers@0.0.0`. Rust exhaustive
  matches also need updating. No new event or migration. Older readers cannot
  read [compactions retaining turn ends](../fleet/README.md#turn-boundaries-in-model-input).
  Drain old workers before upgrading. Do not reuse an older draft's checkpoints
  that may have lost turn boundaries.
- Grant the existing `blobs` capability for attachments. Only the Wasm model
  instance needs read access, not the worker. No blob writes or agent workspace.
- Grant Fleet private `workers` and bind `workspace-access` for **both** the
  model and its worker to the same fixed trusted environment. Isolate it from
  agent tools, unrelated credentials and untrusted providers. Use only mutually
  trusted roles and callers. A directory or workspace ID alone is not isolation.
  Restrict network access, protect sockets, enforce quotas and
  own retention, cleanup, revocation and draining of the entire process tree.
- Supply Node 24+ (`node`), Python 3.8+ (`python3` with `fcntl` and `ctypes`)
  and a verified, unmodified Linux x64 CLI (`agy` or `antigravity`) on a
  trusted absolute `PATH`. Keep them immutable. Stock
  1.6.1, 1.6.3 and 1.6.4 are tested below. Verify a new build before rollout. The
  runtime checks the protocol and behavior, not a CLI version string.
  Allow `node --input-type=module -e` with the component's bootstrap and relay
  programs in the same writable private root. Do not inherit Node options,
  preload scripts or host secrets. This is code execution, not a sandbox. Use a
  short, executable workspace path without `:` for Unix sockets and local
  durable storage with directory `flock`, fsync and atomic rename (including
  libc and filesystem support for `renameat2` with `RENAME_NOREPLACE`). Node's
  resolved path must fit a Linux shebang (at most 250 bytes, no whitespace).
- Use one Linux PID namespace with `/proc` and a working orphan reaper. The
  backend **must** start the Node owner as a dedicated process group leader,
  support commands without a deadline and provide whole-group cleanup on
  cancellation, timeout, provider loss or revocation, including loss during
  spawn. Descendants must stay in the group. The default host workspace is
  insufficient. Check the chosen backend before deployment and be prepared
  to fence survivors if cleanup fails.
- Provide authorized [native authentication](#native-authentication) separately.
  The worker passes a minimal environment with updates disabled. Review the
  applicable account, usage and integration terms before deployment.
- Treat the runtime and the private environment as trusted with all prompts,
  tool descriptions and results, session state and account material. Never
  prepopulate agent directories or install ambient plugins, MCP servers,
  hooks or instructions. Fleet writes only its own per-agent configuration.
  The profile excludes default components and disables customization
  inheritance, subagent eligibility and shell automation. Its native tool list
  is empty unless the role opts into [web search](#web-search). The worker
  denies command, file and URL operations, disables MCP inheritance by default and
  allows only listed Fleet calls over MCP. See the separate provisioning rules for
  [native callbacks](#native-callbacks). `manage_task` and resource
  helpers can still be declared by stock agy. `PreToolUse` denies them.
  **Hooks can fail open.** Do not rely on the profile, tool list or output
  parsing as a security boundary.

Example provider config (not a grant):

```json
{
  "provider_id": "personal",
  "models": [
    {
      "name": "gemini-3.1-pro",
      "context_window": 200000
    }
  ]
}
```

Choose native ACP `model` values and limits for the account. Use a distinct
stable `provider_id` per provider and change it when changing accounts. A role
selects e.g. `personal:gemini-3.1-pro` with model config `{"thought_level":"high"}`
or `{}` for the native thinking default. These are session options, not flags.
Set `thought_level` explicitly for stable behavior. The offline Gemini fixture
starts with `gemini-3.1-pro` / `low` on 1.6.1 and `gemini-4-neon` / `high` on
1.6.3. Both accept the configured `gemini-3.1-pro` / `high`.

agy manages its own context. Fleet records the reported context size but does
not use it to trigger compaction for agy, even if the role sets a threshold.
The provider's `compaction_threshold` is **deprecated**. Existing integers from
1 through `context_window` are accepted but have no effect. Omit it in new
configs. [Upgrade Fleet and model plugins together](../fleet/README.md#roles)
before removing it from existing configs. Older agy plugins require it.

Fleet can still rebuild a checkpoint during [recovery](#lossy-recovery). This
shortens Fleet history sent to the adapter, not the native session. Without
periodic compaction, recovery may have to read more of the event log.

## Disabled native helpers

In the offline fixture, stock 1.6.1, 1.6.3 and 1.6.4 can declare `manage_task`,
`list_resources` and `read_resource` even with native tools disabled. Fleet
never grants these helpers or exposes MCP resources. `PreToolUse` denies
such calls and directs the model to Fleet tools. agy returns the denial to
the model in its own loop. Fleet emits no tool event or assistant notice for
the denial and does not retry the prompt. A same-name Fleet alias still
requires its own `mcp_fleet_` hook and callback.

Before accepting another tool or completing the turn, Fleet requires the
hook and ACP announcement to match by name, ID and stock input, then the
exact failed ACP update confirming that denial. Success, any other failure,
missing evidence, overlapping tools and other disallowed native calls still
stall the job.

An older `disallowed native tool at tool_call: list_resources` reset records
an unverified announcement, not a hook denial or outcome. Upgrading or
resuming cannot establish what ran. [Check effects, interrupt the stalled
turn and send a new request](#when-recovery-stalls).

### Server restart notices

For a follow-up turn Fleet starts a fresh `agy acp` process and normally
resumes the conversation. Mid-turn steering stays in the running process.
On resume, stock agy can add a `<SYSTEM_MESSAGE>` saying that a server
restart stopped all subagents and background tasks. This concerns only
agy-native tasks. It says nothing about Fleet or MCP work, including Code
Mode tasks and background subagents. Check authoritative read-only status
or receipts before restarting. Never probe with `cancel`. If the outcome
is unclear, ask rather than duplicate work.

We found no supported switch to suppress this notice. Fleet appends the
above guidance to the model's system instructions via ACP
`_meta.antigravity.systemPrompt.append` on both `session/new` and
`session/resume`. A resumed session can retain its original agent profile,
so changing `fleet.md` alone would miss existing conversations. This does
not filter history, change the role or start a new session. The notice is
still visible to the model. Instructions cannot enforce deduplication.

## Web search

Search is off by default. To enable stock agy `search_web`, set the **role's**
`model.config.tools` as below. This example uses a provider named `personal`
that lists Neon:

```json
{
  "model": {
    "name": "personal:gemini-4-neon",
    "config": {
      "thought_level": "high",
      "tools": [{ "type": "web_search" }]
    }
  }
}
```

Omit `tools` or use `[]` to keep search disabled. Other tools, duplicates and
extra fields are rejected. This setting changes the per-agent profile, not
personal settings or ACP session options. It grants no URL access, URL Context,
Maps, shell, file or other native tools. A Fleet alias named `search_web` is
still `mcp_fleet_search_web` and requires the usual hook, MCP and committed
result checks. It neither enables nor handles native search.

agy runs the search inside its own loop. Fleet records `search_web` and the
query as a provider tool call, not a Fleet callback. Concurrent searches
match each `PreToolUse`, ACP announcement and outcome by native call ID and
input. They are reported in completion order. At most 64 searches and 16 MiB
of encoded search IDs and inputs can be outstanding. This does not allow concurrent
Fleet callbacks or mixing one with outstanding searches. Search results and
citations stay in native history unless the model includes them in its answer.
Like the Fleet tool catalog, the opt-in is part of the checkpoint context.
Changing it between turns uses [lossy recovery](#lossy-recovery), not the
old native profile. Changing it during a held callback requires
[verification against Fleet history](#editing-a-role-during-a-fleet-callback).

**This is not a guarantee of hosted execution.** In a loopback Gemini fixture
with stock 1.6.3, agy declared `search_web` as a function on `gemini-4-neon`.
After `PreToolUse`, agy sent the query in a separate
`gemini-3.1-flash-lite:generateContent` request with `tools: [{"googleSearch":{}}]`
and returned the mock summary and citation to the model. The fixture saw no
request for the cited URL. Native OAuth without a login stopped at `session/new`.
We have not verified where search runs or what network access it needs on
OAuth. Treat queries as leaving the worker, restrict egress independently and
allow for extra usage that ACP may not report.

## Native authentication

`agy acp` uses the provider worker's normal absolute `HOME`. Bind the provider
workspace to a trusted environment where [ACP can already use the native login](https://antigravity.google/docs/cli/acp/#quick-start).
No Fleet login configuration is needed. Fleet requires ACP to advertise
`oauth-personal` but does not sign in, read or copy credentials. Without a
usable login, `session/new` can fail before prompt delivery.

Fleet passes `--cli_dir_name` relative to `$HOME/.gemini/antigravity-cli` to
keep settings and logs in each provider/agent directory without moving the
login. Fleet writes `settings.json` there and puts the role prompt (`fleet.md`)
and hooks (`guard.json`) in `work/.agents/agents`. The CLI process and ACP
session use that agent's `work` directory. Fleet keeps separate session IDs
and journals and does not edit personal settings or profiles.

Trust all processes and callers in this environment with the account and all
conversations. Use one agy worker root and an initialized home without
conflicting customizations. Stock agy owns login refresh, conversations,
indexes and other shared state. Fleet does not coordinate account writes.
Drain workers before changing the CLI or account. Native history stays in
the original home. Fleet does not migrate sessions from another home.

### Native callbacks

**Off by default.** Set `"native_callbacks": true` on the **provider**, not a
role, only after validating login, isolation and access in a disposable
provider environment. The worker verifies the Linux x64 1.6.4 executable
against the digest in the offline launcher on first use. Keep that path and
binary immutable. The option changes the checkpoint context. Drain first and
change it between completed turns. A context change can require lossy recovery.
No change to core, WIT, grants, tool policy or stored Fleet history.

- The default sends Fleet MCP through ACP. On the tested CLI it can time out
  at 180 seconds. Progress notifications did not prevent cancellation. The
  opt-in sets `timeoutSeconds: 3600` on the private stdio server. This gives
  every exposed Fleet tool a one-hour foreground wait, with `eager: true`
  and `background: "off"`. No ACP servers or eager hint.
- The MCP wait starts before the tool runs and includes result delivery.
  It does not extend tool or workspace limits. A command with its own
  one-hour deadline can outlast the callback. Leave time for startup and
  delivery or use a background task. An MCP timeout does not cancel Fleet work.
- This requires **MCP inheritance**. Stock can launch arbitrary workspace
  servers before a hook can deny a tool. Do not point agy at an agent's
  actual workspace. The worker creates `<key>/native` from scratch, with
  `work/.agents/agents` and a private `--gemini-dir` at `.gemini`. The path
  must stay stable on resume. Before reuse it moves any stale tree aside
  under `retired-*` without loading it. A cleanup warning after exit does
  not change the delivery outcome. Protect and clean up private remnants
  after draining. No concurrent writers. Use only trusted, clean
  ancestor directories. `inheritCustomizations` and default customizations
  remain off. `.gemini/config/.migrated` is important: without it 1.6.4
  imported and launched a legacy personal MCP server in an offline test.
  This is version-specific behavior, not a sandbox.
- Use a canonical absolute HOME, separate from the agent directory. Keep
  the worker root outside `$HOME/.gemini`. `--app-data-dir` points back to
  the original `$HOME/.gemini/antigravity-cli`, with the same `--cli_dir_name`
  for settings and logs. Fleet does not copy credentials. The offline test
  exercises unauthenticated startup and shared conversation storage, **not**
  successful OAuth or refresh. If a login or isolation check fails, do not
  enable this mode. Never copy tokens into the disposable tree.

## Worker lifecycle

The first generation connects to one provider-private Wasm worker. It starts a
workspace child, sends the embedded sources over stdin and keeps the pipe open.
Before staging, the bootstrap runs `python3 -I -S -c` to take a nonblocking
exclusive `flock` on the open workspace directory. Node keeps the same open
file description until exit and passes it to every `agy acp` child. The kernel
releases the lock on last close, including after `SIGKILL`.

A grandchild can close inherited descriptors. Under the lock, the helper also
requires the **entire** previous process group to be gone (`killpg` with
signal zero), not just its leader. It records the namespace and group in a
versioned subdirectory of `agy.lock` by atomic rename. First publication never
replaces an existing path. The directory stays in place to exclude older
workers. An unreaped child or reused group number can block admission, never
justify taking ownership or killing that group. There is no lease or expiry.

The bootstrap publishes a private `fleet-agy-<sha256>` directory by rename and checks
its exact contents, owner, modes and file types before import, including on
reuse. The directory holds only replaceable code. Journals and per-agent
directories stay in the root across upgrades.
Do not allow other writers. Verification is not protection against a concurrent
attacker. After draining, stale or damaged code directories can be removed.

The stock CLI launches command hooks via `sh -c`. Its private `PATH` contains
only the staged directory. The one executable there, `sh`, is a Node entrypoint
for exactly `-c fleet-hook`. It rejects other commands. It is not a shell and
never evaluates command text. MCP uses Node directly. The Node shebang is
part of the checked bundle and its digest.

Only after the Node worker is listening does the Wasm worker hand out its
random socket name to generations. A new incarnation gets a different name.
Old socket files after a crash do not grant ownership or prevent restart.

Drain before replacement. On a provider edit or plugin upgrade, Fleet closes
old worker admission and waits for up to five seconds of cleanup before
publishing the replacement. During that window new connections can fail with
`worker provider is shutting down`. The wait does not prove remote exit.
Stdin EOF, `SIGTERM`, `SIGINT` or `SIGHUP` stops the listening worker, closes
its connections and kills and waits for agy.
The bundled MCP and hook relays exit on socket EOF. Cleanup is best effort.
[Sprites](../fleet-plugin-sprites/README.md#commands) can lose the transport
without stopping the command. Its supervisor can also send `SIGKILL` on
cancellation or exec parent loss, and leader exit need not stop descendants.
A replacement may see contention while the old group drains. **Retry after
it exits. Do not remove the versioned lock.**

See [worker diagnostics](RECOVERY.md#diagnosing-worker-loss) and
[rollout precautions](RECOVERY.md#rollout) before upgrading.

### Upgrading from a legacy lock

An empty `agy.lock` directory can mean either a live legacy worker or a crash.
It cannot be safely reclaimed automatically. A regular file, symlink, unknown
layout or different PID namespace also blocks startup. This is local exclusion,
not coordination across machines, namespaces, snapshots or detached processes.

1. Disable launches and retire older versions. Fence the old environment,
   including pending execs, and verify all owners and descendants are gone.
   An empty exec list, a missing leader or the age of a lock is not proof.
   Fence before moving or restoring state too.
2. Only for a confirmed **empty legacy directory**, run `rmdir agy.lock` in
   the private root after fencing. For other unexpected paths investigate and
   preserve them for manual migration. Never recursively delete the lock or
   reset the workspace. Keep the native home, per-agent directories and
   journals together.
3. Reopen with the new worker. Admission does not recover a held RPC or
   authorize replay of uncertain deliveries. [Reconcile lost callbacks and
   in-flight journals](#steering-and-recovery). Changes in numeric formatting
   in a schema may cause a context mismatch on upgrade.

## Generation boundaries

`Yield` ends the stream, not the turn. It requests ordinary reconciliation
with `ends_turn = false`. Synchronous calls still block, async calls do not.
Steering, interrupts, compaction and role changes can intervene. There is no
new yield budget. A non-progressing provider can starve queued input.

1. Each `generate` spawns one relay through workspace children. It sends
   one request and streams newline-delimited frames. A successful exit and a
   complete terminal frame are both required. The worker outlives the relay and
   generation instance. It requires the Antigravity ACP server, protocol 1,
   session resume, turn usage and support for appending system instructions.
   With empty client capabilities, it opens `session/new` or `session/resume`,
   then reapplies and verifies the
   model and optional thinking level with `session/set_config_option`.
   It grants no ACP permission requests. **Before the first `session/prompt`**, it saves the
   conversation ID and pending input. Fleet receives a `Yield` with the actual
   session ID as opaque output and a fresh continuation. This makes the new
   session recoverable even with no tool calls. An empty delta can now start
   the task. A lost unsubmitted job can resume that same session.
   Failed launches before prompt delivery can retry. A changed first request
   with no token can supersede an unsubmitted `ready` and gets a new session.
   Once prompt or result delivery begins, even a CLI error may leave effects.
2. Only visible synchronous tools from `ModelContext` are advertised. Names use
   Fleet alias and `kit__alias` rules. By default each session supplies one stdio MCP
   server when tools are available and sets `eagerMcpServers: ["fleet"]`.
   The worker waits until it replies to `tools/list`. ACP does not confirm
   that agy has installed the declarations. Each schema becomes a function
   `mcp_fleet_<name>`, not a second copy in the prompt. agy reserves the
   top-level string `toolSummary`; conflicting schemas are rejected. The
   wildcard `PreToolUse` hook and ACP announcement must agree on native ID,
   name and input. Hook model labels can differ from ACP model IDs, so
   require the selected family and the same root label throughout. The
   actual MCP `tools/call` must match the root session,
   allowlist and arguments after agy removes only that summary. The adapter
   **holds the RPC** and yields a `ToolCall` with a unique Fleet ID. The
   runtime appends, prepares, executes and stores its output. No callback can
   directly execute a Fleet tool.
3. Only a new generation with the matching token and committed result can answer
   the pending RPC. Text, inline images and `isError` stay in the MCP result.
   Empty or image-only content also gets structured JSON when available.
   No provisional responses or success on transport failure. A detach can
   fill the slot once. A late result cannot be delivered to that slot again.
   Async tools are not exposed: a generation may precede their results,
   waiting inside it can deadlock, and agy needs an actual RPC reply.
   The native outcome must match the result's error flag. MCP has no shared
   native call ID. Multiple calls from one inference work when agy dispatches
   them serially. An overlapping Fleet call can stop the task even after an
   earlier commit.
4. Reasoning and text stream as separate Fleet blocks. The final response or
   yield commits only this segment. Usage is the difference between cumulative
   ACP prompt snapshots, not the sum of snapshots and the terminal total.
   Input includes cache reads and writes, output includes thinking. Context is
   the last turn gauge. Missing counters default to zero. Timing relative to
   tool announcements can affect attribution. This is not a billing ledger.
5. One outstanding prompt per process. Require `end_turn`, clean exit and a
   matching idle root `Stop` hook with `terminationReason: NO_TOOL_CALL`.
   `ERROR` or incomplete evidence after delivery stalls the agent unless
   the worker can establish [transport loss](#lost-generations).
   agy can stream warnings as ordinary text.
   Neither text nor usage determines success. A normal Stop can complete without text and
   cannot prove a complete upstream stream or distinguish discarded attempts.

## Media

Only typed attachments trigger bounded blob reads. Filenames and bare URIs
are never fetched. The adapter checks type, size, actual read length and ACP
capabilities. It keeps `fleet://blob/<id>` markers in the joined text and sends
media in order after it. agy groups text ahead of media. `image/*` resolves
from metadata. PNG, JPEG, GIF and WebP use ACP `image`, WAV, MP3 and M4A use
`audio`, and MP4 video uses an embedded `resource` with the blob URI as label.
Fleet events retain references. The private ready journal contains base64 until
submission and agy can persist uploads, include private paths in metadata and
send media again with history.

- Limit: 10 MiB decoded per prompt, counting repeats, within a 16 MiB encoded
  request. Stock 1.6.1 rejected over 20 MiB per item or 30 MiB combined in
  probes. Admission does not guarantee delivery. agy can resize or re-encode
  images, truncate text and omit media during native compaction.
- Successful tool results can carry one image up to 10 KiB on the held MCP
  reply. Larger images reached MCP but silently disappeared from inference
  in 1.6.1 probes. Reject them, unsupported types, inaccessible or mismatched
  data, media in tool errors and live media steering rather than falling back
  to paths or references. An unsupported **committed** tool result stalls
  the agent. Retrying cannot shrink it. Reconcile the call and switch to a
  compatible provider rather than re-executing the tool.

## Steering and recovery

The ordered, committed suffix after the checkpoint determines what is live. The adapter
never reads the queue or infers interruption from the text or status of a tool
result. The first turn end closes the checkpoint's turn. Only input after
the last turn end belongs to the new prompt.

Fleet can consume a message from a tool before its result, for example a
queued Code Mode `agent.send` to the same agent. A detached call can finish
after an interrupt or normal completion, or while agy holds another callback.
The Fleet server [wraps the result as a tool message](../fleet/README.md#message-origins)
when the detach is visible. Raw results can also arrive, for example from
an earlier async call or when compaction hid a detach.

Only the matching final result or detach can answer a held callback. It
need not be the first input. Pending messages immediately before their own
final callback result stay in that reply. Other tool messages and verified
background results travel in order as untrusted JSON, never as client
steering or extra callback replies. At `ready` they join the pending prompt.
At a callback they accompany the actual reply. After normal completion or a
[verified interruption](#when-recovery-stalls) they can start a prompt alone
or alongside client input. Raw background results include call ID, text
blocks, error flag and any structured output. For wrapped messages agy
receives only the ID and supplied blocks. Both forms require text blocks.
Unsupported attachments still stall.

- **No boundary:** client text after a `ready` checkpoint or a matching held
  result automatically steers the active turn. The next root `PreInvocation`
  gets the messages in order as `injectSteps` with `userMessage`. No second
  prompt races inference. This checks local handoff, not obedience or
  exactly-once delivery. No steering during an in-flight inference.
- **Completed:** resume or [checkpoint](RECOVERY.md#completed-follow-ups)
  before a follow-up, including across worker restarts. A verified
  [prompt edit or tool addition](#editing-the-system-prompt-or-tools-between-turns) can fork
  instead. Queued messages wait for Fleet to consume them.
- **Tool requested:** Fleet ends the turn without running agy. On the next
  inference, answer the matching held callback with the committed result and
  an explicit turn boundary. New client text uses live steering. Tool notices
  remain untrusted data. A verified [lost callback](#lost-fleet-callbacks) can
  fork for a fresh text wakeup. Otherwise on loss or new client media, ask
  for Fleet history and checkpoint a new session with a
  bounded record of the completed task, not instructions to continue it.
  Historical tool images can be omitted. A subsequent interruption or a
  completed turn at another provider retires the matching callback instead.
- **Interrupted:** on the next generation, check the checkpoint and any held
  call ID, retire the old job without submitting its pending prompt or
  answering the callback, and checkpoint a fresh `session/new` before
  submitting the new prompt. Even a successful tool result before the
  boundary stays in Fleet. The replacement gets a bounded Fleet transcript,
  not native history. This does not undo tool effects.
  Only the checkpoint turn can identify its held call. A final result after
  a visible detach is not another callback. Tool messages and results from
  intervening interrupted turns are omitted, even after multiple interrupts.
  Ambiguous results still stall.
  The worker receives no immediate cancellation signal: without another
  generation a job may remain until shutdown. If the held RPC has been lost,
  [check effects before starting over](#when-recovery-stalls).
  Before delivery, a changed request can supersede an unsubmitted replacement
  only for the same interrupted token and call.
- The per-agent/provider journal contains sensitive data. It records intent
  before delivery and caches only the last exact response. Native resume requires
  matching provider, agent, model, system prompt, role extensions, supported tool
  catalog, thinking option and current token.
  An exact repeat returns the cached response, including the same Fleet call
  ID even if the RPC has gone away. Fleet rejects a second append of that ID.
  Stale or conflicting requests still stall (`Other`, `Recovery::Never`).
  A lost response is not a rollback.
  Keep the native home, agent directory and journal together. Losing the agent
  directory and journal before the first Fleet commit cannot be distinguished
  from a new session.
- After worker loss, [regenerate missing output](#lost-generations) on a
  matching retry. Never resume the uncertain session or resend its RPC.
  A cold native session may say canceled even after a successful write.
  Dropping a stream does not cancel a job.
- `incomplete agy response` means the relay exited successfully without a
  terminal frame, even if it sent previews. Fleet retries with backoff so
  the worker can check the journal. This is not permission to repeat a native
  prompt or tool result. If a chat is still stalled on this error, check for
  effects, then [resume](../fleet/README.md#stalled-agents) without changing
  the request. The same applies to an [older interrupted generation](#lost-generations).
- The worker allows 30 seconds to receive the request and 60 seconds for native
  startup. Fleet sets no deadline for a job, generation or relay. A hung step
  can block even a replacement after an interrupt: requests for the same agent
  run serially. An abandoned callback can keep the CLI alive until shutdown.
  Native, service and transport limits still apply. Relay output is limited to 32 MiB
  per pipe and worker input lines to 16 MiB. JSON numbers outside JavaScript's
  safe integer range are rejected, including in tool schemas and native events.
  There is no exactly-once billing or effect guarantee.
- A turn end alone does not resolve a lost delivery. Keep the journal and
  native home intact. Do not delete files to force another attempt. For a
  [context edit during a callback](#editing-a-role-during-a-fleet-callback),
  verify the committed call before continuing. For an unsupported late
  result, switch providers after reconciling effects.

## Editing the system prompt or tools between turns

For **pinned 1.6.4 with native callbacks, `gemini-4-neon`, explicit `xhigh`
and web search enabled**, changing just the system prompt **or** adding visible
Fleet tools can keep native history. This is automatic within that opt-in.
On this build a resume or load of the original session can keep the old
profile. Appending instructions does not replace it. Fork directly from the
completed session under the new profile, then load the child. Do not resume
the source first.

- Require the committed segment token immediately followed by a completed
  Fleet boundary, confirmed delivery, clean native completion and no held
  call, live job, missed input or intervening interrupt. Keep the full scope
  digest and exact request. For a prompt edit a separate digest excludes
  **only** the system prompt, not the catalog or its indices.
- For tool additions, separately bind all non-tool context **including the
  system prompt** and the ordered fingerprints of visible tools. Each covers
  the Fleet key, MCP name, description and input schema, not the positional
  index. Require at least one insertion and every previous tool unchanged
  and in order. No removal, reordering, mutation, index-only change or mixed
  prompt and catalog edit. Conflicting names or keys are ambiguous. Async
  tools are not exposed. Inserting `cube` before `square` can move `square`
  from index 0 to 1. Only new proposals passing the live guards can produce
  Fleet calls, using the **current** catalog and indices. Edits during a callback
  use the [held-call rules](#editing-a-role-during-a-fleet-callback).
- Record a rolling digest of user text, visible answers, text MCP calls and
  native replies (including a distinct failed status), and completed searches
  (IDs and inputs). Match text across ACP chunk boundaries. agy may
  truncate a large MCP reply. Bind
  the text agy retained, not the original Fleet output. Require the same
  sequence on load. Replay produces no Fleet outputs, MCP calls or
  searches. Remember replayed IDs. The digest does not cover reasoning,
  search results or citations. ACP cannot prove what inference saw or what
  native compaction retained. A new model proposal with a new ID can still
  repeat work. Native history can include private results and earlier
  instructions in messages. Neither edit is a privacy reset. Consider what
  a newly available tool could do with that history before granting access.
- Save the child against the source proof, target scope and exact request
  before load. Retry on that child. Yield `ready` before submission and
  recheck replay on cold load. Another prompt edit or further insertions at
  `ready` fork again from the original completion, not the unsubmitted child.
  Stay with the same kind of edit. Additions must preserve the pending catalog
  too. A divergent retry of a pending load, a conflicting receipt, an
  incompatible fork checkpoint or mismatched replay stalls. An interruption
  with a verified checkpoint can retire an unsubmitted child after a failed
  load. A crash before recording a child can leave an unprompted orphan.
- With no evidence, use [lossy recovery](#lossy-recovery) on an edit. This
  includes older untracked sessions, media, denied helpers, unverified
  callback prefixes and sessions without a visible final answer. Unchanged
  native resume cannot reconstruct an untracked prefix. Older prompt-only proofs still work
  for prompt edits but cannot prove additions. Other configurations and edits
  retain the existing recovery rules. No migration or history rewrite.

Drain workers and update the agy plugin in place. Preserve the account, home,
private workspace, journals and delivery receipts. Finish or reconcile active
forks before rollback or changing the opt-in. Verify the pinned loopback case
and provider isolation before rollout. No new permissions are needed.

## Lossy recovery

Prefer native continuity. After an interruption, an incompatible change of context between
turns (including enabling or disabling web search), or stock agy's specific
`session/resume` failure to read the session, open a new session with Fleet
context. An unsubmitted `ready` already has its pending input in the journal.
Use that instead of quoting it again. Never retry a `session/prompt` error,
authentication failure or generic ACP error this way. When a completed
session resumes past intervening interrupted input, quote just the text
the session missed.

Replacement checkpoints yield only the opaque session ID, just like the
first checkpoint. Recovery adds no assistant text to the conversation.
The first prompt quotes available client and assistant text or a readable
summary as untrusted JSON, with interruption and tool activity markers.
It excludes reasoning, opaque state, tool arguments, results, tool-origin
messages and attachments. Keep at most 4 KiB per block plus an ellipsis and
32 KiB of history, shown in conversation order. At an agy tool call, reserve
space for client text from the active turn before filling the remaining
space with the newest context. Otherwise select newest first.
If combined text would exceed 128 KiB, progressively drop older lines and
shorten the last excerpt **before delivery**. With no usable excerpt, send
a short safety instruction to agy instead. Always keep the current
request intact and include it once, even if it alone exceeds the excerpt
budget. Normal input and attachment limits still apply.

These are byte limits, not token or delivery guarantees. Labels are not
native role separation, prompt injection protection or secret redaction.
Visible messages and summaries can contain sensitive data. Native commands
may not work after a history prefix. See [title generation](#title-generation).

New segments also record their checkpoint as opaque output. For compaction,
`InvalidContinuation` asks Fleet for history including this output. Keep the
checkpoint and a readable bounded transcript, leaving the subsequent results,
boundaries and other input intact. A held call ID identifies its compaction
so an interrupted result can still be checked without the native journal.
Rebuild older compactions that lack that ID. When identifying a late result
or tool message needs an earlier detach or async call, keep the Fleet input
intact. Shortening just the prefix before that call can lose another result's
origin or an interrupted session anchor. Each raw late result needs its own
outstanding async call or detach. A tool message, its text or a different
call ID is not proof. When a continuation or compaction obscures that
evidence, ask Fleet for more history before delivery. Unknown, duplicate and
ambiguous results in the live input still stall with full history.

A late result may also cause Fleet to omit the latest continuation. If a late
result arrives at `ready`, the session ID must match the unsubmitted journal
and the context must still match. The journal can retain the ready token to
request the same history on retry. The token alone cannot authorize delivery
or return a cached answer. For an interrupted `ready` or a reset at `ready`,
the interrupted session ID can identify the checkpoint in the journal.

Compaction shortens Fleet input, not native context. No custom summarization
or changes to stored messages. When switching
back from another provider, a matching earlier completed agy checkpoint can
verify the journal, but the new session must include the intervening Fleet
conversation. An unverified earlier session is not safe to replace.

For older checkpoints, use the native token if possible. `InvalidContinuation`
requests the omitted prefix. `InvalidCompaction` can request a rebuild and
recompaction from the original events behind an opaque checkpoint. Bind a
legacy rebuild against an existing journal to the validated live request.
There is no repair of a native session that successfully resumes but has
already lost context.

If the old journal is absent, new input after a turn boundary can
still start fresh without resuming the old task. Keep the journal and its
separate `<key>.delivery` file together. Before submission the worker records
`pending` there. A held call stays pending. A safe checkpoint records only
the digest of its token. If the journal disappears, a pending or mismatched
receipt blocks replay. Old deployments have no such receipt. Loss of both
files can erase evidence of a delivery.

### Delivery and retries

The journal can be one step ahead of Fleet. Before `session/prompt` or an
MCP reply, save the **input** checkpoint, call ID if any, boundary and minimum
interrupt count for a replacement. Keep that evidence with the output until
Fleet advances. An interrupt already in the request does not count again.

| Last durable state | Exact retry | Interrupt at the input checkpoint |
| --- | --- | --- |
| `ready`, no submission | Return the same checkpoint. Once committed, submit the saved input, reattaching a stopped job if needed. | Retire the unsubmitted job. |
| Delivery in flight, worker or transport lost | Use a verified sibling if protected, otherwise regenerate from Fleet. | No retry needed before interrupting. |
| Reset after delivery | Report the same failure except for [matching legacy resets](#lost-generations). | Do not resume the uncertain session. |
| Segment not committed by Fleet | Return the cached answer or identical call, not another inference. | Discard the uncommitted output, even a newly held callback. |

For a replacement after delivery, verify the journal against the checkpoint
Fleet actually committed, **not** the undelivered response. An explicit
interrupt and new input can still start a different task. Do not
answer a discarded call or reuse the uncertain session. If Fleet committed
the output instead, its token selects normal continuation. A closed ACP
output or dead process before a callback reply follows [lost callback
recovery](#lost-fleet-callbacks), not the uncertain-delivery path.

### Lost generations

**Already stalled during an upgrade?** Check the worker shutdown, Fleet events
and tool receipts for effects. Drain the old worker and install the updated
agy plugin with the same private workspace, journal, `.delivery` file,
account, role and tools. For these legacy resets, [Resume](../fleet/README.md#stalled-agents)
once, unchanged. Do not interrupt, resend the prompt, repeat the tool or edit files.

- `interrupted agy generation, delivery uncertain` after losing the worker.
- `agy delivery uncertain` **only** for the old callback reset with a pending
  receipt, an `agy:` segment token, a matching committed Fleet call and result,
  and no intervening interrupt. Not a first prompt, follow-up, or arbitrary
  native failure. The old journal cannot prove shutdown caused the error or
  exclude unrecorded native activity. If effects are in doubt, reconcile them
  before resuming.

New shutdowns, native termination by `SIGKILL`, `SIGTERM`, `SIGINT` or
`SIGHUP` during inference, and broken pipes leave the delivery intent intact
unless there is evidence of a native failure. A disconnected relay or a
retry frame uses Fleet's existing backoff. No local resend. Allow two fresh
sessions without a segment. Another loss exhausts automatic recovery and
requires [reconciliation and an interrupt](#when-recovery-stalls). Resume
cannot reset that limit: the worker cannot distinguish it from an automatic
retry after a dropped stall response.

The old worker recorded intent to send a prompt or MCP result but no model response.
It may have written a reset on retry. Neither state proves whether the native
write succeeded. On an exact match, request omitted Fleet history and open a
fresh session. Yield its opaque checkpoint before submitting anything. If
that yield is lost, the same retry gets the same checkpoint. There is no
assistant message or turn boundary for the loss.

- At `ready`, even an empty continuation delta can mean the original task is
  still live. Verify the opaque session ID and recover the input before the
  yield, not just a truncated history excerpt. Keep this input through
  recompaction. At a completed checkpoint use the live follow-up instead.
- After a committed Fleet call, use the [lost callback prompt](#lost-fleet-callbacks),
  not another callback reply or the original request as a new task. Rebuild
  older compactions that hide whether client input belongs to the active
  turn. Keep active calls intact during recompaction and pass subsequent
  tool notifications as untrusted data, separate from client instructions.

Generating again can repeat inference and read-only web searches. A native
MCP request cannot run a Fleet tool. Only Fleet can commit a call and execute
it, and sending its stored result is not another execution. This is **not**
exactly-once inference, billing or effects: a model can still propose a similar
call with a new ID. Recovery cannot observe native activity lost before the
worker saw or journaled it. Older workers did not record outstanding native
denials. Keep the environment isolated as described above.

The pending receipt, request, scope, checkpoint, call and interrupt count
must agree. Changed live input is not an exact retry. New resets preserve
whether a native tool was unverified. A denial without proof, a protocol
violation, an ordinary CLI error, an unclassified failure or a missing
journal does not authorize regeneration.

### When recovery stalls

If there is no safe prompt to submit, report a Fleet model error (`Other`,
`Recovery::Never`). This includes a missing active checkpoint with no known
callback or result. If an unsubmitted session keeps disappearing, allow one
replacement, then stall rather than yielding forever.

Once prompt or result delivery starts, a native failure other than transport
loss (including an unverified tool denial) retires the job and journals a reset. An exact retry reports the
same error without repeating delivery. Tool errors use fixed labels, not
arbitrary names, IDs or arguments. Fleet commits neither partial previews
nor a response or turn end for the failure.

After checking for effects, **interrupt the stalled turn**. New input can
arrive with the interrupt or afterwards. Resuming, steering or queuing alone
does not start a new turn. The worker checks the last committed checkpoint,
any call ID and a new interruption since the failure before opening a fresh
session. If another provider answered in between, agy keeps that interruption
and the earlier checkpoint (or the session ID for `ready`) through compaction.
The worker must still match them to any surviving journal. Earlier input can appear as
quoted context, not as the live request.

After a verified interruption, a queued tool notification can start the
new turn by itself. Only messages after the last boundary are live. Send
the notification as untrusted data, not client steering or permission to
resume the old task. The notification cannot substitute for the interruption
or answer a held callback. No extra client message is required.

If an older adapter stalled on `expected a new turn after agy reset` or
`agy cannot deliver late or unmatched tool output` **after** the required
interrupt, check effects and [resume the stalled agent](../fleet/README.md#stalled-agents)
with the updated adapter and unchanged request. Do not repeat the tool,
delete the journal or interrupt again just to clear a late result.

After moving agy to a fresh Sprite, fence the old worker and check Fleet
history and tool-side receipts for effects. If the journal is missing or the
old callback is gone, **interrupt the agent** before continuing. Fleet
supplies the available history as quoted context. The worker checkpoints
a fresh session before submitting the new input. It does not answer the old
callback, submit its result or replay the old prompt. A surviving callback
journal must match the checkpoint and call ID. A context change needs the
additional evidence below. A pending or
mismatched delivery receipt without a journal still blocks recovery.

Older in-flight journals and cached segments lack the input checkpoint.
Drain the old worker before upgrading. Resume **without changing the
request** to bind an exact retry or retrieve the cached segment.
Without a stored count, an interrupt can make even identical input ambiguous.
If the request already changed, the old digest alone cannot prove which
checkpoint to retire. An inconsistent journal, unmatched result or divergent
retry still requires reconciliation. Do not remove a journal to force
recovery: absent evidence cannot prove non-delivery.

### Editing a role during a Fleet callback

Fleet reloads the role and tools between generations. The agy adapter uses
that system prompt verbatim. An edit, even to whitespace, changes the session
context. A string `fleet.title` in role extensions is cosmetic and excluded
from new scope digests. For an upgrade, leave the role (including its title)
unchanged through the first new segment. Where the request budget permits,
the worker can verify an older scope and retry against the original role
serialization. It cannot infer a previous title or reconstruct an untracked
prefix. Other role extensions, the model, thinking level, web search and the
ordered tool catalog, including descriptions and schemas, still matter.

For the same pinned profile and single-kind edits as between turns, a new
callback proof can also bind the **original** catalog and prompt compatibility,
transcript up to the held call, and native announcement. Verify Fleet history
as below, retire the old process even if still connected, then require exact
prefix replay and the failed tail under current permissions. This includes
an edit with a successful tool-ended result and fresh text input. A successful
fork uses one correction and can itself support subsequent edits. Do not
infer a lost prefix from a legacy journal, or fork for mixed edits, tool
removals or other permission changes. Use the verified fresh handoff where
possible. Conflicting evidence still stalls.

With a committed call and result or detach, request the missing Fleet history
and verify the pending receipt, segment token, preceding request and checkpoint,
interrupt count, call ID, tool key and full arguments. The journal has no result
before Fleet supplies one. Bind that result and accompanying messages across
the history request. Never answer the old callback. Retire the job, if still
live, and use the [lost callback prompt](#lost-fleet-callbacks) in a new session
with **current** instructions and permissions. An explicit interruption instead
starts only the new work, without quoting the receipt.

New callback journals bind the key to the request and segment. The tool can
move in the catalog. Continuing the task still requires its key to be offered
synchronously. The old index does not authorize another tool. Missing or
ambiguous history, a prior input requiring historical attachments, or a
conflicting retry can still prevent verification. The previous request is
verification data only, not another prompt. Worker input limits still apply.

**Already stalled on `agy context changed during a held callback` at `2126400`?**
Check Fleet events and tool receipts for effects. Drain the old worker and
upgrade the agy plugin in place. Keep the account, provider ID, private
workspace, agent directory (including `fleet.md`), journal and pending
`.delivery` file together. Keep the intended new prompt. [Resume](../fleet/README.md#stalled-agents)
once without sending input or interrupting. Do not replay the tool or edit files.

That version saved only the tool index. Use the saved profile and historical
model to reproduce the old context and input request digests **before** checking
the index. Never load the old prompt or search policy into the new job. This
requires an intact profile, the original catalog, role extensions and thinking
setting, and a reproducible continuation request. If verification fails, stop
and reconcile the discrepancy. Do not restore revoked permissions to force a
retry.

### Lost Fleet callbacks

The held RPC lives in the worker, CLI and MCP connection, not the journal.
If it disappears before the worker delivers a result, a matching Fleet
checkpoint, context and committed call result let the task continue. With no
turn boundary or a successful, non-detached text result ending the turn
with fresh text input, request Fleet history via `InvalidContinuation` if needed,
then checkpoint a fresh session before prompting it. Keep the cached call
until the replacement is ready. Never retry the tool. By default do not
resume a native session that may report it as canceled.

With [native callbacks](#native-callbacks), first try to keep actual native
history after a verified loss. This is not a rollback or an arbitrary cut in
history. The old job must be closed and the CLI reaped, or the next owner
must pass the workspace lock and process group check. The worker serializes
generations per agent. Require the same context and session, pending delivery
receipt, matching native announcement, committed Fleet call, token, tool,
arguments, prior input and bound result and messages. Never branch across
an interrupt or uncertain delivery. Only the verified edits above can
change context. Missing optional lineage,
older checkpoints and unsupported fork capability use the fresh handoff
below. Conflicting evidence stalls.

With [web search](#web-search) enabled, only `gemini-4-neon` with explicit
`thought_level: "xhigh"` is eligible on the pinned CLI. For example, with a
provider registered as `agy`, use `agy:gemini-4-neon` and
`{"thought_level":"xhigh","tools":[{"type":"web_search"}]}`. The role name
is not a grant. Other search-enabled configurations use the fresh handoff.
Without search the model and thinking level restrictions above do not apply.

A search that **failed during live execution** can remain in the native
session across ordinary resumes. Remember that outcome and bind it to
subsequent callback proofs. On callback loss use the fresh Fleet handoff
instead of forking a session known to contain a failed search. This loses
native context and the fork's identical-call guard. It does not resend the
call. Never infer a live failure from a replay error. Older journals do not
distinguish failed searches. If `unverified agy search history` has already
stalled a fork, [check effects and interrupt the turn](#when-recovery-stalls)
before sending a new request. Preserve the journal and delivery receipt.

1. `session/fork` must return a different session ID. Save that ID against
   the held call before `session/load` so a failed load can retry on the same
   child. A crash before saving the ID can leave an unprompted orphan. Check
   the child via `session/load` before promoting it. Require a unique failed tail matching
   the held native ID, name and full input, with no output or the stock MCP
   timeout, no subsequent activity and matching model settings. Replay is
   local verification only. Do not forward replayed events to Fleet. Save a
   `ready` checkpoint before prompting. If the worker dies at `ready`, load
   and check that child again. Never reattach or answer the lost connection.
2. The native cancellation remains. Send a fixed starter and a single explicit
   Fleet correction via `PreInvocation`, with native and Fleet IDs, bounded
   untrusted receipt and any subsequent input, not another transcript. Require
   its exact ACP echo before accepting model output or yielding another call.
   Reject duplicate native IDs in the loaded history or running job, and an
   immediate retry of the lost tool with identical arguments even with a new
   ID. Hooks can fail open; this gates Fleet effects, not native inference.
   A legitimate identical poll or `tools.yield()` script can stall. For a
   lost tool-ended callback the correction explicitly closes the earlier
   turn and separates the wakeup. Respond to the new input instead of
   rerunning that script. Do not disguise a retry by rewriting it. Different
   requests, later proposals and model obedience cannot be deduplicated by
   these checks.
3. A prior native search can remain in the fork. Require each replayed
   `search_web` to be a completed search with matching valid inputs before
   the failed tail. Bind each search from the held segment to its ID, query
   and optional domain in the callback and fork proofs. Require all of them
   on load, including a cold reopen. Earlier searches may also be present.
   Remember their IDs but do not dispatch them, report them again or treat
   them as Fleet callbacks. A failed or unfinished search in replay
   stalls recovery. Unlike Fleet calls, agy can run a search directly after
   `PreToolUse`. Reject a search hook before the correction echo or with a
   reused ID. A new search does not lift the identical retry check on the
   first inference that requests a Fleet tool. This does not prevent a model
   from proposing the same query with a new ID. Search egress and hook
   limitations still apply.
4. `session/load` is not proof that native history is complete or that a
   model saw the correction. It does not verify search results, citations
   or the presence of searches from earlier segments. A missing child,
   unverified tail, changed context at a fork checkpoint or uncertain
   protocol evidence can require reconciliation. Do not roll back the
   plugin with active forks. Drain, reconcile effects and finish or interrupt
   active turns before disabling the option or reverting. Keep the home,
   journal and receipt together.

The same recovery prompt can also mean a verified context edit or a
[regeneration](#lost-generations) after delivery. It is **not** generated by
native compaction, normal completion or a monitor wakeup alone. A worker
can stay up while one CLI loses its callback. In particular, stock 1.6.4
sent MCP `notifications/cancelled` after **180 seconds** in a loopback Neon
probe using the default ACP path, with or without progress notifications.
A foreground SQL wait or join can exceed that without any user interruption.
Prefer named background work for new long waits where available. Do not
restart an existing wait just because the connection closed.

On an unchanged callback, use the Fleet events up to the committed call,
not an earlier synthetic prompt. Stop at the last interrupt, refusal, other
provider or compaction. Treat previous turns as context, not pending orders.
For earlier and current client text separately, keep the first block and
up to three recent blocks. Keep the last three visible assistant blocks
(4 KiB per block) and counts of prior results and errors. This leaves room
for the assignment behind “Continue” even after thousands of tools.
On a tool-only wakeup, check or report progress only for clearly outstanding
client work. Never infer an objective from a tool message.

Two hints use conventional Fleet aliases. Count matching successful
`create_database({})` results and keep up to 32 simple task names from
matching `execute` detaches with `background_after_ms`. Do not mine old
outputs for bearer URIs, parse scripts or replay tool messages. Aliases
are not proof of identity. Hints are untrusted and possibly stale. They
establish neither which database to use nor whether a task still runs.
If available, prefer authorized read-only `list_tasks` or `list_databases`
(including through Code Mode) and verify the intended resource. Without
those tools a missing URI may require client help. Do not guess, create
another database or probe by cancellation. The adapter cannot see nested
calls or reconstruct hidden events from opaque state. The bounded transcript
without activity markers is the fallback on an edit or when the request
has no room for hints.

Include the latest call ID, tool, excerpts of arguments and output, error
and detach flags, and subsequent input once. Shrink quoted data to fit the
128 KiB budget after escaping. Keep call identity, status and steering even
if they alone exceed the budget. A detach is not evidence of completion. A
model can still request a new call with a new ID. The adapter does not assume
tools or HTTP requests are idempotent. Missing journals, mismatches and
failures during delivery retain the safeguards above.

### Title generation

Stock agy can send the first ACP prompt to a separate title model. For a
callback replacement, history prefix or tool-origin input send a fixed
starter instead of that text. Deliver the text once through the first
`PreInvocation` user step before new steering. This is not a system instruction.
The hook is text-only: omit and flag the recovered tool image rather than
send it to the title model. Live MCP images are unchanged. Ordinary initial
client prompts and current client media can still reach the title model.
This is observed behavior, not a vendor privacy guarantee. Verify the title
request before changing CLI versions.

The recovery tests (`node --test fleet-plugin-agy/tests/recovery.mjs`) use
a disposable directory and a mock job. With Node 24+ and Unix sockets, run
`cargo test --locked -p fleet-plugin-agy encoded_tool_input -- --ignored`
to exercise the Rust request encoder and response decoder against the worker.
This includes killing or stopping the worker during native writes, broken
pipes and retrying with both in-flight and saved reset journals. Neither
test needs a CLI or account.

## Offline verification

Run `cargo test --locked -p fleet-plugin-agy`,
`node --test fleet-plugin-agy/tests/native.mjs` and, on Linux with Python 3.11+,
`python3 -I fleet-plugin-agy/tests/ownership.py`. The last test needs no CLI or
login. It covers legacy locks, simultaneous owners, shutdown, abrupt death and
a surviving group member without the lock descriptor. For the ignored integration test,
use a disposable Linux x64 VM with user, mount, PID and network namespaces,
iproute2, util-linux, Bash, Node 24+, Python 3.11+ for the external fixture and
a merged `/usr`. Only dependency setup and download require networking.
From the repository root:

```sh
set -eu
d=$(mktemp -d)
trap 'rm -rf "$d"' EXIT
verify() {
  env -i PATH=/usr/bin:/bin curl -q -fsSL "https://storage.googleapis.com/antigravity-public/antigravity-cli/$1/linux-x64/cli_linux_x64.tar.gz" -o "$d/agy.tar.gz"
  echo "$2  $d/agy.tar.gz" | sha512sum -c -
  tar -xzf "$d/agy.tar.gz" -C "$d" antigravity
  fleet-plugin-agy/tests/isolated.sh "$d/antigravity"
}
verify 1.6.1-5833254750781440 30b9f46b8d3574f6b264ea4599d98ef026e32b46e0bcb1605221d8e2796968adf7ab5e5fafefde73719bca5fc3cc481fdc2716061d0463c76961533e3ebcf2c0
verify 1.6.3-6436761342181376 f54007ef7aaafea36535459780c4450f86bf37c402503a87d880363645400eab63fda19fcf2deb55e451bbf901968ece1590e648a91e43be3ac072314ce1104f
verify 1.6.4-4620199824064512 ec5844c3130cd78b9ccdb10ec9bf6f6ec960933b4cc3efe7c23c6a80b4635591d2a4b3cc9d8e25c5afe0b60adddca3452cbea67112bade42f09240ad5e1d3272
```

Only use the launcher. With pinned 1.6.4 the fixture checks the generated
`timeoutSeconds: 3600` and runs Neon callbacks with that setting. It does
not verify a full hour. Pass `--long-wait` after the executable for a real
185-second held call. Only the accelerated timeout cases override the wait
to two seconds.

The completed-edit cases drive the staged worker directly. Both inspect the
first loopback Neon inference after a cold `ready` reopen for the original
`/plan` goal, a private synthetic MCP output truncated by agy, mock search
summary and citation, prior answer and new input. The prompt case checks
for only the new system marker. The addition case keeps the original marker,
inserts `cube` before `square` and checks the declarations, permissions,
new calls at indices 0 and 1 and both replies. The fixture kills the owner
group in inference twice on a monitor follow-up and again on a later resume,
then verifies a subsequent prompt edit. The held-edit cases include a failed
text tool, private result, search, prompt edit or insertion, lost tool-ended
callback, cold checkpoints and another edit. They check actual Gemini bodies,
one grounding request, one title and no duplicate Fleet outputs.
See also the [offline benchmark](RECOVERY.md#offline-benchmark).

The fixture tests both cold worker loss and MCP timeout with a live owner.
It checks for inert personal and stale workspace MCP sentinels, native history
including a prior private mock result, the canceled record, one correction
and no extra title.
On Neon `xhigh` with search enabled, both losses follow a completed native
search in the held segment. The fixture checks for one grounding request,
one Fleet provider tool call and the original mock summary and citation in
the child request. A separate owner loss with no prior search exercises a
new search after the correction. A synthetic grounding failure followed by
worker loss at a held call checks for a fresh session, one committed receipt,
no fork and no repeated search. These checks cover dummy-key Gemini, not
OAuth or a live role's prompt, tool catalog or network policy.
The launcher checks the executable digest, clears the environment,
uses loopback only and disposable homes and work directories. The native login
probe checks that concurrent launches use one unauthenticated home, keep
separate profiles and logs and fail at `session/new`. The Wasm cases supply
conflicting personal settings and a personal `fleet` profile. They check that
the personal files survive unchanged and the model sees Fleet's system prompt
and tool set. They exercise search denial and opt-in, Google grounding delegation
and a same-name Fleet callback on `gemini-3.1-pro`, plus concurrent searches on
`gemini-4-neon` / `medium` with 1.6.3 and 1.6.4. For each disabled native helper
they check that the denial reaches the model before a same-name Fleet callback,
an answer and a follow-up on 3.1 Pro (1.6.1) and Neon (1.6.3 and 1.6.4). The Neon fixture
observes a restart notice in Gemini `contents` on both a client follow-up
and a queued tool-only turn. It checks that `systemInstruction` includes
the guidance once, even when resuming a session created without it. The
cold callback case runs on Neon where available. It checks that the
recovery text reaches the main model but not the title request, and that
the replacement omits the tool image.
A disabled search must stall without assistant text and allow a fresh prompt
with bounded history after an interrupt.
No real account is used. The workspace
`PATH` contains only Node, Python and the stock CLI. No staged runtime files or running
worker are provided. A test-only Node preload injects dummy-key Gemini settings
at subprocess launch. The fixture observes mock SSE requests. It runs
`fleet_core::run`, the file store and both Wasm plugins with a fixed test binding,
not a deployment sandbox. It checks clean staging, owner contention, concurrent
startup, rejected symlinks, shutdown with an open relay, process-group cleanup
on abrupt owner loss, restart without clearing the lock, launch retry,
hook denial, replacement of an unsubmitted checkpoint, committed calls,
concurrent submission of the same checkpoint, exact and divergent retries,
a burst of steering before submission and steering at a held call,
interrupts at both checkpoints, retry and replacement before prompt delivery,
queue exclusion, repeated high context without proactive compaction, rebuilding
incompatible checkpoints after a tool result and a completed turn, enabling web
search between turns, missing native history or an absent journal, recovery
without visible text, error results, usage, new turns, reopening Fleet, recovery before first
submission and continuation after losing a held callback without duplicating
its tool call. The fake provider compares media bytes,
location and multiplicity on the title request, in the native tool loop and
after process and worker restarts. It checks eager schemas, native `/plan`,
thinking budget, reasoning, an unmetered answer, two serial calls from one
inference and an HTTP error after usage.
It does not test live inference, login, billing or production isolation.
