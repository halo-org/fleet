# Recovering a stock agy ACP session

**Reload the conversation. Don't retry the turn automatically.** Fleet here is
an ACP client and UI. agy owns the model loop, tools and native history. This
isn't a Fleet `Models` adapter or a delegated Fleet tool.

## Reproduce

Use the pinned Linux x64 1.6.1 executable and disposable VM setup in the
[README](README.md). No Cargo, login, live provider or credentials required.
From `probes/agy`:

```sh
./run.sh /path/to/antigravity crash >trace.log 2>&1
grep '^PASS' trace.log
# Or compare just these boundaries:
./run.sh /path/to/antigravity crash before2 after2 before3 client partial final
```

The wrapper verifies the executable, clears the environment and creates a
private network namespace. The lab checks that only loopback exists. Stock
`acp --disable-telemetry --agent limited` runs with updates disabled, a dummy
key checked at the fake Gemini endpoint, and a fresh HOME and workspace per
case. Only the restart reuses that case's home, cwd and session ID. The crash
mode also masks `/opt` if present. We use the stdio server, not a separately
managed daemon. No private protocol, DB edits or full filesystem sandbox.
Use the wrapper, not the Python files directly.

`gemini.in` logs real inputs to the fake upstream. `acp.update` logs what the UI
can see. `mcp.in` is a real stdio request forwarded by the relay. The only tool
effect is appending a label to a separate journal and syncing it before replying.
The lab and journal survive both kinds of kill. `files` and `transcript` sample
native artifacts **after exit, before reopening**. They are diagnostics, not
recovery inputs. The UI doesn't see provider traffic.

## Kill points and observations

One `session/prompt` (`ORIGINAL_MARK`) drives three scripted model requests:

1. Propose A (`first`), MCP returns `RESULT_1`.
2. Propose B and C together (identical `same` arguments). MCP returns
   `RESULT_2` then `RESULT_3`.
3. Answer `FINAL_MARK`.

The lab gates on observed requests, not elapsed time. It sends SIGKILL to the
**agy ACP process** and verifies exit by signal 9. A new ACP process initializes
and calls `session/load`. The table shows one run. The three counts on each
`PASS` line are model requests (excluding title), MCP dispatches and journal
entries **before restart**. `ok` means a completed replayed `tool_call` with
its original output, `X` a failed one without `rawOutput`. A dash means no
such call. The next model input independently confirmed these outcomes.

| Case | Kill point | Counts | A / B / C |
| --- | --- | --- | --- |
| `model1` | First inference blocked before any reply | 1 / 0 / 0 | – / – / – |
| `before1` | A dispatched, before effect | 1 / 1 / 0 | X / – / – |
| `after1` | A effected, reply withheld | 1 / 1 / 1 | X / – / – |
| `model2` | A answered, follow-up inference blocked | 2 / 1 / 1 | ok / – / – |
| `before2` | B dispatched, before effect | 2 / 2 / 1 | ok / X / X |
| `after2` | B effected, reply withheld | 2 / 2 / 2 | ok / X / X |
| `sent2` | Immediately after writing B's reply to relay socket | 2 / 2 / 2 | ok / X / X |
| `completed2` | ACP reported B completed | 2 / 2 / 2 | ok / ok / X |
| `before3` | C dispatched, before effect | 2 / 3 / 2 | ok / ok / X |
| `model3` | All answered, final inference blocked | 3 / 3 / 3 | ok / ok / ok |
| `partial` | ACP text received, SSE stream still open, no STOP | 3 / 3 / 3 | ok / ok / ok |
| `final` | Received prompt reply `end_turn` after final text | 3 / 3 / 3 | ok / ok / ok |

**What ran again?** MCP initialized and listed tools again. We saw no new
loop inference or `tools/call` on load (including a 500 ms observation window
after setup). No old prompt RPC result was replayed. The original user input
was there even in `model1`. A new `INSPECT_MARK` prompt made one new inference,
not a replay of each step. The fake answered with text, so no new tools. The
new request included native call/response pairs, not a pasted transcript, and
a notice about stopped subagents and background tasks. That notice appeared on
clean exit too. `resume` repeats `after2` using `session/resume`: same provider
history but no UI history replay.

