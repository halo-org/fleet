# Steering a running native agy task

**Yes for text, at the next model boundary. Not an exactly-once handoff.**
One print job or one ACP prompt runs through two native MCP rounds to a final
answer. Fleet is the UI, not another model loop. No second prompt, inference
proxy, synthetic tool result or conversation edits to steer the job.

## Reproduce

Use the Linux setup and verified 1.6.1 executable from [Run](README.md#run),
plus the repo's Rust toolchain. From `probes/agy`:

```sh
./run.sh /path/to/antigravity steering >trace.log 2>&1
grep -E '^===|^PASS|fleet\.ack| order ' trace.log
# Or select cases:
./run.sh /path/to/antigravity steering print acp batch repeat media before during after
```

Cargo setup and downloading the archive are outside the lab. The launcher
checks the executable SHA-512, clears the environment, requires a loopback-only
network namespace, masks home directories, `/opt`, `/run`, `/dev/shm`,
`/var/tmp` and `/tmp`, and mounts the lab read-only. Fresh temporary home,
TMPDIR and empty cwd per case, shared only with its own restart. Updater
disabled. Fake Gemini checks for a dummy key. No login or live model. Use a
disposable VM: namespaces and a restricted agent aren't full filesystem or
process confinement.

This builds on the native-loop and history probes (8e958dc, a681737). Unlike
the delegated tool on `scratch/agy-delegated-tool` (ae76d2a), this task **is**
the conversation, not a tool in a parent agent. [inbox.rs](src/bin/inbox.rs)
drives an on-disk Fleet store as the sole consumer. It reopens the store per
operation. Only inputs are stored there. No concurrent Fleet scheduler, HTTP
server, `Models` implementation, or fabricated Fleet model responses. The UI
observes CLI updates and the final answer; agy owns its conversation and tool
execution.
The inert MCP test server blocks so the harness can send real client messages
while work is outstanding. Only the test oracle sees `model.in` and `model.out`.

## Order and acknowledgments

The bundled `agy-customizations/docs/hooks.md` describes `PreInvocation` once
per invocation, with `invocationNum` starting at zero, and `userMessage` as a
string. The command [hook.py](hook.py) relays JSON over a Unix socket.
On a root follow-up (`invocationNum > 0`), [steering.py](steering.py) asks
Fleet to `consume_messages` with `allow_queued = false`. The hook returns only
new inputs in event order. In this fixture client sends are steer 2, queue 3,
steer 4. The two steers intentionally have the same body. Their visible ID
prefixes let the UI distinguish them in native history.

```json
{
  "injectSteps": [
    {"userMessage": "[fleet:2] Adjust course"},
    {"userMessage": "[fleet:4] Adjust course"}
  ]
}
```

One `print` trace, seconds from case start (not timing requirements):

```text
0.424  MCP lookup1 blocked
0.433  Fleet sends 2, 3, 4; MCP returns RESULT_1
0.512  PostInvocation 0
0.595  PreInvocation 1, initialNumSteps=3, transcript ends in RESULT_1
0.602  Fleet consumed 2 and 4; hook returns both
0.613  Gemini #2 receives the steers
0.619  MCP lookup2 returns RESULT_2
0.623  print user_input DONE steps 3 and 4, no text delta
0.700  PostInvocation 1 sees both in transcript; lastUserInput is only 4
0.786  PreInvocation 2; pull empty despite pending queue
0.804  Gemini #3 still has one copy each
0.970  Stop; both still present
1.494  Gemini #4 on --resume with queue 3 after SUCCESS and exit
```

The `order` assertion checks every request's ordered contents, role, part
boundaries, call IDs and outputs. Omitting wrappers and dynamic metadata,
`print` and `acp` agree (each line **adds to** the previous prefix):

```text
#1 user START_MARK
#2 model call gem-1 | model functionResponse gem-1=RESULT_1 | user steer 2 | user steer 4
#3 model call gem-2 | model functionResponse gem-2=RESULT_2
#4 model ANSWER_3 | user QUEUE_MARK (+ PNG in ACP) | user native restart notice
```

- `batch`: both calls from **one** model response ran before the first pull.
  Both function responses were parts of one model content, then separate
  user contents. No steering between siblings or interruption of running work.
- `repeat`: deliberately return the same two steps again on an empty pull.
  Both reappear at indices 7 and 8 as well as 3 and 4, including on restart.
  No native deduplication across invocations here. We didn't try identical
  untagged strings within one hook reply.
- `acp`: one `session/prompt`, two `user_message_chunk` echoes with the tagged
  text, one `end_turn` after the final answer. Don't render echoes as new
  client sends. `session/resume` in a fresh process retained both steers, just
  like print `--resume ID`. Neither reran MCP. The separate no-tools title
  request isn't counted. This avoids the overlapping-prompt behavior of
  `acp/inject` in [the earlier experiment](README.md).
- `media`: a block array containing a base64 image source as another
  `userMessage` caused the **entire hook output** to be ignored, including
  both valid strings. Print still returned `SUCCESS`. This is a fail-open path
  even without a crash. A separate stream-json user input with an image block
  returned `ERROR` (only text) before inference. A normal ACP
  prompt on resume did carry the test PNG as `inlineData` byte for byte. That
  is not media steering. Reject unsupported steers before accepting them or
  offer a separate turn; don't silently strip attachments.

## SIGKILL and restart

`fleet.ack` joins committed Fleet inputs to the hook's `transcriptPath` by
matching the tagged user request on `SYSTEM_SDK / USER_INPUT / DONE` rows,
recording every matching step index. Explicit prompts have `USER_EXPLICIT`
instead. PreInvocation 1 cannot yet acknowledge its own output. PostInvocation,
Stop and the next PreInvocation can show it. This is evidence of **native
history**, not proof of inference, successful completion or durable delivery.

Each crash case kills the print process at a barrier, rereads Fleet and the
transcript, then runs a fresh `--resume ID` with explicit `RECOVER_MARK`,
not the queue or a replay. All retained `gem-1=RESULT_1` without re-execution.

| Barrier | Transcript at death | Next request on resume, after RESULT_1 and before RECOVER_MARK |
| --- | --- | --- |
| `before`: Fleet committed, hook reply withheld | neither steer | neither; both are already out of Fleet pending storage |
| `during`: fake received #2, sent no response | 3, 4; no PostInvocation 1 | both once, no answer |
| `after`: PostInvocation 1 entered, reply withheld | 3, 4 and ANSWER_2; no Stop | both once followed by ANSWER_2 |

No automatic resend. A UI needs a durable task/session binding and outstanding
message IDs, and should reconcile against native history on recovery. Flag
missing or ambiguous matches instead of assuming delivery or blindly retrying.
The fixture's tags are visible, not authenticated receipts. It uses short
text without embedded wrapper tags. The UI survives these kills; no power-loss,
host restart, partial transcript, compaction, concurrent writer, or exactly-once
external effect guarantee. This probe only pulls at `PreInvocation`. Delivery
of a late steer via `PostInvocation` or `Stop` is untested.
