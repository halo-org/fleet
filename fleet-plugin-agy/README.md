# agy models (ACP scratch)

**Do not deploy.** On stock 1.6.1 the CLI also sent the first prompt, including
image bytes, to a different model for a title, even with telemetry disabled.
Generation requires explicit provider opt-in (`allow_native_titles: true`). This
acknowledges native behavior, not a grant or a restriction to specific endpoints.
See [the offline evidence and limits](ACP.md).

Fleet wraps **one whole stock Antigravity CLI task**, not a model endpoint. agy owns
inference, its internal loop, native conversation and compaction. Fleet supplies the
UI, role and tools. This is a `Models` component, not a tool, nested tool executor,
agent driver or inference proxy. The adapter uses `agy acp` on stdio, command hooks
and stdio MCP. It never reads model traffic, patches agy or edits native history.

**Not deployable on today's server.** Model lookup needs no privileges. Generation
requires an explicitly approved private provider workspace. Fleet currently binds
workspace access for tools, not models. Do not bind this to the calling agent, its
workspace resolver or a role workspace grant. There is no setup grant, login,
new API or server policy here. The build includes agy but OCI publication does not.

## Provisioning prerequisites

- Build `cargo plugins --locked` with the `wasm32-unknown-unknown` target. The
  component is `target/wasm32-unknown-unknown/release/fleet_plugin_agy.wasm`.
  The component embeds its JavaScript modules directly. They use only Node's
  standard library. No npm, package cache, scripts or supervisor to provision.
  Nothing is downloaded or installed on first use. Node and the official CLI
  are **not** bundled.
  Rebuild host and plugins together: `yield` extends the response stream variant
  in `fleet:providers@0.0.0`. Old and new bindings are not guaranteed to link.
  Rust exhaustive matches also need updating. No new event, stored discriminant
  or migration is involved.
- Grant the existing `blobs` capability to the model for image input. The Wasm
  generation instance reads by ID, not the Node worker, native process or tools.
  No agent workspace or blob writes. The provider and private environment must
  be authorized for the images and for the native title request.
- Grant Fleet private `workers` and bind `workspace-access` for **both** the
  model and its worker to the same fixed private environment for one trusted
  provider/account. Isolate it from agent tools, other providers,
  host homes, credentials and ambient configuration. Use only mutually trusted
  roles and callers. A separate directory or a different workspace ID alone is
  not isolation. Restrict network access, protect sockets, enforce quotas and
  own retention, cleanup, revocation and draining of the entire process tree.
- Supply Node 24+ (`node`) and the verified, unmodified Linux x64 1.6.1 CLI
  (`agy` or `antigravity`) on a trusted absolute `PATH`. Keep both immutable.
  Allow `node --input-type=module -e` with the component's bootstrap and relay
  programs in the same writable private root. Do not inherit Node options,
  preload scripts or host secrets. This is code execution, not a sandbox. Use a
  short, executable workspace path without `:` for Unix sockets and local
  durable storage with atomic directory creation, rename and fsync. Node's
  resolved path must fit a Linux shebang (at most 250 bytes, no whitespace).
- The backend **must** kill the whole command process group on leader exit,
  cancellation, timeout, provider loss or revocation, including loss during
  spawn. A backend that kills only the direct child (including the default host
  workspace) is insufficient. The isolated test uses Fleet's group spawn for
  the owner. There is no production binding.
- Provide authorized native authentication **separately**. The worker uses clean
  per-agent homes, a minimal environment, no updates or shared server and no
  inherited credentials. No credential discovery, auth transport or sign-in is
  implemented. How to provision and refresh an authorized native account in
  this environment is open. Review the applicable account, usage and integration
  terms before deployment. No subscription, native login or live service was tested.
