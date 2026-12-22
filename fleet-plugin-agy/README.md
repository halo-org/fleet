# agy models: ACP experiment

Scratch only. See [PNG tool results and native steering](IMAGES.md) for this
branch's experiment on top of `fc4cb75`. The earlier [ACP and print
comparison](ACP.md) was based on #122 at `74415e8`. **Keep print for now.**

Fleet wraps **one whole stock Antigravity CLI task**, not a model endpoint. agy owns
inference, its internal loop, native conversation and compaction. Fleet supplies the
UI, role and tools. This is a `Models` component, not a tool, nested tool executor,
agent driver or inference proxy. The adapter uses ACP over stdio, command hooks
and stdio MCP. It never reads model traffic, patches agy or edits native history.

**Not deployable on today's server.** Model lookup needs no privileges. Generation
requires an explicitly approved private provider workspace. Fleet currently binds
workspace access for tools, not models. Do not bind this to the calling agent, its
workspace resolver or a role workspace grant. There is no setup grant, login,
new API or server policy here. The build includes agy but OCI publication does not.

## Provisioning prerequisites

- Build `cargo plugins --locked` with the `wasm32-unknown-unknown` target. The
  component is `target/wasm32-unknown-unknown/release/fleet_plugin_agy.wasm`.
  All Fleet Python code is embedded at build time. Nothing is downloaded or
  installed on first use. Python and the official CLI are **not** bundled.
  Rebuild host and plugins together: `yield` extends the response stream variant
  in `fleet:providers@0.0.0`. Old and new bindings are not guaranteed to link.
  Rust exhaustive matches also need updating. No new event, stored discriminant
  or migration is involved.
- Grant Fleet private `workers` and bind `workspace-access` for **both** the
  model and its worker to the same fixed private environment for one trusted
  provider/account. Isolate it from agent tools, other providers,
  host homes, credentials and ambient configuration. Use only mutually trusted
  roles and callers. A separate directory or a different workspace ID alone is
  not isolation. Restrict network access, protect sockets, enforce quotas and
  own retention, cleanup, revocation and draining of the entire process tree.
- To exercise PNG delivery, grant the model read-only `blobs` access to
  the store used for tool results. Without this grant or above the lab's
  1 MiB read limit the model adapter sends the old text reference instead.
- The Linux image needs system `python3` (3.11+ with the standard library) and
  a verified, unmodified 1.6.1 Linux x64 CLI as `agy` or `antigravity` on a
  trusted absolute PATH. No Fleet scripts or service need provisioning. Allow
  `python3 -I -B -S -c` with the component's bootstrap and relay programs in
  the same writable private root. This is code execution, not a sandbox. Use a
  short path for Unix sockets and local durable storage with atomic rename,
  fsync and flock.
- Provide authorized native authentication **separately**. The worker uses clean
  per-agent homes, a minimal environment, no updates or shared server and no
  inherited credentials. No credential discovery, auth transport or sign-in is
  implemented. How to provision and refresh an authorized native account in
  this environment is open. Review the applicable account, usage and integration
  terms before deployment. No subscription, native login or live service was tested.
- Treat the runtime and the private environment as trusted with all prompts,
  tool descriptions and results, session state and account material. Never
  prepopulate the home or cwd with plugins, MCP servers, hooks, instructions or
  settings. The profile excludes default components, has an empty tool list,
  disables customization inheritance, subagent eligibility and shell automation.
  ACP **does not** disable slash commands. The prototype rejects client text
  containing `/plan`, `/learn` or `/usage`, including innocent substrings. This
  is not equivalent to a native off switch. agy can send the first prompt to
  another model to generate a title. The worker denies command, file and URL
  operations, installs only the Fleet server in the private global MCP config,
  and allows only listed calls. `inheritMcp` is needed to see that server.
  `manage_task` and resource helpers can still be declared by stock agy.
  `PreToolUse` denies other tools
  and unexpected activity fails the job. **Hooks can fail open.** Do not rely on
  the profile, tool list or output parsing as a security boundary.

Example provider config (not a grant):