**Missing replies aren't pending work.** For `after2`, `transcript_full.jsonl`
ended at step 3 (the B+C proposal). `session/load` nevertheless showed all
three calls. The next request contained:

```text
gem-1  output  RESULT_1
gem-2  error   Tool execution was canceled
gem-3  error   Tool execution was canceled
```

B already had an effect, C never reached MCP. `before2` looked the same with
no B effect. `sent2` only enqueued the reply. We didn't verify delivery. In
`completed2`, B's result survived even when C hadn't reached MCP yet. C can
race the kill. Neither observation establishes a durability guarantee. In
`receipt`, reporting B's result in a new prompt added user text alongside the
cancellation. It did not fill in the missing native result.

**Text isn't completion.** Both `partial` and `final` replayed the same
`agent_message_chunk` (`messageId: step-6`, `FINAL_MARK`). Only `final` had
that text in the next Gemini input. The diagnostic transcript ended at step 5
vs 6. Don't infer `end_turn` from a replayed chunk or a period of silence.

**Client death differs.** `client` repeats `after2` but kills only the Python
client that owns the ACP pipes. No signal to agy. With stdio gone, agy sent
MCP `notifications/cancelled` for request 5 and exited 0. The lab adopted and
reaped it. The transcript now included steps 4 and 5 as `CANCELED`. Load and
next-model results were the same as `after2`. This isn't a browser disconnect
with a surviving ACP client, nor a test of a separate shared daemon.

## Identity and re-execution

- The session ID from `session/new` matched `session/load`, the local
  `conversations/<id>.db` stem (with WAL present after SIGKILL) and MCP
  `_meta` conversation ID. User chunks had no message ID. Replayed tool calls
  had the same `toolCallId` as live announcements and Gemini call/response IDs.
  `generated` omits provider IDs and waits for both live announcements before
  killing. agy's generated IDs survived too. ACP and MCP arrive independently:
  we also saw an MCP request before its ACP announcement.
- The tool call IDs weren't on MCP `tools/call`. In `reuse`, MCP JSON-RPC IDs
  4, 5 recurred on the new connection. Progress tokens had a common UUID prefix
  and suffixes 2, 4 then 9, 10. Don't parse them or join by arguments or timing.
- `retry` and `reuse` repeat `after2` and resend the original prompt with the
  same ACP request number on the new connection. Gemini saw **two** user
  inputs. We deliberately scripted another A and B, with fresh IDs in `retry`
  and even the original IDs in `reuse`. Both dispatched again, including the
  completed A. Journal: `first, same, first, same`. The follow-up contained
  `RESULT_3` and `RESULT_4` for the new work. This demonstrates possible
  duplication, not automatic re-execution or a prediction of model behavior.
- `retry` announced new ACP calls. `reuse` emitted only `tool_call_update`
  for the old IDs with the new results. A UI keyed solely by `toolCallId`
  could silently overwrite A's result and change B from failed to completed.

## Smallest recovery for Fleet

Keep one ACP owner per session independent of UI connections. Preserve the
private agy state and workspace, session ID and a small record of submitted
turns and observed completions. Reconnect to a surviving owner. Otherwise,
after confirming it's gone, start stock ACP and rebuild the view with
`session/load` rather than appending replay to stale deltas. If the prompt
reply was lost, show an interrupted or uncertain turn even if text is visible.
Don't silently resend, synthesize results or edit agy storage.

Check external effects before offering an explicit **Continue** as a new
prompt. For mutations require a stable operation key from the business
request or tool's own state, with durable tool-side receipts, or human
reconciliation. The observed transport IDs don't supply that key. Without
those safeguards, prefer read-only tools. Neither
cancellation nor a missing reply proves rollback. This tests local process
loss, not power loss, lost home, concurrent writers, real billing, remote tool
failure or guarantees about other versions. The full-home restart worked;
the minimum set of durable files was not tested.
