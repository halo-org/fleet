# Forking at a Fleet checkpoint with agy 1.6.1

**Yes for an earlier completed native turn. No for an arbitrary Fleet commit.**
The selector takes the **end of the turn containing the step**, not an inclusive
slice through that step. The same ID captured at a held MCP call gave different
histories depending on when we forked. The live child didn't wait for or
receive the parent's reply.

This is a stock CLI experiment, not a change to [#122](https://github.com/halo-org/fleet/pull/122).
The harness stands in for the worker. It remembers candidate checkpoints before
letting native history run ahead, then tests them on that same home. No Fleet
store, scheduler, production hooks or real tools. The only effect is appending
`write` to a separate fsynced journal. The fake Gemini endpoint is the test
oracle, **not** an interface the adapter needs or has.

## Wire and identity

`initialize` reports version 1.6.1 and `sessionCapabilities.fork: {}`. The
**bundled `agy changelog`** (1.5.28 entry) describes a JetBrains Air extension
“to branch after the turn containing that message”. Send nested
objects, for example (substitute the original ID and absolute cwd):

```json
{
  "jsonrpc": "2.0",
  "id": 3,
  "method": "session/fork",
  "params": {
    "sessionId": "<source>",
    "cwd": "<workspace>",
    "mcpServers": [],
    "_meta": {
      "jetbrains": {
        "air": {
          "fork": {"messageId": "step-5"}
        }
      }
    }
  }
}
```

- Use `result.sessionId` for the new active session. We saw no inherited
  messages on fork. `session/load` replays a session instead. Prompting the
  original after prompting children still saw its own tail, not child work.
- **Fail-open controls:** omitting the selector, sending `params.messageId`,
  or sending a literal `"jetbrains.air.fork"` key under `_meta` all succeeded
  and retained the stale tail. With the nested shape `gem-1`, `bad` and
  `step-99` gave `-32602`. A successful RPC or fork capability alone does not
  establish a cut. Pin and test the version.
- Record **source session ID + `messageId`**, tied to the exact Fleet prefix.
  In `stale`, live and post-SIGKILL load agreed on `BASE=step-1`, synthetic
  `PLAN` thought and `PRE` text both `step-3`, `FINAL=step-5`, `TAIL=step-7`.
  These are session-relative positions, not content IDs. The branch from
  `BASE` used `step-3` for `CHILD` instead. Don't use text matching (the lab
  uses unique labels to check observations), count visible messages or infer
  completion from a chunk. See also [partial vs final](CRASH.md).
- Replayed user chunks and `tool_call` had no `messageId`. With only a call
  (`silent`), no agent chunk for the proposal even on replay. Its ACP
  `toolCallId` was the Gemini ID `gem-1`, not a fork ID. MCP had the session
  ID but no such call ID or message ID. Trying `step-2` (user), `step-3`
  (proposal) and `step-4` (tool) all included the **whole** second turn.
  Even `step-0` included `BASE`, not an empty pre-submission checkpoint.

## What the next model actually got

`stale`: complete START, then WORK with a held write, then an unwanted STALE
turn. SIGKILL the CLI after its final prompt reply. Start fresh, load, then
fork from the saved IDs. Each check sends a new prompt. Below are projections
of the real `contents` (U = user, other text = model). Call and result are
native `functionCall` and `functionResponse`, both model role and `gem-1`,
not text. The dummy thought isn't a text message in the follow-up.

```text
step-1       U:START BASE U:BRANCH
step-3       U:START BASE U:WORK PRE call output:RECEIPT FINAL U:BRANCH
step-5       U:START BASE U:WORK PRE call output:RECEIPT FINAL U:BRANCH
no selector  U:START BASE U:WORK PRE call output:RECEIPT FINAL U:STALE TAIL U:BRANCH
load parent  U:START BASE U:WORK PRE call output:RECEIPT FINAL U:STALE TAIL U:ORIGINAL restart
```

So `step-5` kept the desired result and answer and dropped both later
messages. **`step-3` also kept the later result and answer**, even if Fleet
had committed only the proposal. On the `step-5` child, `session/set_model`
with `gemini-3.6-flash-low` changed the observed request path to
`models/gemini-3.6-flash:streamGenerateContent` with that same prefix and a
native `USER_SETTINGS_CHANGE` notice on the new message. The parent still
requested `gemini-3.1-pro-preview`. This tests local request
selection, not service support, cross-provider import or cache reuse.

**What a client can check.** At the end of `stale` we forked another child
at FINAL and killed ACP immediately after the fork reply, before prompting it.
Fresh `session/load` on the child replayed only START and WORK as user text,
the same agent IDs through FINAL, and completed `gem-1` with RECEIPT. Its
next inference ended in `FINAL U:REOPEN restart`, no STALE or ORIGINAL. A
client could check this visible prefix. Replay isn't proof of exact model
input or completion in general (see [partial streams](CRASH.md)).

