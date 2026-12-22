# A Fleet UI around a stock agy job

**Use the conversation for continuity, not for deciding whether to retry a job.**
In Linux agy 1.6.1 **`--no-server` print mode** we could learn and save the ID
*before* submitting work. After SIGKILL, `--resume ID` plus another prompt kept
useful history, but it started a new turn. The same canceled tool record covered
zero dispatches, an in-flight invocation **and a result agy had already
received**.

This is the whole-job version of the questions in `ae76d2a` (delegated tool),
`a681737` (history) and `8e958dc` (native loop). No ACP, Fleet implementation,
private session API or store edits. The [headless CLI](https://antigravity.google/docs/cli/headless/)
and [command hooks](https://antigravity.google/docs/hooks/) are the interfaces
under test. Results below are observations of this build, not durability guarantees.

## Reproduce

Use a disposable Linux x86-64 VM with Bash, `/usr/bin/python3` (3.11+),
iproute2 and util-linux with user, network, PID and mount namespaces. Use
**only** `run.sh`. From `probes/agy-print`, supply the executable from the
previous probes or fetch the same pinned public release:

```sh
set -eu
d=$(mktemp -d)
trap 'rm -rf "$d"' EXIT
curl -fsSL https://storage.googleapis.com/antigravity-public/antigravity-cli/1.6.1-5833254750781440/linux-x64/cli_linux_x64.tar.gz -o "$d/agy.tar.gz"
echo "30b9f46b8d3574f6b264ea4599d98ef026e32b46e0bcb1605221d8e2796968adf7ab5e5fafefde73719bca5fc3cc481fdc2716061d0463c76961533e3ebcf2c0  $d/agy.tar.gz" | sha512sum -c -
tar -xzf "$d/agy.tar.gz" -C "$d" antigravity
./run.sh "$d/antigravity" >trace.log 2>&1
grep '^PASS' trace.log
# Or select cases and repeat a boundary:
./run.sh "$d/antigravity" post repeat done plain-done plain-done steer-kill
```

The wrapper checks the extracted executable's SHA-512. Each case gets a fresh
namespace with only loopback, `env -i`, temporary mounts, disposable HOME and
empty workspace. Print runs use `--no-server`. All launches use a disabled
updater and dummy key (checked on inference). The fixture includes a fake
Gemini SSE endpoint, a limited agent and one inert stdio MCP tool. Only
processes in the same case reuse the home and cwd. This is not
full filesystem confinement. No login, live inference, real effects or testing
of model decisions, billing, power loss, long histories, SIGINT, SIGTERM or
`--print-timeout`. Don't extrapolate to shared servers: the bundled changelog
describes automatic restart recovery in headless server modes.

## Know the ID before dispatch

- No caller-assigned create ID in the pinned `--help`. `--conversation` and
  `--resume` are aliases. In `seed`, an unknown full UUID gave `ERROR`, exit 1,
  `not found` before any user line, hook or inference. An ID in an error is
  not evidence of creation.
- Start `--no-server --agent limited --disable-slash-commands --input-format stream-json --output-format stream-json -p ''`
  with stdin **open**. Read the top-level `conversation_id` from `event: init`,
  record the mapping durably, then send the NDJSON user line. No reliance
  on racing the model or parsing paths. In `init` even a
  kill here, before writing anything, left a resumable empty conversation.
  `seed` instead closed stdin at init, exited 0 and reused that ID later.
- `seed`, `blocked`, `final`: `conversations list` showed the full ID and
  `idle` even for the interrupted job. Then `--resume ID` with EOF at init
  gave only init and exit 0: no model request, MCP call, replayed answer or
  pending work completed. The other cases go straight to a prompted restart.
- The restart sends `RESUME_MARK`, **not** the original task. We check the
  same ID, inspect the next real Gemini request and get a new `RECOVERED_MARK`
  result. We also saw a system notice about stopped subagents and background
  tasks on nonempty histories, including after clean exit. It isn't a crash
  detector. Usage and turn counts can include earlier work.

## Crash evidence

[Observed run](observed.log) includes the summaries and selected raw events.
`probe.py` sends **SIGKILL** to the CLI process group at the named observation,
checks return code **-9**, and snapshots `transcriptPath` supplied by the hook
before restarting. `requests` counts complete Gemini requests before restart;
`MCP` counts dispatches before + after. `transcript` shows marker text in that
JSONL (None = no hook path). `resumed` is the ordered marker projection of the
first prompted restart's `contents`, including native call/response ID checks.
`model.in` is lab evidence **not available to the wrapper**. A canceled response
is not necessarily present in the pre-restart transcript.

| Case / kill point | What reached Gemini after restart, before the new user text |
| --- | --- |
| `infer`: first HTTP request, no SSE yet | Original user task only. |
| `partial`: CLI `ACTIVE` text delta, SSE still open | Task only. `PARTIAL_MARK` was visible but absent here and in the snapshot. |
| `pre`: inside `PreToolUse` | Task, `gem-1` call, matching `functionResponse.response.error` = `Tool execution was canceled`. No MCP call. |
| `blocked`: `tools/call` received, before replying | Same cancellation. One MCP call. |
| `post`: inside `PostToolUse` with `result: RESULT_MARK` and empty error | Same cancellation. One MCP call, real result missing. |
| `done`: stdout tool `DONE` with output; `post-invocation`: first `PostInvocation`; `followup`: second HTTP request | Task, `gem-1` call and matching `response.output: RESULT_MARK`. No answer yet. |
| `stop`: inside `Stop`, before `result`; `final`: just read `SUCCESS` result, stdin still open | All of the above plus assistant `FINAL_MARK` in both. Only `final` had delivered the terminal record. |

`plain-blocked` and `plain-done` repeat those boundaries without hooks, using
`-p TEXT --output-format stream-json` on both launches. Same history. Stdout
can lag: the next request could already be underway by tool `DONE`. Both
`done` cases withhold that request's answer if it arrives. These are observation
points, not a supported checkpoint protocol. A process group kill need not kill
separate hook groups. We even saw a late `PostInvocation` for the old task after
-9. Fence attempts and clean up descendants separately.

`repeat` repeats `post` but the fake model deliberately proposes the same
arguments under `gem-2` on restart. **Two MCP dispatches**. Otherwise the fake
answers the restart with text and we saw no automatic re-execution. Neither
observation implies exactly-once behavior or rollback.

## Hooks, steering and the UI

- `SessionStart` and `PreInvocation` expose `conversationId`, `rootConversationId`,
  `lastUserInput` and `transcriptPath`. We saw `SessionStart` after the first
  user line, not at empty init. On restart with hooks it appeared when no
  turn had finished, not after a completed turn in this run. Invocation hooks run
  around model iterations, not just once per job. Tool hooks include `stepIdx`,
  `toolCall.id`, name and args. Match CLI steps by conversation and step index,
  not argument equality or MCP JSON-RPC ID (`4` on both `repeat` calls).
  Treat transcripts as sensitive, possibly incomplete diagnostics. Neither
  hooks nor stdout are commit receipts.
- `queue`: write another user line while MCP is blocked. Same ID, but request
  two gets the tool result **without** steering. A second turn gets `STEER_MARK`
  on request three. Two results. `queue-kill` drains the write, waits 300 ms
  during the block, then kills. That line wasn't in recovered history. A pipe
  write isn't acknowledgment.
- `steer`: have `PreInvocation` number 1 return
  `{"injectSteps":[{"userMessage":"STEER_MARK"}]}`. Same ID, user step
  (`SYSTEM_SDK` in transcript), **very next** model input after the result,
  one stdout result but `num_turns: 2`. It persisted across clean restart and
  `steer-kill` at that request. This is a place to poll for pending input,
  not preemption or atomic delivery. There may be no next invocation.
- `continue`: `Stop` returned `{"decision":"continue","reason":"LATE_MARK"}`
  once. This triggered another inference with a **system notice**, not native
  user input. Next Stop had `continuationActive: true`. One result combined
  both answers. `pause`: `PostInvocation` returned `terminationBehavior: terminate`
  after the tool. Stop reported `TERMINAL_CUSTOM_HOOK`. We got `SUCCESS`
  with an **empty** response; a new prompted turn kept the tool result.
  Don't equate an assistant delta, Stop, or success alone with a completed task.
- `deny` vs `broken`: the same `PreToolUse` deny JSON with exit 0 prevented
  dispatch and gave Gemini a denial. Exit 1 let the call through. Enforce
  authority outside the hook, at the tool and sandbox boundary.

For Fleet, serialize ownership of a private home/workspace and full ID. Store
job, attempt, input and completion records outside agy. Keep progress provisional;
for a one-job wrapper validate the terminal result, expected payload and clean
exit before publishing completion. If already committed, serve that receipt.
Otherwise after a crash show **interrupted / outcome unknown**, reconcile any
external effects and offer a deliberate follow-up in the same session. Don't
blindly replay, use `--continue` to guess, or infer success from history. Limit
unattended retries to safe operations with independent deduplication. Preserve
unacknowledged inputs for review. A missing home or an ambiguous write needs
explicit recovery, not a silent fresh job.