```json
{
  "provider_id": "personal",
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
The bootstrap takes `agy.lock` before staging. It publishes a private
`fleet-agy-<sha256>` directory by rename and checks the exact contents, owner,
modes and file types before import, including on reuse. The directory holds only
replaceable code. Journals and native homes stay in the root across upgrades.
Do not allow other writers. Verification is not protection against a concurrent
attacker. After draining, stale or damaged code directories can be removed.

Only after the Python worker is listening does the Wasm worker hand out its
random socket name to generations. A new incarnation gets a different name.
Another operator or version cannot take over a locked root. The lock is local,
not a distributed lease. Fence old processes before moving or restoring state.

Use graceful provider shutdown. Closing stdin tells the owner to stop. The
launcher keeps agy in the workspace process group, passes the owner lock and
sets a Linux parent-death signal before exec. Job teardown kills only agy.
The bundled relays exit on socket EOF, but other CLI descendants could survive
job teardown. The backend must close stdin or kill children on owner loss and
contain and drain the entire tree. Workspace cancellation alone does not promise
this.
The owner command has a 30-day deadline. Drain before replacement or expiry;
losing a live callback requires reconciliation, not automatic replay.

## Generation boundaries

1. Each `generate` spawns one bounded relay through workspace children. It sends
   one request and streams newline-delimited frames. A successful exit and a
   complete terminal frame are both required. The worker outlives the relay and
   generation instance. It starts `agy acp --disable-telemetry` with the Fleet
   agent, no client capabilities or client MCP servers, and calls `initialize`,
   `session/new` and `session/set_model`. **Before submitting the first prompt**,
   it saves the conversation ID and pending input. Fleet receives a `Yield`
   with the actual session ID as opaque output and a fresh continuation. The
   session is recoverable even with no tool calls. An empty delta can now start
   the task with a single `session/prompt`. A lost unsubmitted job can use
   `session/load` on that same session.
   Failed launches before prompt delivery can retry. A changed first request
   with no token can supersede an unsubmitted `ready` and gets a new session.
   Once prompt or result delivery begins, even a CLI error may leave effects.
2. Only visible synchronous tools from `ModelContext` are advertised. Names use
   Fleet alias and `kit__alias` rules with a 64-character limit. The worker lists
   the schemas over MCP and in the profile since removing the default components
   can hide discovery instructions. An allowed native `tools/call` is **held**.
   After checking the hook, arguments, root session, catalog and matching ACP
   announcement the adapter yields a real `ToolCall` with a unique Fleet ID.
   The runtime appends, prepares, executes and stores its output. No callback can
   directly execute a Fleet tool.
3. Only a new generation with the matching token and committed result can answer
   the pending RPC. Text (or structured JSON when text is empty) and `isError`
   stay in the MCP result. No provisional responses or success on transport
   failure. A detach can fill the slot once. A late result cannot be delivered to
   agy. After reconciling effects, switch providers to continue. Async tools are
   not exposed: a generation may precede their
   results, waiting inside it can deadlock, and agy needs an actual RPC reply.
   Concurrent callbacks are unsupported. Serial siblings can run before the
   next native invocation.
4. Native text deltas are previews. Each segment records new text and the
   change in ACP turn counters. `used` is a context gauge, not a delta. Title
   usage is absent. Only a nonempty answer with `end_turn` and clean exit emits
   `ResponseEnd`. A later task starts another ACP process and uses `session/load`.
   Load updates aren't new work. Initial client messages are
   joined in order. User attachments are references only. This scratch build
   uses the model's read-only blob capability for a successful tool result of
   exactly text then one typed PNG (1 MiB test cap). It appends the image to
   that MCP reply. Other attachment shapes remain references. No private
   reasoning import.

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
  `userMessage`. No second prompt races inference. The worker checks ordered
  text echoes before accepting completion, not obedience or exactly-once delivery.
  No steering during an in-flight inference.
- The per-agent/provider journal contains sensitive data. It records intent
  before delivery and caches only the last exact response. Checkpoints require
  matching provider, agent, model, system prompt, role extensions, supported tool
  catalog and current token. A repeat also needs the same request digest. A held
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
  limited to 16 MiB. There is no exactly-once billing or effect guarantee.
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

Run `cargo test --locked -p fleet-plugin-agy`. For the ignored integration tests,
use a disposable Linux x64 VM with user, mount, PID and network namespaces,
iproute2, util-linux, Bash, Python and a merged `/usr`. Only dependency setup and
download require networking. From the repository root:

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
uses loopback only and disposable homes and work directories. Only the stock CLI
is on the fixture's additional PATH. No runtime files or running worker are
provided. The test workspace injects dummy-key Gemini settings at subprocess
launch. The fixture observes mock SSE requests. It runs
`fleet_core::run`, the file store and the host and agy Wasm plugins (plus
`tools` for the image experiment) with a fixed test binding,
not a deployment sandbox. It checks clean staging, owner contention, concurrent
startup, rejected symlinks, shutdown with an open relay, abrupt provider loss, launch retry,
hook denial, replacement of an unsubmitted checkpoint, committed calls,
exact and divergent retries,
ordered confirmed steering, queue exclusion, compaction, error results, usage,
new turns, reopening Fleet, recovery before first submission and loss of a held
callback. Only the lab inspects the lost session with a separate `session/load`
without prompting. It does not test live inference, login, billing or production isolation.
