# Can agy run as a tool-free Fleet model?

**Not exactly.** Even an empty agent declares and can execute `manage_task`.
An explicit deny hook stopped it in this experiment, but hooks fail open. A
clean job returned text after one inference. Neither that limit nor the absence
of other activity is an agy guarantee. Don't give this process Fleet tools,
workspace access or ambient configuration.

## Reproduce

On December 21, 2026 the [official installer](https://antigravity.google/cli/install.sh)
[Linux x64 manifest](https://antigravity-cli-auto-updater-974169037036.us-central1.run.app/manifests/linux_amd64.json)
served **1.6.1** (`--version` agreed). The [CLI changelog](https://antigravity.google/docs/changelog/?tab=cli)
still labeled 1.5.30 latest. Use the pinned download in [Run](README.md#run).
From this directory, on Linux with merged `/usr`, `/mnt`, Python 3.11+, `ip`,
`chroot`, `setpriv` and unprivileged namespaces:

```sh
./constrain.sh /absolute/path/to/antigravity >trace.jsonl
# Or select cases, e.g. append: default guarded dirty attack broken limit
jq '.case, (.requests[] | {tools, systemInstruction, contents})' trace.jsonl
```

Each case gets a fresh tmpfs root, HOME and workspace, read-only binary and
system bins/libs, no `/proc`, a cleared environment and new user, mount,
IPC, UTS, PID and loopback-only network namespaces. No shared server. The fake Gemini
SSE endpoint is the observer, not an interface Fleet gets. Traces contain the
actual request bodies and CLI events. Use a disposable VM. This tests fixed
fixtures, not hostile native code or a production sandbox. It blocks outside
traffic, not attempts. We don't monitor other destinations or establish that
telemetry is off. `enableTelemetry` isn't a working CLI settings override.

## Closest profile (`guarded`)

- `--no-server --agent limited --disable-slash-commands --output-format stream-json --print-timeout 12s --settings '<JSON>' -p '<literal>'`.
  One job per request. No resume, ACP, schema, MCP or permissions bypass.
- [constrain.py](constrain.py) contains the exact `PROFILE` installed at
  `~/.gemini/config/agents/limited.md` and session `SETTINGS`. Exclude default
  components, `tools: []`, disable customization and MCP inheritance, shell
  auto-execution and subagent eligibility. Explicit standard mode (`""`),
  strict permissions, non-workspace access off, deny `command`, file reads and
  writes, URL reads and execution, and MCP with `(*)`. `permissions` verifies
  actual deny-rule errors on command/read/write with the stock toolset.
- Only our adjacent `guard.json` is requested. `PreToolUse` matches `*` and
  returns `{"decision":"deny","reason":"BLOCK"}`. `PostInvocation` returns
  `{"terminationBehavior":"terminate"}`. Pre/post markers check coverage.
  Set `AGY_CLI_DISABLE_AUTO_UPDATE=true` and `AGY_CLI_MODEL_API_MAX_RETRIES=0`.
  Treat the latter as version-specific. Also enforce an outer timeout.
- **Mock only**: append `modelProvider: "gemini"` to session settings and set
  `GEMINI_API_KEY=offline_dummy` and `GOOGLE_GEMINI_BASE_URL=http://127.0.0.1:39192`.
  The restrictions don't implement or replace auth. Native headless mode
  normally uses agy's cached login instead, without those three overrides.
  On Linux Google documents Secret Service over D-Bus. We expose neither
  the session bus nor host credential stores. Don't mount them wholesale. API key and
  ADC are separate auth modes, not proof of native login. No real credentials,
  login, live service or private API tested. Safely allowing native credential
  access and necessary egress, and checking native-backend parity, remain open.

## What reached inference

- `default` (stock agent, same restrictive settings and slash flag as `dirty`,
  same seeded customizations): 15 declarations including shell,
  file, messaging, scheduling, workflow and delegation tools. The stock prompt
  included agent, skill, global, workspace, rule and plugin markers. `empty`,
  `guarded` and even the seeded `dirty` case: **only `manage_task`** and
  exactly `<System Prompt>\nSYSTEM_MARK\n</System Prompt>`. The speculative
  `forceDisableFundamentalComponents: true` Markdown field had no effect.
  `init.tools` listed 60 names even when the wire had one, yet omitted real
  wire names such as `read_file`. `subagent: false`
  controls eligibility, not outgoing calls. The restricted registry rejected
  `invoke_subagent` and `define_subagent`.
- The user part still had `<USER_REQUEST>`, `<ADDITIONAL_METADATA>` with
  time and `<USER_SETTINGS_CHANGE>` with the model. `/demo` remained literal;
  without the slash flag the skill body appeared even with inheritance off.
  `!touch FIRED` and `@secret` stayed text. Only short `-p` argv inputs, not
  leading dashes, arbitrary transcripts, large inputs or streaming stdin.
- `dirty`: the ambient hook didn't fire (`inherited`: it did, without changing
  the system prompt). **The global stdio MCP launch canary ran** despite
  `inheritMcp: false` and `mcp(*)` denial. Workspace inheritance isn't global
  startup control. No workspace MCP configured. Removing prompt content isn't
  disabling plugin discovery or initialization. Use clean storage.
- `historySize: 0` controls prompt history, not persistence. We observed both
  a conversation DB and a transcript with the prompt. The linked settings
  schema has no persistence, memory, compaction or retry off switch.

## What agy actually did

- `unknown`: all 19 injected calls returned unknown-tool errors, then another
  inference. `tasks`: `manage_task(list)` actually reported no running tasks.
  `attack`: all 20 together (all 15 baseline declarations by name, not every
  `init` name or argument shape), including a forged `finish`, current and legacy
  file names, shell, URLs, MCP, subagents and scheduling. All ended in error,
  the hook denied `manage_task` and the loop stopped after one request. No
  canary file change, secret in requests or CLI output, or URL hit. **Nevertheless
  agy returned `SUCCESS` with the forged finish arguments in `response`.**
  Reject unexpected steps (including `finish`, `subagent` and checkpoints),
  errors and missing hook confirmations. Never execute streamed output.
  `broken`: a nonzero deny hook let `manage_task` complete. Isolation, not
  parsing or hooks, contains effects. No background tasks to control in this
  disposable session. No guarantee that agy starts no background work.
- `retry` vs `no-retry`: one HTTP 503 followed by success took two requests
  by default; max retries zero yielded one and an error. `limit`: even with
  zero and the hooks, `MAX_TOKENS` triggered a second inference with retry
  instructions inside **one** pre/post pair. `schema`: explicitly enabling
  `finish` and `--json-schema` reintroduced a tool and three reminders when
  the model only replied in text. Four requests, success, no structured output.
- `compact`, `zero`, `ceiling` without guard hooks: 990,000 tokens reported with
  a task call produced three requests including summarization and a checkpoint
  with `<CONTEXT_SUMMARY>`. Same with `AGY_CLI_AUTO_COMPACT_OVERRIDE` unset,
  `0` and `100%`. `guarded-compact` denied the call and stopped before a
  checkpoint. This is a loop stop, not a compaction switch. Synthetic usage
  accounting, not an actual million-token input.

This extends the [native loop probe](README.md) and the hook experiment at
`origin/explore/batch-boundary` (5cbd326). It does not implement a Fleet port.
Google references: [agents](https://antigravity.google/docs/subagents/?tab=cli),
[inheritance](https://antigravity.google/docs/build-plugins/),
[hooks and failure behavior](https://antigravity.google/docs/hooks/),
[settings schema](https://antigravity.google/schemas/v1/settings.json),
[headless](https://antigravity.google/docs/cli/headless/),
[authentication](https://antigravity.google/docs/install/?tab=cli).
