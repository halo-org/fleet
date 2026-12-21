# Can agy yield a Fleet model response?

For Fleet as the UI around a complete native task, see
[Mid-turn steering, transcript acknowledgment and crashes](STEERING.md).

For `--resume`, native checkpoints and a scratch Rust `Models` implementation,
see [History recovery and compaction](HISTORY.md).

**Not reliably at a native MCP batch boundary.** In agy 1.6.1 the first call can
block both the execution **and the announcement** of the others. For `Models`
I'd use a restricted headless process and make one structured final answer the
proposal, not try to pause and reconstruct agy's loop. `print/finish` exercises
that alternative. It trades native tool history for a clear handoff.

## Run

Linux x86-64, Bash, Python 3.11+ in `/usr/bin`, `ip`, util-linux with user,
network, PID and mount namespaces enabled. Use a disposable VM, not a logged-in
workstation. From `probes/agy`, with an unmodified executable:

```sh
./run.sh /path/to/antigravity >trace.log
grep '^PASS' trace.log
# Or select cases, e.g.:
./run.sh /path/to/antigravity acp/batch acp/cancel print/finish
```

To fetch it, these are the URL and archive SHA-512 from the official
`https://antigravity-cli-auto-updater-974169037036.us-central1.run.app/manifests/linux_amd64.json`
for 1.6.1. Pinned here in case the live manifest moves:

```sh
set -eu
d=$(mktemp -d)
curl -fsSL https://storage.googleapis.com/antigravity-public/antigravity-cli/1.6.1-5833254750781440/linux-x64/cli_linux_x64.tar.gz -o "$d/agy.tar.gz"
echo "30b9f46b8d3574f6b264ea4599d98ef026e32b46e0bcb1605221d8e2796968adf7ab5e5fafefde73719bca5fc3cc481fdc2716061d0463c76961533e3ebcf2c0  $d/agy.tar.gz" | sha512sum -c -
tar -xzf "$d/agy.tar.gz" -C "$d" antigravity
./run.sh "$d/antigravity"
rm -rf "$d"
```

`run.sh` also checks the extracted binary. It clears the environment, masks
`/home`, `/root`, `/run`, `/opt`, `/var/tmp`, `/dev/shm` and `/tmp`, mounts the
lab read-only and requires a network namespace with only loopback. Each case
gets a new home, TMPDIR and empty workspace. Auto-update is disabled
because the updater can outlive the process group and race home cleanup.
agy sees a dummy key and a local Gemini SSE server. The MCP server has no
effects. This is not full filesystem confinement. No login, Fleet server, live
model, or private agy API is involved.

Times in the trace are seconds since the case started. `model.in/out` is ground
truth from the fake provider, **not** data the adapter gets. ACP also made a
separate no-tools request for a title; it gets `TITLE_MARK` and isn't counted
as a tool-loop request. `mcp.in/out` is the stdio conversation relayed to the
runner. The relay keeps reading while replies are withheld. The waits are
observation windows, never suggested as a way to decide a batch is complete.

## What happened

- **`acp/batch`, `print/batch`, `acp/no-ids`.** One model response proposes
  `same`, `same`, `other` via `call_mcp_tool`. The first two have identical
  inputs. We split the calls across SSE frames, or send all three together
  without IDs in `no-ids`. Even after provider STOP, while the first MCP reply
  is withheld we see one MCP request and one tool announcement. Releasing each
  reply exposes the next. Only after all three does agy send one model request
  with all three `functionResponse`s. Headless `agent_response DONE` has no
  proposal list or count. The tool steps have distinct indices. ACP `toolCallId`
  matches the Gemini IDs (`gem-1` through `gem-3`), or agy generates distinct
  IDs if omitted. The MCP JSON-RPC IDs are separate; we saw neither the ACP IDs
  nor a batch size on those requests. Don't join by arguments, parse progress
  tokens, or infer completeness from silence.
