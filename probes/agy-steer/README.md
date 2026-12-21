# Fleet as a UI for stock agy 1.6.1

**Use one long-lived `agy acp` stdio session. Queue locally. Offer a concurrent
`session/prompt` as best-effort steering, not interruption or guaranteed delivery.**
agy owns the conversation, model requests, tool execution and follow-ups. No
`Models` adapter, inference proxy, delegated outer turn or Fleet scheduler change.
[client.py](client.py) only talks to CLI pipes. The fake Gemini and inert MCP
server in [fixture.py](fixture.py) are instruments for the experiment, not UI
interfaces. Based on `scratch/agy-native-loop` (8e958dc) and
`scratch/agy-delegated-tool` (ae76d2a).

## Reproduce

Use a disposable Linux x86-64 VM with a merged `/usr`, `/usr/lib64`, Bash,
`/usr/bin/python3` 3.11+, iproute2, chroot and util-linux with unprivileged user,
network, mount and PID namespaces enabled. From this directory, use **only**
`run.sh`. Supply the unmodified executable or first fetch the pinned public
release from the prior probes (only the download needs networking):

```bash
set -eu
d=$(mktemp -d)
echo "Traces and executable in $d; remove after inspection"
curl -q -fsSL https://storage.googleapis.com/antigravity-public/antigravity-cli/1.6.1-5833254750781440/linux-x64/cli_linux_x64.tar.gz -o "$d/agy.tar.gz"
echo "30b9f46b8d3574f6b264ea4599d98ef026e32b46e0bcb1605221d8e2796968adf7ab5e5fafefde73719bca5fc3cc481fdc2716061d0463c76961533e3ebcf2c0  $d/agy.tar.gz" | sha512sum -c -
tar -xzf "$d/agy.tar.gz" -C "$d" antigravity
./run.sh "$d/antigravity" > "$d/trace"
grep -E '^(===|PASS)|history +|still held|load.users|stopReason' "$d/trace"
# Or select/repeat cases:
./run.sh "$d/antigravity" acp/tool/mixed acp/text/steer-reload print/propose/stream
./run.sh "$d/antigravity" $(for i in {1..20}; do echo acp/tool/{burst,paced}; done) > "$d/order"
awk '/^===/{name=$2} /still held/{held=$4} /steer.order/{print name,held,$3,$4}' "$d/order" | sort | uniq -c
```

The launcher checks the executable SHA-512 before running anything from the
archive. `env -i`, one loopback-only network namespace for CLI and fixtures,
tmpfs chroot with read-only probe and system binaries/libraries, host homes
hidden, no `/proc` mount or shared server. Fresh HOME and empty cwd per case.
Only a dummy key (checked on requests), auto-update off, ACP telemetry disabled.
Reload keeps that case's home across two processes. No credentials, login, cloud
backend or real inference. This is not a production sandbox.

## What crossed the boundary

Cases are `interface/blocked phase/action`. `probe.py` asserts both UI events
and **what agy actually sent**. Times are seconds from case start. `rpc#N`
identifies a JSON-RPC request; `in#N` counts Gemini loop requests. `history`
projects test markers from each `gemini.in#N` request's `contents` in order.
A separate no-tools title request is `aux`.
Consumption here means inclusion in model input, not obedience. Replies are
scripted. Excerpt of `acp/tool/mixed`, with metadata shortened:

```text
rpc#3 prompt START_MARK → in#1 → tool_call gem-1 → MCP blocked
UI holds QUEUE_MARK locally, sends rpc#4 prompt STEER_MARK
0.449  rpc#3 end_turn; rpc#4 pending, only one loop request, no MCP reply yet
0.449  release MCP → tool_call_update completed
0.458  in#2 [START_MARK, call, {output: REAL_MARK}, STEER_MARK]
0.464  rpc#4 end_turn after ANSWER_2; UI sends rpc#5 prompt QUEUE_MARK
0.495  in#3 [START_MARK, call, {output: REAL_MARK}, STEER_MARK, ANSWER_2, QUEUE_MARK]
```

- **Blocked tool:** `steer` gets into the native follow-up. `queue` waits for
  the original answer. Neither a write to stdin nor rpc#3's early reply is a
  receipt for rpc#4. Updates didn't echo STEER_MARK. Tool updates and assistant
  text continue after rpc#3 returns.
- **Blocked inference:** `silent` holds before the first SSE data; `text` and
  `propose` wait for partial output at the UI. Overlap ends rpc#3 but doesn't
  abort the stream. For text, in#2 contains the finished answer before the steer,
  indistinguishable from a new turn by history alone. In `propose` the first
  stream emits a tool call **after** steering. agy still runs it; in#2 includes
  its real response and the steer. With local queueing only in#3 gets the new text.
- **`print` stream-json queues rather than steers:** two user lines in one
  process, second written while blocked. Two successful results in the same
  conversation. With a tool, in#2 lacks the second line; in#3 includes it
  after `ANSWER_2`. With just text, the first result contains the completed
  first answer. A pipe drain doesn't prove the line was read. The 400 ms hold
  is an observation window, not synchronization.
- **Ordering:** `burst` sent rpc#4 then rpc#5 while rpc#3's tool was blocked.
  In two runs (5/20 and 1/20), rpc#5 sometimes returned before release with
  rpc#4 still pending and in#2 contained `THIRD_MARK, STEER_MARK`. `paced`
  waited for rpc#3's reply before sending rpc#5; 40/40 preserved order.
  Timing dependent, not a FIFO contract.
- **`session/cancel` notification:** the outstanding prompt returned `cancelled`.
  Tool: matching MCP `notifications/cancelled`, failed tool update and later
  `functionResponse` error. Text: upstream socket EOF instead of completing
  the stream. Neither made a follow-up until prompted. No rollback guarantee.
- **Steer then cancel:** rpc#3 had already returned `end_turn`; rpc#4 returned
  `cancelled` without a second model request. Yet the next prompt produced
  `[START_MARK, STEER_MARK, AFTER_MARK]` for text, and the same with a cancelled
  call/result after START for the tool. Even after a clean restart, `session/load`
  replayed **only START** as user text but the next model request still included
  **both** STEER and AFTER. Replay of partial assistant text likewise needn't
  match model input. Don't infer deletion or automatically resend.

## UI contract I'd ship first

Use `initialize`, `session/new` and `session/update` for the session timeline.
Track every prompt by JSON-RPC ID, tools by `toolCallId`. By default keep one
prompt outstanding, send queued messages one at a time after completion, and
use `session/cancel` for Stop. If enabling Steer on this build, submit a second
ordinary prompt during active work; hold further submissions locally until the
older RPC settles. Don't dispatch queued work while **any** prompt is pending.
Keep a UI-side prompt log. Show *queued locally* vs *sent*, not *consumed*.
Keep reading through cancellation; flag uncertain delivery on disconnect.
Don't model overlapping RPCs as independent turns or infer universal quiescence
from their replies.

The [ACP prompt turn](https://agentclientprotocol.com/protocol/prompt-turn)
describes the normal prompt/update/stop and cancellation flow. I found no
distinct queue/steer selector or consumption receipt in `--help` or `acp --help`
(manual inspection in the sandbox), the traced `initialize` capabilities or
`session/new` options. Overlap is observed behavior, not a
portable guarantee. This restricted fixture does not cover interactive permission
requests, concurrent writers, crashes, subagents, real effects, quotas or other
versions. A real UI must also handle server requests, errors and process loss.
