# Native loop boundaries

**Yes for ordinary tool continuations, not a general single-request interface.**
On this build a public `PostToolBatch` hook can hold the native loop after the
last tool and return the exact extra text for the very next request. It doesn't
have to guess when to write to stdin. The text is a Claude Code reminder, not a
second result for the async tool. Keep Fleet in charge of scheduling.

## Reproduce

Linux x64 with user and network namespaces, `ip`, Node 26.10.0 and npm. From
this directory:

```sh
d=$(mktemp -d)
cp fixture.mjs loop.mjs run-loop.sh "$d/"
cd "$d"
env -i HOME="$d" PATH="$PATH" npm install --ignore-scripts --no-audit --no-fund \
  @anthropic-ai/claude-agent-sdk@0.3.353 @anthropic-ai/sdk@1.23.0 \
  @modelcontextprotocol/sdk@1.32.3 zod@4.6.7
./run-loop.sh                         # all cases, assertions, summary
./run-loop.sh batch mixed restart     # or select cases
```

Only package installation needs the network. The launcher clears the environment,
uses temporary homes, runs in a loopback-only namespace and fails if it cannot
create one. The real TS SDK launches its bundled Claude Code 2.1.353 with a dummy
key, no built-in tools, no user/project settings and only our in-process MCP
server. The HTTP fixture serves scripted Messages SSE. Tool effects, Fleet
commits and input arrivals are simulated. No account, private SDK controls,
transcript edits, `SessionStore` or reads of MCP `_meta` are involved.

Three runs of all 30 cases produced identical summaries (84 loopback model
requests per run). This checks observed placement and terminal reasons, not
identical timing or a guarantee across all possible interleavings.

The summary shows request numbers with markers **in the last message**, interleaved
with SDK terminal reasons. `traces/CASE.jsonl` is overwritten on each run. It
contains full parsed request bodies (no HTTP headers), SDK output, hook inputs
and probe events in observation order with elapsed milliseconds. For example:

```sh
jq 'select(.label == "request 3") | .data.messages' traces/batch.jsonl
jq -r '[.ms,.label] | @tsv' traces/restart.jsonl
```

[Sample capture](sample.jsonl) is a manually reduced snapshot from one run.
It retains selected events and request payloads without startup context,
session IDs or repeated message prefixes. Compare the last user blocks in
`batch`, `mixed` and `blocks`.

## Where to gate

1. Request 1 emits text, an async build and a synchronous manifest read, with
   a gap after the build. With unannotated tools, the first callback can start
   before the second call even exists; the second can wait for the first to
   return. Collect assistant blocks by message and tool-use ID. In this fixture
   the host verifies the `tool_use` stop reason and full expected batch at SDK
   `message_stop`, then simulates commit. Never wait for all callbacks to
   discover the proposals.
2. The baseline maps unique fixture arguments to outputs. In `batch`, `reverse`,
   `readOnly` and `hookSend`, MCP does nothing but return a placeholder. Public
   `PostToolUse` gets `tool_use_id`, waits for the commit and returns
   `updatedToolOutput` (an array of text blocks) by ID. The build gets
   **STARTED**, not the final output. The read waits separately. `reverse`
   puts the read first: Fleet
   must start the build from the committed proposals, not from the potentially
   delayed MCP callback. `readOnly` repeats this order with both **stub** tools
   annotated `readOnlyHint: true`. They ran concurrently. The hook batch was in
   proposal order but the wire results were in completion order (build first).
   Join by ID, not position. Don't mark real side effects read-only.
3. `PostToolBatch` receives the rewritten outputs and IDs. The host checks
   them, holds the hook through a control round trip and 150 ms observation
   window, checks no additional request arrived and admits exactly one step
   by resolving the hook with `additionalContext`. Request 2 contains STARTED,
   the manifest and STEER. While its first text delta is live, the build
   completes. The model then emits a lock-file read. Repeat the gate: request
   3 contains the lock result and COMPLETE. Only after SDK `result` does the
   host send QUEUED (request 4). No placeholder reached the model. The sleeps
   widen observation windows; actual release is via promises, not timers.
4. The reminder with COMPLETE was **inside the lock read's `tool_result`**,
   not attached to the build. Use explicit source and call IDs in such text;
   don't treat it as a structured result, trusted instruction or lossless
   message history. `blocks` sent a second real `tool_result` block for the
   acknowledged build through streaming input. Its payload disappeared; even
   though the SDK consumed the message, the wire reminder was empty.

## Controls and counterexamples

