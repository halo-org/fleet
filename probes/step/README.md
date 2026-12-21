# Does a provider environment require a public service?

No, for this experiment. These are **offline transport probes**, not a working Fleet plugin. `probe.py` invokes the current Sprites plugin's actual buffered Bash command wrapper locally in a temporary home. It simulates the provider's open/write with an empty directory and three copied files, not a cloud account, isolation boundary, new Fleet API or permission grant.

## How far can Claude Code be constrained?

**Fleet-only tool surface: yes on this build through a loopback gateway. Raw, single-request model transport: no.** Signed-in first-party behavior is untested. [controls.mjs](controls.mjs) is the proposed SDK configuration, separate from the earlier bootstrap. [controls.py](controls.py) checks actual Messages requests, SDK events, local effects and counterexamples. Tested `@anthropic-ai/claude-agent-sdk` 0.3.353 with its unmodified Linux x64 Claude Code 2.1.353, Node 26.10.0. Use the `npm ci` below, then run `./controls.sh` (not the sign-in probe). It uses `env -i`, `unshare -rn --pid --fork`, loopback only, disposable homes, fresh processes and synthetic SSE. No login, real credentials, live inference or billing.

**Auth path.** No API key or token environment variables. Each disposable Linux `CLAUDE_CONFIG_DIR` has an artificial unexpired `.credentials.json`. Every inference carried the expected dummy bearer and the file stayed byte-identical across launches. Adding `--bare` produced “Not logged in” and zero requests. This tests credential lookup, not real account acceptance, policy, refresh, keychains, subscription eligibility or first-party routing. Keep account state in a private provider environment, not an agent workspace or a copy of a user's profile.

**Exact controls.** The test prints the SDK's actual argv. For the one-tool case, in addition to stream framing, model and initialization flags:

```text
--safe-mode --restricted --disable-slash-commands --no-chrome
--tools= --setting-sources= --strict-mcp-config
--permission-mode=dontAsk --permission-prompts=none --max-turns=1
--allowedTools=mcp__fleet__propose0
--disallowedTools=<SDK BUILTIN_TOOL_NAMES plus Task, comma-separated>
```

- `verbatimPrompts:true`, custom `systemPrompt` with `snapshot:false`, no fallback model, `promptSuggestions:false`. Only in-process Fleet MCP stubs; no tools with effects. `tools:[]` removes built-ins. The supplemental deny list isn't exhaustive. `PostToolBatch` still fires despite `disableAllHooks` and returns `continue:false`. Check declared tools at init and compare original calls with **all** receipts and batch IDs before exporting proposals. Neither `allowedTools` nor stopping after execution enforces isolation.
- `settingsDelivery:"initialize"`. See `settings` in the driver for the exact booleans, including `disableAllHooks`, `disableBundledSkills`, `disableClaudeAiConnectors`, memory, compaction, sync, workflow and model-switch settings. Explicitly set six observed `cc-plugin-…@builtin` IDs to false. This list is version-specific. Pass no external plugins, servers or agent definitions.
- Clean PATH, HOME, TMPDIR, `CLAUDE_CONFIG_DIR`, loopback `ANTHROPIC_BASE_URL` (fixture only), `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1`, `CLAUDE_CODE_DISABLE_BACKGROUND_TASKS=1`, `ENABLE_TOOL_SEARCH=false`, `CLAUDE_CODE_MAX_RETRIES=0`. This is a tested combination, not proof every switch is necessary or every account feature is disabled. The CLI's `--help` explicitly preserves managed policy in safe mode. Network isolation, not telemetry flags, kept the tests offline.

**Observed limits and controls:**