- Treat the runtime and the private environment as trusted with all prompts,
  tool descriptions and results, session state and account material. Never
  prepopulate the home or cwd with plugins, MCP servers, hooks, instructions or
  settings. The adapter owns and replaces the CLI settings file at launch.
  The profile excludes default components, has an empty tool list,
  disables customization inheritance, subagent eligibility and shell
  automation. ACP lacks print's slash command switch. The adapter rejects known
  command substrings in client text and unknown command advertisements. This
  can block benign paths and is not a guarantee against native expansion.
  The worker denies command, file and URL operations, installs
  only the Fleet server in the private global MCP config, and allows only listed
  calls. `inheritMcp` is needed to see that server. `manage_task` and resource
  helpers can still be declared by stock agy. `PreToolUse` denies other tools
  and unexpected activity fails the job. **Hooks can fail open.** Do not rely on
  the profile, tool list or output parsing as a security boundary.

Example provider config (not a grant):

```json
{
  "provider_id": "personal",
  "allow_native_titles": true,
  "models": [
    {
      "name": "gemini-3.1-pro-low",
      "context_window": 200000,
      "compaction_threshold": 150000
    }
  ]
}
```

Choose actual native model IDs and limits for the account. Use a distinct stable
`provider_id` per configured provider and change it when changing accounts. Role
model config must be empty. A role selects e.g. `personal:gemini-3.1-pro-low`.

## Worker lifecycle

The first generation connects to one provider-private Wasm worker. It starts a
workspace child, sends the embedded sources over stdin and keeps the pipe open.
The bootstrap exclusively creates the directory `agy.lock` before staging.
It publishes a private `fleet-agy-<sha256>` directory by rename and checks
its exact contents, owner, modes and file types before import, including on
reuse. The directory holds only replaceable code. Journals and native homes
stay in the root across upgrades.
Do not allow other writers. Verification is not protection against a concurrent
attacker. After draining, stale or damaged code directories can be removed.

The stock CLI launches command hooks via `sh -c`. Its private `PATH` contains
only the staged directory. The one executable there, `sh`, is a Node entrypoint
for exactly `-c fleet-hook`. It rejects other commands. It is not a shell and
never evaluates command text. MCP uses Node directly. The Node shebang is
part of the checked bundle and its digest.

Only after the Node worker is listening does the Wasm worker hand out its
random socket name to generations. A new incarnation gets a different name.
Another operator or version cannot take over a locked root. The lock is local,
not a distributed lease. Fence old processes before moving or restoring state.

Use graceful provider shutdown. Closing stdin stops admission and closes the
owner's connections. It kills and waits for agy before removing the lock. The
bundled MCP and hook relays exit on socket EOF. No subprocess is detached.
Drain before replacement or the 30-day owner command deadline. Losing a live
callback requires reconciliation, not automatic replay.

**After a crash the lock stays in place.** There is no expiry, PID probe or
stale-lock takeover. Disable all launches, fence the old environment and verify
that every owner and descendant has stopped. Only then remove the empty
`agy.lock` directory and reopen the root. An existing regular lock file also
blocks startup. Retire old versions before removing it. Keep journals and homes
intact. Changes in numeric formatting in a schema may cause a context mismatch
on upgrade. Clearing the lock restores admission, not a held RPC or permission
to repeat an uncertain delivery.

## Generation boundaries

1. Each `generate` spawns one bounded relay through workspace children. It sends
   one request and streams newline-delimited frames. A successful exit and a
   complete terminal frame are both required. The worker outlives the relay and
   generation instance. It initializes protocol 1 with empty client capabilities,
   opens `session/new` or `session/resume`, then reapplies `session/set_model`.
   It grants no ACP permission requests. **Before the first `session/prompt`**, it saves the
   conversation ID and pending input. Fleet receives a `Yield` with the actual
   session ID as opaque output and a fresh continuation. This makes the new
   session recoverable even with no tool calls. An empty delta can now start
   the task. A lost unsubmitted job can resume that same session.
   Failed launches before prompt delivery can retry. A changed first request
   with no token can supersede an unsubmitted `ready` and gets a new session.
   Once prompt or result delivery begins, even a CLI error may leave effects.
