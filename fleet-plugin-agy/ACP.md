# ACP vs print for Fleet Models

**Keep `-p` for #122.** ACP works through the same commit boundaries. It
provides a useful view of native history, not a better commit protocol. On
stock Linux x64 1.6.1 it also sent user text to a second model for a title,
interpreted slash commands and needed more bookkeeping for usage. Consider
ACP separately for a UI that needs rich session events.

## Reproduce

Use only the [offline launcher](README.md#offline-verification) in a disposable
VM. Run it in separate checkouts of the two scratch commits. `68b4e10`
exercises print on the Python baseline `74415e8` with stricter assertions.
This commit exercises ACP. Use separate build directories. The test
binary embeds the launch fixture and the component embeds the driver. Don't
mix them. No login, live service or account. The fixture checks the executable
SHA-512, clears the environment, masks homes, mounts disposable storage, uses
loopback only and checks a dummy key. Updates are off. The only Gemini is a
scripted SSE server, never part of the adapter.

Final verification: one run on the print tree and three on the ACP tree.
All three cases passed in each run: two completed turns, cold recovery and
lost callback, and refusal of a native tool. The original `74415e8` launcher
also passed its two cases before the comparison changes.

## Same Fleet path

`fleet_core::run`, redb, the Wasm host and the Wasm Models provider ran the
same two turns on each driver. No changes to scheduling, WIT or the worker's
commit protocol. ACP uses one stdio process per task. The setup requests are
`initialize`, `session/new` or `session/load`, and `session/set_model`. The
session checkpoint precedes the only `session/prompt`. No overlapping prompts,
`session/cancel`, inference proxy or synthetic tool replies.

The fixture checked these additions to the actual Gemini inputs, in order:

```text
#1 START_MARK
#2 gem-1 square(7), output {"square":49}, FIRST_MARK, SECOND_MARK
#3 gem-2 square(49), error Encountered error in tool execution: Too large
#4 ANSWER, QUEUE_MARK
```

This is a projection, not byte equality. It omits stock metadata and the
restart notice seen on ACP. It doesn't compare restart notices across drivers.
The second argument came from the first native result.
Each callback stayed open across `Yield`. The tool checked its call was already
in Fleet history before executing. The first result and both steering inputs
were committed, Fleet stalled for confirmation, and exact and divergent retries
were exercised before reopening the store. On approval, the next root
`PreInvocation` injected both steers. The queue did not reach the first turn.
The test checked the three compactions, distinct calls, results, `ANSWER` and
`NEXT` and two completed turns. The classification ambiguity in #122 remains:
Models cannot tell steering from new input after interruption.

## Usage

The fixture varied counts at each inference. Both adapters committed the same
numbers. Read is included in input, thinking in output. No cache writes were
observed.

| Fleet response | Input | Read | Output | Context | ACP running total |
| --- | ---: | ---: | ---: | ---: | ---: |
| First call | 10 | 2 | 7 | 17 | 17 |
| Second call | 15 | 3 | 8 | 23 | 40 |
| ANSWER | 20 | 4 | 9 | 29 | 69 |
| NEXT | 25 | 5 | 10 | 35 | 35 |

Print supplied completed step counters. ACP `usage_update` supplied a context
gauge (`used`) and `_meta.antigravity.turnUsage`, cumulative **per prompt**.
The terminal reply repeated the totals (69 then 35), not a new charge. The
worker subtracts the previous snapshot at each yield, adds cache reads to
uncached input and does not add `thoughtTokens` again. It ignores the load-time
gauge without turn counters. This depends on native extensions and update ordering. An MCP
request can race stdout, so we wait for the ACP tool announcement too. That's
a consistency check, not a durable join: the MCP request doesn't identify the
ACP call. Missing announcements can stall and late usage can cross a boundary.

ACP made **one additional** no-tools `gemini-3.1-flash-lite` title request
with `START_MARK` despite telemetry being off. Its scripted 71 tokens did not
appear in the prompt totals. Print made only the four loop requests. These
are observations of reporting, not live billing estimates. The worker permits
late `session_info_update` metadata while waiting for clean exit. We saw title
notifications at different times, not a confirmed notification after the final
reply. The cache-write mapping assumes a separate, additive count and wasn't
validated against a nonzero native value.

## Restrictions and fidelity

- Both had the Fleet system prompt and tool schema. Both still declared
  `call_mcp_tool`, `list_resources`, `read_resource` and `manage_task`. A real
  `list_resources` proposal failed the generation on both paths with
  `unexpected native tool`. This is output detection, not proof of a hook
  denial or absence of side effects. No client filesystem/terminal capabilities
  or approval of ACP permission requests. Hooks and profiles aren't isolation.
- In a separate raw stdio check in the same isolated setup, ACP rejected
  `--disable-slash-commands` (exit 1). Even with
  `--include-default-customizations=false` it advertised plan, learn and usage.
  For a single text block `HELLO /plan world`, `session/load` showed the original
  text, but the title request, hook and model saw `HELLO /plan world/plan`.
  Model input also had planning instructions. That change persisted on reload.
  This manual probe isn't part of the committed launcher. Selected observations
  from a fresh session followed by a new process, `session/load` and `QUEUE`:

  ```text
  acp --disable-slash-commands: Error: flags provided but not defined: -disable-slash-commands
  ACP PreInvocation.lastUserInput: HELLO /plan world/plan
  ACP load user_message_chunk:     HELLO /plan world
  ACP next Gemini USER_REQUEST #1: HELLO /plan world/plan
  -p  PreInvocation.lastUserInput: HELLO /plan world
  ```

  The scratch worker stalls on the three known substrings (case insensitive)
  and rejects unfamiliar command advertisements. This can block benign paths
  and isn't a reliable way to disable native expansion. The automated test
  checks the refusal, not a native fix.
- After clean exit the new ACP process loaded the same ID. Before the load
  reply it replayed START, completed gem-1 with `{"square":49}`, both steers,
  failed gem-2 with `Too large`, then ANSWER. The adapter discards replay, not
  the stored Fleet events. Gemini #4 independently confirmed native continuity,
  including the wrapped error. Print `--resume` also preserved this history.
- **Loss is different.** Both could reopen an unsubmitted checkpoint. After
  owner loss with the first result already committed but the RPC unanswered,
  both stalled without a new inference or duplicate Fleet effect. A separate
  diagnostic ACP `session/load` after shutdown showed gem-1 **failed with no
  output**, even though Fleet had 49. No new prompt. Replay cannot reattach the
  lost RPC or establish that an effect did not happen.

This is consistent with the prior probes: overlapping prompts can reorder
(`fbd096a`), replay is not an execution receipt (`6eae73d`), and ordered text
injection is possible at the next invocation on either interface (`359cd91`).
We tested one SSE frame per answer and short text steers. Echoes split into
multiple chunks or normalized by agy could fail the exact echo check. No
claims about arbitrary history import, concurrent tools, partial responses,
real permissions, authentication or other versions.