- **Settings and extensions.** With discovery enabled, user/project/local and installed-plugin hooks plus global and project MCP commands wrote six markers. Instructions, rules, memory, `@file`, command, agent and skill fixtures were visible. Tight: no markers, stray header or instruction text; only Fleet MCP; no plugins, skills or slash commands listed. Explicit SDK plugin still listed if passed. Safe mode alone retained Bash and built-ins.
- **Input.** Empty settings sources with verbatim input still loaded `MEMORY.md` in the baseline. Without verbatim input even the tight profile read `@example.txt` despite `tools:[]`. Tight: file mention, `/clear`, `/compact`, `/model opus`, custom command and `!` text sent literally. Custom system still preceded by billing marker and SDK identity. User context still included cwd, OS, guidance, model and date.
- **Tools.** All 40 long-description Fleet schemas eager on wire, vs `ToolSearch` + placeholder with search explicitly enabled. No native declarations. `Explore`, `general-purpose`, `Plan` still listed even with `agents:{}`. Background control explicitly refused. 15 fabricated native/unknown calls mixed with one valid proposal yielded 15 tool errors, no task events, subagent, marker, edit or extra request. Rejected whole batch despite SDK success. Also rejected wrong type and dropped field. Explicitly enabling Bash wrote the marker before batch stop.
- **Switch and state.** Fork at last assistant UUID: Sonnet 4.6 → Haiku 4.5 with changed prompt, both calls and committed results, no private receipts. Old model reminder remained; CLI appended the new one **inside the last string tool result**. Not byte-faithful. Disabling persistence removed project transcript but not global config. Broken `.claude.json` prevented startup.
- **Auto-compaction.** Five launches, `--autocompact 100000`, synthetic prior usage 110k: baseline compact boundary and three requests on final launch (including summary work), tight one request with original history. At 205k tight failed locally with prompt too long. Fleet needs its own context strategy.
- **Turn cap.** With batch stop, two proposals in one request despite `num_turns > 1`. Without stop, cap 1 errored **after** stub invocation; cap 2 sent receipt back. Zero retries stopped a simulated HTTP 500 retry. Even at cap 1 and zero retries, a single synthetic `max_tokens` or `refusal` led to **a second request** to the same model. The fixture then returned `end_turn`. Do not treat this as a hard request or cost bound.

## Private model bootstrap (scratch)

From `probes/step`, Linux x64 glibc, Node 26 + npm 11, Python 3.14, Bash, GNU coreutils, `flock`, `ip`, unprivileged user, network and PID namespaces:

```sh
cache=$(mktemp -d)
env -i HOME="$cache" PATH="$(dirname "$(node -p process.execPath)"):/usr/bin:/bin" \
  npm ci --ignore-scripts --no-audit --no-fund
./run.sh "$cache/.npm"
```

Only dependency preparation uses the network. [run.sh](run.sh) clears the environment and runs [check.py](check.py) in `unshare -rn --pid --fork` with only loopback. Exiting the PID namespace kills remaining descendants, including on test timeout. Every spawn gets a fresh empty temporary HOME. One test server serves lockfile tarballs from the prepared npm cache and fake Messages SSE. The workspace starts without packages or a cache. No auth flow, service to deploy, live model or cloud access.

**One API, separate grants.** The host would open a private environment per configured provider/account, not per tool, model name or release. [bootstrap.py](bootstrap.py) gets only that bound `read/write/spawn` shape, not a selector. The local fixture uses atomic file replacement and finite subprocesses (stdin, captured streams and checked exit), not WIT or a real VM. The three source files stand in for plugin bytes. Agent ID comes from model context, never the prompt.