2. Only visible synchronous tools from `ModelContext` are advertised. Names use
   Fleet alias and `kit__alias` rules with a 64-character limit. The worker lists
   the schemas over MCP and in the profile since removing the default components
   can hide discovery instructions. An allowed native `tools/call` is **held**.
   After checking the hook, arguments, root session and catalog the adapter
   yields a real `ToolCall` with a unique Fleet ID. The runtime appends, prepares,
   executes and stores its output. No callback can directly execute a Fleet tool.
3. Only a new generation with the matching token and committed result can answer
   the pending RPC. Text, inline images and `isError` stay in the MCP result.
   Empty or image-only content also gets structured JSON when available.
   No provisional responses or success on transport
   failure. A detach can fill the slot once. A late result cannot be delivered to
   agy. After reconciling effects, switch providers to continue. Async tools are
   not exposed: a generation may precede their
   results, waiting inside it can deadlock, and agy needs an actual RPC reply.
   Concurrent callbacks are unsupported. Serial siblings can run before the
   next native invocation.
4. Native text deltas are previews. Each segment records its new text and the
   delta of cumulative ACP prompt usage. Cache reads and writes are included in
   input, thinking in output. Context comes from the latest turn usage gauge.
   A nonempty answer with `end_turn`, increased output usage and clean exit
   emits `ResponseEnd`. Unmetered answers are ambiguous and stall. This is
   weaker than print's error reporting. No private reasoning import.
5. Initial client messages are joined in order. Explicit PNG, JPEG and WebP
   attachments supply a marker at their text position and image blocks in order
   after the text. `image/*` uses the validated blob type. Other image types,
   unavailable data, mismatched metadata,
   images in tool errors or live steering and more than 10 MiB of images per
   generation fail rather than silently degrading to references. Non-image
   attachments remain references. Text containing a blob URI never triggers
   a read. Preserve the private home: agy stores media there. A ready journal
   includes the full base64 prompt until the delivery intent replaces it.

`Yield` ends the stream, not the turn. It is not a wait or a poll. It requests
ordinary reconciliation with `ends_turn = false`. Synchronous calls still block,
async calls do not. Steering, interrupts, compaction and role changes can intervene.
The runtime can receive assistant-ended history or a continuation with no delta.
There is no new yield budget. A non-progressing provider can starve queued input.

## Steering and recovery

The adapter never reads pending messages. Only new client input in the committed
suffix can be steering. `Models` exposes **neither turn ends nor message mode**.
A result plus client input may also be an interrupted turn followed by a queued
request, even when the result looks successful. The same ambiguity exists before
first submission. **Automatic steering is blocked on disambiguation.**

- The worker stalls before advancing when a live checkpoint has client text.
  Check the committed events against the pending native session and exact call.
  Only if the suffix is same-turn steering, with no intervening interruption,
  write the digest from the provider error `Confirm <digest> in <file>.steer`
  to that file in the private root, then resume the stalled agent. This is an
  operator action, not an agent tool. The confirmation is for one exact request.
  The next root `PreInvocation` gets the inputs in order as `injectSteps` with
  `userMessage`. No second prompt races inference. This checks local handoff,
  not obedience or exactly-once delivery. No steering during an in-flight inference.
- The per-agent/provider journal contains sensitive data. It records intent
  before delivery and caches only the last exact response. Checkpoints require
  matching provider, agent, model, system prompt, role extensions, supported tool
  catalog, transport and current token. Do not migrate a print journal in place.
  A repeat also needs the same request digest. A held
  call requires the same live RPC. Stale, conflicting, interrupted or ambiguous
  work stalls (`Other`, `Recovery::Never`). A lost response is not a rollback.
  Keep the private home and journal together. Losing both before the first Fleet
  commit cannot be distinguished from a new session.
