# Can Fleet control stock agy ACP?

**Keep print for [#122](https://github.com/halo-org/fleet/pull/122).** On Linux x64
1.6.1 I found no supported ACP opt-out for title inference or command expansion.
There **is** a useful error signal outside ACP: the documented `Stop` hook. It
recognizes failures of the main loop, not all incomplete responses or failures
of other requests. No plugin changes here. This follow-up uses the Node
revision `4d975c5` of #122, not the earlier Python baseline in README.md.

## What T3 Code actually does

I inspected `pingdotgg/t3code` main at `64c0efd6cbbda6866586c0c70b358f1208014f77`
on December 22, 2026. Source only, not a T3 runtime test.

- [User guide](https://github.com/pingdotgg/t3code/blob/64c0efd6cbbda6866586c0c70b358f1208014f77/docs/user/providers-antigravity.md): native `/plan`, attachments, and a caveat about titles with global MCP. That caveat concerns **T3's own helper**. [AntigravityConfig](https://github.com/pingdotgg/t3code/blob/64c0efd6cbbda6866586c0c70b358f1208014f77/apps/server/src/provider/acp/AntigravityConfig.ts#L96) checks global hooks/MCP before [AntigravityTextGeneration](https://github.com/pingdotgg/t3code/blob/64c0efd6cbbda6866586c0c70b358f1208014f77/apps/server/src/textGeneration/AntigravityTextGeneration.ts#L112) launches a separate helper in a temp cwd. Not an ACP switch. `global` below still got a native title.
- [Adapter](https://github.com/pingdotgg/t3code/blob/64c0efd6cbbda6866586c0c70b358f1208014f77/apps/server/src/orchestration-v2/Adapters/AntigravityAdapter.ts#L216) and [session metadata](https://github.com/pingdotgg/t3code/blob/64c0efd6cbbda6866586c0c70b358f1208014f77/apps/server/src/provider/acp/AntigravityAcpSupport.ts#L101): append instructions if advertised and eagerly declare a named MCP server on sufficiently new versions. Not literal-prompt or title controls.
- [TurnOutcome](https://github.com/pingdotgg/t3code/blob/64c0efd6cbbda6866586c0c70b358f1208014f77/apps/server/src/provider/acp/AntigravityTurnOutcome.ts#L432) checks new steps in a native SQLite session log, including step types and error payloads. [PromptFailure](https://github.com/pingdotgg/t3code/blob/64c0efd6cbbda6866586c0c70b358f1208014f77/apps/server/src/provider/acp/AntigravityPromptFailure.ts#L15) also checks process logs for disk-full exits. These are not ACP contracts. I didn't read native storage or use either technique.

## Controls and observations

Google documents [automatic titles and native commands](https://antigravity.google/docs/ide/extensions/acp/).
See the [settings schema](https://antigravity.google/schemas/v1/settings.json),
[CLI changelog details](https://antigravity.google/api/changelog-details/cli.json)
(1.2.14 attachment-aware titles, 1.5.2 print exemption, 1.5.15 slash handling
with attachments, 1.5.26 eager MCP, 1.5.29 Flash Lite), and
[hooks](https://antigravity.google/docs/hooks/). These are rolling sources;
the executable is pinned. Negative controls outside their documented scope
are tests, not proposed configurations.

All ACP handshakes used protocol 1, `clientInfo` name `fleet`, title `Fleet`,
version `0.0.0`, and `clientCapabilities.session.notices: {}`. No filesystem
or terminal capabilities. `initialize` advertised `_meta.antigravity` tier,
system prompt append, auto review and turn usage. No `sessionCapabilities.title`:
[ACP forbids calling `session/set_title` in that case](https://agentclientprotocol.com/protocol/v1/session-titles).
Even rename precedence wouldn't promise zero inference. `session/new` offered
`model`, `thought_level`, `mode`. No documented prompt-level `_meta` opt-out
found. No invented keys, alternate identities or hidden flags.

### Title and slash commands

In `~/.gemini/antigravity-cli/settings.json`, in addition to the fixture's provider and permissions:

```json
{
  "title": { "enabled": false },
  "disableSlashCommands": true
}
```

`baseline` has neither, `title` only the first, `slash` only the second,
`both` both. The schema describes **terminal window** titles and **print**
expansion respectively. ACP ran with `--disable-telemetry`, a limited profile
and `--include-default-customizations=false`. It still advertised plan, learn,
usage. `flags`: passing `--disable-slash-commands` or `--settings` after `acp`
separately failed parsing (exit 1). Neither appeared in `acp --help`. I didn't
test placing root flags before the subcommand. `worker`: the documented `--process-per-session`
failed `session/new` with `-32603` because this chroot has no `/proc/self/exe`.
I didn't relax isolation. All prompt observations use single-process ACP.

- `both`: sent `HELLO /plan world` and a 1px PNG. At 263 ms the no-tools
  `gemini-3.1-flash-lite` title request contained **`HELLO /plan world/plan` and
  the identical PNG**. `PreInvocation.lastUserInput` at 654 ms already had the
  suffix. At 674 ms `gemini-3.1-pro-preview` got both plus `<PLAN>` instructions.
  `session_info_update.title` was `TITLE_MARK`. Prompt usage **18**, not 18 +
  the title's synthetic 107. These are fixture counts, not billing.
- Same extra destination and expansion with either setting alone for the
  relevant input, with global MCP configured and listed, and with `agentMode: ""`,
  `historySize: 0` and `session/set_mode(default)`. `image` sent just the PNG;
  both requests carried it. `leading` put the image first then `/plan START_MARK`:
  no extra suffix needed, but `<PLAN>` still appeared. Comparing text alone misses this.
- `blocked`: a `PreInvocation` hook returned `terminate` and an injected error.
  **Zero main calls, one title with the PNG** (254 ms vs hook at 638 ms).
  `Stop` reported `TERMINAL_CUSTOM_HOOK`. The title update was read after
  the prompt reply. This hook is too late for a data-release check.
- `title-400`: the fake rejected every title request. Two identical title inputs
  ~1 s apart in this run despite `AGY_CLI_MODEL_API_MAX_RETRIES=0`. Main answer,
  usage and `Stop` looked normal. The process exited 567 ms after request two;
  this doesn't establish a retry count or schedule.
- All three print controls sent `/plan START_MARK` without media. With neither
  setting nor flag (`print-baseline`), Gemini received `<PLAN>` instructions.
  With the file setting alone (`print`) or flag alone (`print-flag`), it
  received the literal line **without** planning instructions. No print title
  request. This is **text only**, not a way to support inline images on print.

### Did the ACP request metadata do anything?

`eager` and `eager-400` sent this in `session/new` with an inert session stdio
MCP server named `fleet` (not a global server):

```json
{
  "_meta": {
    "antigravity": {
      "systemPrompt": { "append": "FLEET_APPEND_MARK" },
      "eagerMcpServers": ["fleet"]
    }
  }
}
```

`lazy` omitted `eagerMcpServers`. `all` replaced it with `forceAllToolsEager: true`.
The main system instruction contained the marker in all four. Only the named
list changed the observed declaration from `call_mcp_tool` to `mcp_fleet_test`;
resource helpers and `manage_task` remained. No claim about other placements,
other profiles or dispatch. Waited for the fixture's list marker plus 100 ms,
not a readiness contract. **All four** still expanded `/plan` and sent the
image to both models. Even the eager case with main HTTP 400 ended `end_turn`.
These fields have real effects, but don't solve these blockers. Direct names
would also break #122's wrapper-only guard and step checks.

### Failures

No [notice](https://agentclientprotocol.com/protocol/v1/prompt-turn#session-notices)
updates observed; even error severity wouldn't constitute failure. All ACP
processes below exited 0 after stdin close. Hook data came from separate
commands, **not** from the protocol. Like #122, the custom agent refers to a
sibling hook file via [agent frontmatter](https://antigravity.google/docs/subagents/)
(`hooks: [watch.json]` in `~/.gemini/config/agents/limited.md`).

| Fake or input | ACP | Root `Stop.terminationReason` |
| --- | --- | --- |
| HTTP 400, 429, 503; 400 after a prior completed prompt | Warning as assistant text, `end_turn`, no usage on failed prompt | `ERROR`, diagnostic string in `error` |
| `echo`: HTTP 200, model STOP without usage, exact 400 warning as its answer | Same entire `agent_message_chunk` update, including `step-1`, and same prompt result as 400 | `NO_TOOL_CALL` |
| `tool-400`: metered call, inert MCP error returned to model, then HTTP 400 | Failed tool update, warning, `end_turn` **with 18 tokens** | `ERROR` |
| `short`: partial SSE then body shorter than Content-Length | Partial answer, network warning, `end_turn` | `ERROR` (unexpected EOF) |
| `eof`: same partial SSE, legal close-delimited body, no model finish | Partial answer, `end_turn`, no usage | `NO_TOOL_CALL` |
| `limit`: MAX_TOKENS then successful replacement | Both attempts, `end_turn`, 46 tokens | `NO_TOOL_CALL` |
| `bad-image`: invalid base64 | RPC `-32602`, no inference | No hook |
| `cancel` during partial output | `cancelled` | No Stop observed before exit |

Do not parse assistant text, presence of usage, or a zero exit as proof of
success. `Stop` provides a typed reason, **not** typed HTTP details. `later`
had two stops with `executionNum: 0`; conversation ID and execution number
aren't prompt IDs. A future ACP owner could serialize prompts and join trusted
root hooks with the outstanding prompt, reject mismatches and treat missing
or ambiguous evidence as unknown. A hook can fail or be lost. No overlap,
background work, crash durability or exact delivery claim here.

## Recommendation for Fleet

Keep [#122's Node print worker](https://github.com/halo-org/fleet/blob/4d975c52b14ac6402c8ffd4a22c3b55a09041fe2/fleet-plugin-agy/runtime/native.mjs)
with `--disable-slash-commands`, references only and existing MCP handoff.
`print-400` got `error_message`, `ERROR`, exit 3 and `AGY_ERROR:` JSON on
stderr. The worker currently rejects unexpected steps and ignores stderr;
that diagnostic isn't propagated automatically. If improving diagnostics,
keep them bounded and redacted; don't change completion or retry policy here.
Neither interface proves a complete stream. For a native UI, authorize the
extra destination **before** submission or don't send the prompt. Ask upstream
for explicit no-title inference, literal prompt and structured prompt failure
controls. Don't substitute a DB parser or guess at escaping native commands.

## Reproduce

On a disposable Linux x64 VM use the [same pinned download and launcher](README.md#reproduce)
as `f08b972`. From this directory, with that `d`:

```bash
./run.sh "$d/antigravity" --controls > "$d/controls.jsonl"
grep -c '"pass"' "$d/controls.jsonl" # 32
# Or select cases:
./run.sh "$d/antigravity" --controls both blocked eager 400 echo tool-400
```

**Only use run.sh.** Same SHA-512 check, `env -i`, user/network/mount/PID
namespaces, only loopback up, tmpfs chroot, dropped capabilities, private temp
home and cwd per case, updates off, dummy key checked by fake Gemini. No real
authentication, credentials, cloud, billing, CLI modifications, native history
access, Fleet runtime or T3 execution. Scripted MCP only. See also `fc4cb75`
(Fleet scheduler comparison) and `80da260` (Node ACP probe).

[controls.jsonl](controls.jsonl) selects observations from one run. Rows are
`[case, elapsed_ms, channel, value]`. `peer` summarizes actual tool names and
append marker; `in:*`, `out:*` and `error:*` are **fixture only**. `hook` is
read after exit with `[hook_elapsed_ms, stdin]`; use the inner time. `pass`
counts main and title requests. `flag:error` keeps only the last output line;
`in:1:excerpt` keeps the request line, user request block, presence of `<PLAN>`
in the first text part and the remaining parts. Full runs include omitted
frames, settings, IDs, commands and model inputs. Times, chunking and
background activity vary.