* **Install.** Hash the installer and source checksums. On a missing ready file upload identical bytes, then take a per-version `flock` inside the workspace, recheck, discard stale staging, verify inputs, `npm ci` without scripts, check the native executable and SDK import, then publish the directory by same-filesystem rename. No mutable `current`, no lock during inference. Two synchronized misses fetched the Linux binary once. SIGKILL after staging v2's ready file but before rename left v1 usable. A new open rebuilt v2 and resumed v1 history with a changed adapter prompt (same pinned SDK 0.3.353).
* **Session.** One fresh process per generation. Warm path: read marker, spawn, write a fresh opaque checkpoint; resume adds one read. Each agent has its own cwd, `CLAUDE_CONFIG_DIR` and token → session/cursor records. No implicit latest session. Two agents got separate proposals and resumed with committed results; checked the request bodies and on-disk JSONL for cross-talk. Foreign and traversal tokens failed before inference. Both versions used the same synthetic account file outside either tree. This proves retention of a dummy key, **not** CLI login persistence. Native credential storage, refresh races and whether auth can be separated from CLI config are untested. Don't share or clone an entire signed-in profile to solve this.
* **Tools.** Disable built-ins, settings sources and ambient MCP servers; grant only the in-process proposal stub. Stray `CLAUDE.md` instructions stayed off the wire. A planted `.mcp.json` and a fabricated `Bash` call created no file. Rejecting an unexpected tool in SDK output is too late to prevent execution. Without `maxTurns: 1` a repeatedly fabricated call caused multiple fake requests despite that rejection. With the cap, one.
* **Negative control.** The ordinary tool couldn't see `.fleet/account/dummy` by default but **could** reach `../private/.fleet/account/dummy`. Directories prevent mix-ups, not same-UID access. Require real backend isolation and never give the model's binding to an agent tool.

Trusted disk, lock and rename semantics assumed. The marker isn't an integrity scan or power-loss guarantee. No garbage collection, same-agent writer fencing, automatic inference retries, crash recovery after a lost reply, or general transcript reconstruction. The CLI includes environment details such as cwd in model input. Don't put secrets in paths.

## Original transport probes

Linux x64, Python 3.14, npm 11, Node 26 on PATH with npm next to the Node binary, bash, iproute2, coreutils, user namespaces. From here:

```sh
# Populate npm's default ~/.npm cache before the offline install.
npm ci --ignore-scripts --no-audit --no-fund
unshare -rn sh -ec 'ip link set lo up; python3 probe.py'
# Optional. Use unmodified agy 1.6.1 for the second path.
unshare -rn sh -ec 'ip link set lo up; python3 login.py test "$1" "$2"' sh \
  "$PWD/node_modules/@anthropic-ai/claude-agent-sdk-linux-x64/claude" /absolute/path/to/agy
```

**Generation.** The first command installs the pinned SDK/CLI into the empty home from the prepared package cache. Subsequent commands run a fresh Node process and an unmodified Claude Code subprocess with an isolated home, dummy key, loopback fake inference and in-process MCP. No active helper needs to survive a command. The only localhost HTTP listener is the test double for Anthropic. There is no listener in the adapter.

The first response proposes two tools. The second receives both committed results and proposes one more. The third receives its result and a steering message. The fourth sees a follow-up after an ordinary answer. All four calls check the actual Messages input. PostToolBatch stops the CLI after private proposal receipts. `forkSession` at the last assistant block on the next invocation removes those receipts and lets the original batch see structured tool results instead. No tool actually executes. Disposable process restart here tests a preserved disk, not loss of that disk. This is a version-specific optimization, not a guaranteed transcript-import contract. Forking repeatedly copies history and needs cleanup. For long conversations prefer warm sessions or a verified checkpoint plus portable suffix.

**Sign-in.** A long-running buffered command owns an unmodified CLI with open stdin, polls for its paste prompt and accepts another short command over a private local Unix socket. Tested with Claude Code 2.1.353 and agy 1.6.1: both reached a browser link and paste prompt without a PTY. Only the host part is observed by the test, then the commands are cancelled. A synthetic third program demonstrates a later reply to the original process. No credentials, real codes, authorization requests, new accounts, keyring state or billing. A production design needs a private, short-lived login channel, no logging of sign-in material, explicit cancellation, bounded attempts and authentication status verification. The fixed socket and arbitrary command parameters in this local test are not production interfaces.

**Limitations.** No real Sprites VM, wake or proxy, token persistence, real subscription or CLI behavior after login. The buffered wrapper cannot deliver live previews by itself. The process-per-call path adds startup cost. The fixture uses npm's populated cache, so timings are not representative of a cold VM. No claim that any generic provider grants private isolation or that role-selected workspaces are safe places to run these commands.