| Cases | Observed on the wire or SDK stream |
| --- | --- |
| `default`, `next`, `append` | Send QUEUED while the sync read is blocked and COMPLETE while request 2 is generating. All three modes (including `shouldQuery:false`) folded them into requests 2 and 3 as mid-turn user reminders. One SDK result. The string QUEUED does not confer queue semantics. |
| `later`, `mixed` | Two `priority:'later'` submissions waited for turn end but **coalesced** into one user text in request 4. With one `later` plus `next` steer and completion, STEER reached 2, COMPLETE reached 3, QUEUED reached 4. |
| `hookSend`, `requesting` | Streaming `next` while holding the batch hook also worked. Waiting for `system/status: requesting` for step 2 was too late: even with submission before the loopback server saw request 2, STEER first appeared in 3. The prompt iterator advancing, SDK queue events and `mcpServerStatus()` round trips are observations, not a next-request delivery contract. |
| `late`, `text`, `stopHook` | Async-only build. The turn ended and a queued turn ran while the build was outstanding; completion after both results started a new turn. Sending `next` during the final text response also produced a new turn. In contrast, returning `Stop.additionalContext` once caused another model request **before** the first SDK result. That changes turn semantics; don't use it to prolong a Fleet turn by default. |
| `stop`, `limit`, `empty` | `PostToolBatch` returning `continue:false` produced success / `hook_stopped` and a visible stop reminder. `maxTurns:1` produced `error_max_turns` after the tools. Both stopped after one ordinary step per input. Both accepted the next explicit prompt on the same query, then another after closing and `resume` by session ID. The tool results survived. Even an empty prompt with the cap inserted `(no content)`. Neither is a transparent suspend/resume. |
| `backlog` | `maxTurns:1` plus an already submitted `later` prompt started request 2 automatically after the first max-turns error. The cap isn't host approval for every request. |
| `now`, `cancel` | `priority:'now'` interrupted first the blocked tool, then the open stream. Explicit `interrupt()` during the read returned the queued UUID in `still_queued`; the next turn ran with an interruption error for the read, not its eventual output. The host callback still returned. |
| `restart` | Interrupt after the first delta of request 2 closed the HTTP stream. SDK emitted a partial assistant block and even `message_stop` with a null delta stop reason. `resume` in a fresh process retained the partial answer, interruption marker and synthetic assistant text. It did not rewind to the last Fleet commit. |
| `mcpTimeout`, `rewriteTimeout` | Hold the read past a one-second deadline. An MCP timeout became a tool error and the loop advanced. A timed-out `PostToolUse` rewrite leaked the placeholder despite `onFailure:'block'` on that hook. |
| `guarded`, `guardedRewrite` | Checking the read output in `PostToolBatch` and returning `continue:false` on mismatch stopped both timeout paths before request 2. Discard that worker: its transcript is already wrong. |
| `failOpen`, `failClosed` | A throwing batch callback with `onFailure:'continue'` advanced. With `'block'` it stopped but reported success / `hook_stopped`. |
| `hookTimeout`, `hookTimeoutOpen`, `hookTimeoutDefault` | Overrunning the one-second batch hook matcher timeout **crashed the session** (`error_during_execution`, `[session_crash] ... AbortError`, then the iterator threw). No second request. Same observation with `onFailure` set to `'block'`, `'continue'` or omitted. This is not a graceful pause. |

## Fleet implications

For a warm worker, keep all pending input in Fleet. Don't feed its queue to the
SDK early. Expose proposals without effects, then supply committed outputs and
only the inputs Fleet actually admits for the next `generate`. Validate the
whole batch before release; stop and invalidate on timeout, mismatch, interrupt
or stale ownership. Treat the hold as bounded by the hook matcher's `timeout`
(seconds, unlike the MCP call timeout in milliseconds). Check the host's own
admission state. An acknowledgment closes the native tool call, not the Fleet
call. Late output can be rendered as labeled text at an admitted boundary or
in a later prompt. Keep canonical events outside Claude. Neither a successful
SDK result nor `message_stop` alone proves commit or turn end.

This is evidence for the tested main-loop paths, **not** a fail-closed hook
before every HTTP call. No blanket guarantees for retries, compaction, auxiliary
requests, other concurrent tool schedules, permissions, subagents, malformed
responses, long waits, process loss or other releases. The fake endpoint
doesn't validate requests like Anthropic, execute work, test model interpretation,
or establish account access or billing.
A cold rebuild from arbitrary Fleet history without a compatible session remains
unsolved here. No changes to Fleet scheduling or persistence.