**Steering matters.** In `overlap`, a second ACP prompt during the hold
returned control from the first (`end_turn`) before release. In `hook`, a
print `PreInvocation` injected a user step on the follow-up as in 359cd91.
Both sent `call, output:RECEIPT, U:STEER` to the next inference. After FINAL,
STALE and restart, forking on PRE retained the receipt but **excluded STEER
and FINAL**. Forking on FINAL included both. A new native user input divided
the history even within one Fleet turn. This isn't a way to cut before the
result, nor a reason to inject synthetic messages.

## Held RPC and effects

| Case | What happened after the hold | Child input after the call |
| --- | --- | --- |
| `live` | Fork on PRE with parent still blocked | `{"output":""}`, then U:BRANCH |
| `live` again | Answer original RPC, finish, add STALE, fork same PRE | `{"output":"RECEIPT"}`, FINAL, U:BRANCH |
| `before` | Kill before effect, load, fork on PRE | `{"error":"Tool execution was canceled"}`, U:BRANCH |
| `after` | Sync effect, kill before reply, fork directly after initialize without load | same cancellation |
| `retry` | Sync effect, kill before reply, load, fork on PRE | same cancellation |
| `lost` | Print call only, sync effect, kill before reply, load, fork at active tool index | same cancellation |

`live` is particularly dangerous: empty **output**, not an error or a wait.
The source prompt was still pending and its own next inference received the
real receipt. Prompting the first child **again after release** still sent
empty output, then `U:BRANCH CHILD U:AGAIN`. No automatic second MCP dispatch
observed. `before` and `retry`
replayed a failed tool with no output, with **zero vs one** effect. In `retry`
we also forked at BASE, explicitly resubmitted WORK and scripted the same call
and ID again. New child MCP dispatch, `output:SECOND`, journal `[write, write]`.
The parent still saw cancellation. Rewinding context cannot undo the first
write or tell whether a retry is safe.

## Headless bridge and Fleet implications

`print` uses three separate `--no-server` stream-json jobs, resuming the
same conversation. Print exposes `conversation_id` and `step_update.step_index`,
not an ACP `messageId`. Formatting `step-N` from observed indices worked here.
`session/load` confirmed BASE 1, PRE 4, FINAL 6 and TAIL 9. The internal restart
notices cost steps too. The active tool had index 5. MCP arrived at 0.806 s
and the active print event at 0.817 s in one run; **don't assume it is already
available at callback time**. The fixture waits for both. In `lost` even a
call with no preamble had an active print tool index, but no replayed agent
message for it.

After SIGKILL, ACP forks at 4, 5 and 6 in `print` all preserved the same
through-FINAL prefix. We also closed ACP after creating an **unprompted**
child at 6, then used print `--resume` on each ID independently:

```text
child  U:START BASE U:WORK restart PRE call output:RECEIPT FINAL U:RESUME restart
source U:START BASE U:WORK restart PRE call output:RECEIPT FINAL U:STALE restart TAIL U:RESUME restart
```

`lost` repeated the bridge at 5. Both requests had cancellation, not a pending
call. `--resume` selects a conversation, not a cut. No equivalent message
selector was apparent in print help.

For 74415e8, consider **explicit branching at a known completed boundary**
after fencing the old owner and reconciling the suffix. Save the native
position with a compatible session, scope and Fleet commit, not just a mutable
session or the worker's latest response. That adapter doesn't currently save
this mapping. Verify the branch before promoting it. Keep the old history.
This may recover context after a stale advance or let a user switch native
models. It doesn't transfer foreign history or recover a missing native home.

Keep the live owner for held calls. Don't relax the stall on lost RPCs or
ambiguous delivery. Reconcile committed events and tool-side receipts or
idempotency keys before further work. No atomic Fleet/native commit, rollback,
exactly-once effect, billing or power-loss guarantee. No multi-round or
parallel tool turns, fork of a fork, compaction, concurrent writers,
subagent recovery or other versions tested.

## Reproduce

From `probes/agy` use only `fork.sh` in a disposable Linux x86-64 VM with
merged `/usr`, `/usr/lib64`, chroot and the [pinned binary and prerequisites](README.md#run).
The launcher uses the chroot from fbd096a: SHA-512 check, `env -i`, private
network with only loopback, tmpfs, read-only probe and system binaries, no host
homes. Fresh HOME and empty cwd per case. Dummy key checked on mock requests,
updates off, no live auth, cloud, inference proxy or history edits.

```sh
./fork.sh /path/to/antigravity >trace.log 2>&1
grep -E '^===|^PASS| history | ids | journal ' trace.log
# Or select cases:
./fork.sh /path/to/antigravity stale live before after retry print lost
```

`gemini.in` logs request paths and contents including auxiliary title calls.
`history` checks ordered loop inputs, roles, call arguments, IDs and results
without the dynamic wrappers. `checkpoint` logs the candidate before release.
`journal` is independent of the native session. Compare [the earlier crash
probe](CRASH.md) (6eae73d) for cancellation and partial streams.
