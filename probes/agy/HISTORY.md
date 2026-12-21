# agy as Fleet Models: recovery and compaction

**Use Fleet history, not a conversation ID, as the recovery source.** I found
native continuation but no supported arbitrary structured history import or
hard switch to disable checkpointing in CLI 1.6.1. The fallback below works
mechanically, not equivalently: it pays for replay and loses role separation.
Over budget, core can drop old messages **before** the summary is made.
Those messages stay in the log but aren't represented in the replacement.
I would not ship it as faithful replay.

## Reproduce

Use the pinned unmodified executable and Linux setup in [README](README.md),
plus Rust 1.98 and Cargo. From `probes/agy`:

```sh
./run.sh /path/to/antigravity history
# Or select cases:
./run.sh /path/to/antigravity history resume receipts fleet
cargo test --locked # existing core EventLog and ModelRequest tests only
```

The wrapper builds a separate scratch crate, verifies the binary, then runs
inside `env -i` and network, PID, user and mount namespaces. Only loopback
is up. The CLI uses `--no-server`, a dummy key, disabled updater and temporary
home, workspace and temp directory. Only explicit controls reuse homes.
The Fleet path deletes each home **before** returning a result, even on
errors. No session files or CLI IDs are needed on the next call. The cleanup
checks are home removal and a failed resume from a clean home, not a scan for
stray files or processes. The namespace and temporary mounts die with the lab.
No live provider, credentials, SDK, database edits or private agy protocol. The fake
Gemini observes requests; the Rust provider cannot inspect them.

## Native controls

Direct API-key mode, `gemini-3.1-pro-preview`. `--resume` aliases
`--conversation` in the pinned CLI's `--help`.

| Case | Observed at the CLI and loopback Gemini |
| --- | --- |
| `replay` | NDJSON `event: assistant` was ignored with exit 0 and no request. A `tool_result` block failed. `event: user` with `message.role` assistant or tool ran a new **user** turn each time. This matches the user-turn interface in the [headless docs](https://antigravity.google/docs/cli/headless/), not a history setter. |
| `resume` | Across processes `--resume ID` kept history, including native `finish` call/result. `--agent other` still sent the **old** system prompt. A fresh job with `other` sent the new one. Input usage was cumulative (10 then 20). After home deletion the same ID failed with `not found` before any Gemini request. |
| `receipts` | Following `explore/batch-boundary`, two identical MCP proposals got inert receipts, then a PostInvocation stop. One request before restart. On `--resume`, the two native responses still held the receipts with their original IDs. Committed results supplied in reverse order were user text, not replacements. No MCP re-execution. |
| `resume` with `-p /compact` | A separate inference made a checkpoint. Its summary appeared in the **next Gemini input**. CLI `response` was empty and `structured_output` repeated the previous answer. `agy conversations compact` is disk maintenance (`--help`), not this operation. |
| `auto` | With synthetic first-turn `promptTokenCount` 850,000, the next turn checkpointed by default and with `AGY_CLI_AUTO_COMPACT_OVERRIDE=0`. `100%` prevented it there, **not** at 995,000. Checkpoint meant two more requests instead of one. The bundled `agy changelog` describes a threshold override, not an off switch. |
| `budget` | `1%` and 100,000 bytes produced `no messages fit` before inference. `100%` and ~300 KB sent only ~192 KB with a truncation notice, losing the tail despite `SUCCESS` and no checkpoint. On a resumed Gemini token-limit 400 we saw exit **0**, `ERROR` and stale structured output. |

Even compatible resume would need a private immutable checkpoint per committed
prefix (or equivalent isolation), binding to compatible role, tools and model,
accounting by deltas and cleanup on failed or conflicting attempts. A mutable
session can advance past Fleet's committed history. Don't use `--continue`,
assume a stop hook is fail-closed or issue a bare ID as a continuation.

## `fleet`: exercise recovery

`src/models.rs` implements `Models` for a text-only fixture. `src/main.rs`
compiles core's actual `EventLog` and `ModelRequest` by path and drives
`prepare`/`recover` over synthetic events. It stands in for the runtime and
store, not for the CLI. `history.py` launches print jobs with a `finish` schema
for either text or a summary. It checks the projection against Gemini input.

- A foreign continuation returns `InvalidContinuation` before any launch.
  Rebuild sends ordered JSON as one user message under the current role.
  It keeps text, readable provider tool content, two calls with identical
  arguments and distinct IDs, detach, error and structured output, tool-origin
  notice and late result. It omits all reasoning, opaque payloads and old tokens.
  Escaping `<` keeps literal tags out of the CLI wrapper. No tool execution.
  A subsequent request can encounter that
  same older token again until a compaction covers it.
- Under a changed role, a synthetic Gemini token-limit 400 triggers
  `ContextTooLong` then `compact` with custom instructions. A second overflow
  on compaction drops the oldest message, preserving the latest client input
  and tool group. Success returns `ModelInput::Compaction` with readable
  content and no opaque state. A new role sees only that replacement. A
  synthetic 24,000-token prompt there triggers proactive compaction on the
  next request, including that summary and subsequent messages.
- Substituting an opaque-only foreign checkpoint triggers `InvalidCompaction`,
  rebuild **and recompaction** from the original log, including the dropped
  message. An oversized tool result instead trips a local 128 KiB replay guard
  on both generate and compact. Core trims tool text; the only Gemini request
  in that case sees the omission marker and retained tail.

The guard and 32K/24K model budgets are experimental, not guaranteed safe
limits. `budget` also checks an intact ASCII message one byte below 128 KiB
at `100%`. A single irreducible input may still fail. Do not classify arbitrary
400s as overflow. This tests fixed error strings, one inference per successful
Fleet job, simulated usage, and a canned summary, not summary quality, real
billing or cache hits. No production transport, cancellation, blob support,
new tool proposals or security boundary here. JSON labels don't confer native
roles or protect against prompt injection. A real adapter would need bounded
I/O, verified per-job usage and a strategy for detecting silent input loss.