- **`acp/cancel`.** With the first of three blocked, `session/cancel` produced
  MCP `notifications/cancelled`, failed tool updates (including the two not
  previously announced), and `stopReason: cancelled`. A new ACP process using
  `session/resume` and the same home accepted another prompt. Its model input
  contained **three cancellation errors**, not pending calls to complete. No
  second MCP invocation. This reveals more proposals destructively, not a
  supported way to enumerate them or substitute committed results.
- **`acp/inject`, `print/inject`.** A second ACP `session/prompt` during the
  block finished the first RPC with `end_turn` **before** the tool finished.
  No new model request yet. After release the very next request had both
  `REAL_MARK` (function response) and `STEER_MARK` (user text). Headless NDJSON
  instead finished the first turn including its model follow-up before sending
  the new user text on another request. An ACP prompt reply alone is not proof
  that native work has drained; this observation isn't an atomic steering API.
- **`acp/async`, `print/async`.** A single MCP acknowledgement `ACK_MARK` became
  the tool's function response and immediately triggered another model call,
  without waiting for a new prompt. `LATE_MARK` sent afterwards arrived as user
  text with the original ACK still in history, not a replacement tool result.
  This is not Fleet's async-only turn end. An ACK could trigger more proposals
  or spend before Fleet asks for another generation.
- **`print/finish`, `print/no-finish`.** With no MCP configuration, an agent
  explicitly listing `finish` and `--json-schema`, the schema appeared on the
  `finish` function. Its arguments came back in the final `result.structured_output`.
  Two identical proposals survived. We assigned separate IDs, simulated results
  in reverse order and checked that a **fresh** process received the labeled
  transcript as input text and returned a text-only structured answer. In the
  negative control the model kept returning JSON-looking text without calling
  `finish`. agy reprompted and eventually returned `SUCCESS` **without**
  `structured_output`. Do not fall back to parsing `response` or text deltas.

## Mapping to the existing plugin

1. Use `process.spawn-group` with no inherited environment for one isolated
   print job per `generate`. Fleet's process allowlist requires exact arguments
   and cwd. Pin a trusted launcher with fixed arguments and cwd, not unrestricted
   process access. Have it create a private home, set `AGY_CLI_DISABLE_AUTO_UPDATE=true`,
   install the restricted agent, and translate a validated schema from its
   stdin into `--json-schema` for the pinned binary. No caller-supplied flags
   or paths. No effectful
   MCP, shared server or workspace access. The agent still advertised `manage_task`;
   neither tool lists nor process groups are a sandbox. Bound time and output,
   drain pipes, check exit and final result, and kill/discard on cancellation.
2. Supply a schema for text and an ordered array of allowed tool proposals.
   Validate the structured result independently against the current context;
   reject missing, invalid or ambiguous output as a provider error. Allocate
   fresh agent-history-unique `ToolCallId`s, resolve `ToolKey` and `is_async`
   from Fleet's tool definitions, and return one `ResponseEnd` with the whole
   response, provenance and cumulative `result.usage` (even one print job can
   make several model requests; `no-finish` made four). Never execute proposals
   in the plugin.
3. Fleet owns append/conflict handling, execution and turn end. No synthetic
   MCP ACK or background generation. When Fleet next calls `generate`, project
   its input including call IDs, detach notices, later results and messages in
   order. Keep stored events intact. Don't turn tool text into trusted
   instructions. The example JSON transcript is lossy user text, not native
   role separation, cache reuse or faithful reasoning replay.
4. Start without continuations. Reject incompatible continuations or opaque
   compactions via the existing errors so Fleet can rebuild. A production
   provider still needs `get`, `compact`, context limits, proper input encoding,
   process isolation and error handling. No core or WIT changes proposed.

These are version-specific observations and a simulated handoff, not a plugin,
a guarantee about every tool or provider, or a test of real-model compliance,
subscriptions, recovery after crashes, billing or actual parallel execution.