- On lost callbacks or an in-flight journal, **do not replay**. A cold native
  session may say canceled even after a successful write. Fence the worker,
  inspect Fleet events, native status and tool-side receipts and reconcile the
  effects and undelivered input. Do not approve a new turn as steering. Resume
  only with a verified compatible owner or explicitly interrupt and switch to a
  provider that can rebuild from Fleet history. No automatic repair of a lost
  RPC, transcript rewriting or resubmission of tool data as a user request.
  Transport retries can reconnect; dropping a stream does not cancel a job.
  Jobs are bounded to 30 minutes, a generation to nine minutes in the worker,
  the relay to ten minutes and 32 MiB per output pipe. Worker input lines are
  limited to 16 MiB. JSON numbers outside JavaScript's safe integer range
  are rejected, including in tool schemas and native events. There is no
  exactly-once billing or effect guarantee.
- **After an interrupt**, even a lost relay can leave a native job running or a
  cached response that did not commit. Stop and fence the owner and its children
  before examining the session and tool receipts. Keep the journal and native
  home intact. Do not delete files to force another attempt. If there is no
  verified live handoff for this same turn, select a compatible alternate
  provider for the role and resume the agent after reconciling effects. This
  is also the exit for an unsupported late result or a permanent role change.
  An accidental context change can instead be reverted before resuming.
- agy owns native context management. Fleet compaction can replace a compatible
  prefix with its opaque session checkpoint plus the remaining suffix. This
  shortens Fleet input, **not** the CLI context. It does not implement custom
  summarization. Foreign continuations and checkpoints request rebuild. Other
  providers can use Fleet history, but this adapter cannot safely import arbitrary
  assistant/tool history, changed contexts or tool-origin messages and will stall
  rather than flatten them into user instructions. Stored history is unchanged.

## Offline verification

Run `cargo test --locked -p fleet-plugin-agy` and
`node --test fleet-plugin-agy/tests/native.mjs`. For the ignored integration test,
use a disposable Linux x64 VM with user, mount, PID and network namespaces,
iproute2, util-linux, Bash, Node 24+, Python 3.11+ for the external fixture and
a merged `/usr`. Only dependency setup and download require networking.
From the repository root:

```sh
set -eu
d=$(mktemp -d)
trap 'rm -rf "$d"' EXIT
env -i PATH=/usr/bin:/bin curl -q -fsSL https://storage.googleapis.com/antigravity-public/antigravity-cli/1.6.1-5833254750781440/linux-x64/cli_linux_x64.tar.gz -o "$d/agy.tar.gz"
echo "30b9f46b8d3574f6b264ea4599d98ef026e32b46e0bcb1605221d8e2796968adf7ab5e5fafefde73719bca5fc3cc481fdc2716061d0463c76961533e3ebcf2c0  $d/agy.tar.gz" | sha512sum -c -
tar -xzf "$d/agy.tar.gz" -C "$d" antigravity
fleet-plugin-agy/tests/isolated.sh "$d/antigravity"
```

Only use the launcher. It checks the executable digest, clears the environment,
uses loopback only and disposable homes and work directories. The workspace
`PATH` contains only Node and the stock CLI. No staged runtime files or running
worker are provided. A test-only Node preload injects dummy-key Gemini settings
at subprocess launch. The fixture observes mock SSE requests. It runs
`fleet_core::run`, the file store and both Wasm plugins with a fixed test binding,
not a deployment sandbox. It checks clean staging, owner contention, concurrent
startup, rejected symlinks, shutdown with an open relay, process-group cleanup
on abrupt owner loss, refusal to steal a crash lock, fenced restart, launch retry,
hook denial, replacement of an unsubmitted checkpoint, committed calls,
exact and divergent retries,
ordered confirmed steering, queue exclusion, compaction, error results, usage,
new turns, reopening Fleet, recovery before first submission and loss of a held
callback. The fake provider compares decoded PNG bytes, location and multiplicity
on the title request, in the native tool loop and after process and worker restarts.
It does not test live inference, login, billing or production isolation.
