# Stock agy 1.6.1 as a Fleet UI backend

**Follow-up:** [T3 Code, supported ACP controls and the Stop hook](CONTROLS.md)
tests title inference, literal prompts and failure detection with Fleet client identity.

**Choose ACP for a UI around agy's own loop. Keep print for the separate
scheduler integration in [PR #122](https://github.com/halo-org/fleet/pull/122)
(`74415e8`) for now.** ACP gives a timeline, thought deltas, media, controls,
cancellation and replay. Print gives much better failure signals and explicit
steps, including checkpoints. **Neither** gives a reliable implication from
“finished” to “the model answered successfully”.

This is a stand-alone Python client of both CLIs, not a Fleet plugin. I used the
prior launcher and steering results (`fbd096a`), ACP crash cases (`6eae73d`)
and hook/media comparison (`359cd91`). [wire.jsonl](wire.jsonl) contains selected
actual records from one 55-case run, not expected output built from the fixture.
`in:*` and `out:*` are observations at the **fake provider**, not available to
the UI. Only `send`, `recv`, `stderr` and process status inform the client.

## Accounting

`stream` sends two prompts and a third after process replacement. Scripted
Gemini reports prompt 10, then 20, then 30, each including 7 cached; candidates
3, thoughts 5, total prompt + 8. First response:

| Wire field | ACP `session/prompt` result.usage | Print `agent_response` DONE usage |
| --- | --- | --- |
| Uncached input | `inputTokens: 3` | `input_tokens: 3` |
| Read | `cachedReadTokens: 7` | `cache_read_tokens: 7` |
| Write | `cachedWriteTokens: 0` | not present |
| Output, including thoughts | `outputTokens: 8` | `output_tokens: 8` |
| Thoughts | `thoughtTokens: 5` | `thinking_tokens: 5` |
| Total | `totalTokens: 18` | `total_tokens: 11` |

- ACP prompt totals **18, 28, 38**. `usage_update.used` was 0 initially,
  then 18, 28, 28 on load, 38 (`size: 1048576`). Use that as a context gauge,
  not spend. The load gauge had no per-turn breakdown. `initialize` advertises
  `_meta.antigravity.turnUsage`; the update's field of that name is a **running
  snapshot**. In `tool`, two inferences in one prompt: snapshot totals 18 then
  46, last `used` 28, final prompt usage 16 input + 14 read + 16 output = 46.
  Don't sum snapshots or add them to the RPC result.
- Print step totals **11, 21, 31** but `result.usage.total_tokens` **11, 32,
  63**. Cumulative across NDJSON lines *and* `--resume`. The last result had
  21 reads. Don't sum results. Count once per terminal metered step, not once
  per update, and reconcile against session totals. For Fleet's inclusive
  input add reads back on either path; don't add thoughts again. Print context
  estimate here: last model step total + reads. No positive cache-write test.
- ACP also sent a no-tools request for a title to `gemini-3.1-flash-lite`.
  Its synthetic 107 tokens weren't in the above counts. No such print request
  observed. In `no-usage` the main response lacked usage: ACP omitted prompt
  usage, print omitted step usage but returned **zeros** on `SUCCESS`. Treat
  missing data as unknown. This is not account usage or billing evidence.
- `overlap` sent the next prompt after `PARTIAL_`. ACP RPC 3 returned
  `end_turn` **without usage at 763 ms**, before the first STOP at 1004 ms.
  RPC 4 reported **46** across both requests. Print gave two ordered results,
  11 then 32. Both next inputs contained the first answer then `OVERLAP_MARK`.
  Don't allocate ACP spend to individual overlapping user messages by RPC ID.

## Streaming, history and attachments

- In `stream` the peer spaced SSE frames by 250 ms. ACP delivered
  `agent_thought_chunk` at 1013/1264 ms (`THOUGHT_`, `MARK`) and
  `agent_message_chunk` at 1515/1766 ms (`PARTIAL_`, `ANSWER_1`), all
  `messageId: step-1`. Key by channel too. Print streamed just `text_delta`:
  `PARTIAL_` ACTIVE before STOP, `ANSWER_1\n` DONE. Render deltas on either
  state, provisionally. Print's `result.response` is not another delta.
- A fresh ACP process with the same home, cwd and ID sent replay updates
  **before** `session/load` replied: user text without IDs, coalesced thoughts
  and answers with step IDs, not the original prompt replies or usage ledger.
  `session/list` returned ID, cwd, title and updatedAt. `session/resume` instead
  continued without user replay. Print `--resume` emitted `init`, not a
  backfill. In `cross`, each interface continued the other's session **after
  exit**. ACP even replayed the thoughts from the print task. Not evidence for
  two writers, remote persistence, or portability across accounts/versions.
  `acp/bad-image` could load a session with only a rejected prompt even
  though `session/list` then returned an empty list.
- Even after clean exit, restarting added a user-role `<SYSTEM_MESSAGE>` about
  stopped subagents and background tasks to model input. No corresponding ACP
  text update; print showed a `system_message` step without the text. The last
  `print/config` request carried **three** such notices, one per resume. A
  process per turn can therefore grow context invisibly.
- With a dummy `thoughtSignature` on the following text, both paths sent the
  prior thought and signature back to Gemini after restart. `unsigned` omitted
  the signature on input from the fake; the thought disappeared from subsequent
  Gemini history despite being visible via ACP. Don't reconstruct model input
  from the timeline, or log/display thoughts indiscriminately.
- ACP advertised image, audio and embedded context. `image` (1px PNG),
  `audio` (marker bytes labeled WAV, **not** playable audio) and `pdf` (blank
  one-page PDF as a resource blob) reached both title and main requests as
  base64 `inlineData`, including main history after reload. **Order changed**:
  text, attachment, text became `BEFORE_MARKAFTER_MARK` then inline data.
  The PNG prompt metadata included a native uploaded-file path. Load replayed
  only the two text blocks, not the media. Highlight the separate title request
  when deciding which inputs can leave a workspace.
- `resource` with embedded text became `Content of fleet://blob/1:` and the
  payload, `link` became `Resource link: note.txt (fleet://blob/2)`, both as
  text in place, including on replay. The `fleet://` link didn't supply any
  file bytes in this isolated setup. `bad-image` (invalid
  base64) and `bad-pdf` (missing header) returned RPC `-32602` with a block
  index before inference. Print rejected all these mixed content arrays:
  `ERROR`, only text supported, exit 1; only the fresh reload prompt reached
  Gemini. That's this stdin format, not a claim about every possible file path.

## Model and context controls

- `config`: ACP `session/new` listed 25 model/effort IDs here, plus
  `configOptions` for family `model`, `thought_level` and `mode`. Use the
  returned choices, not this list as a hardcoded catalog. `session/set_model`
  with `gemini-3.1-pro-high` returned `{}` and a config update. Setting
  `model=gemini-3.8-flash`, `thought_level=medium`, `mode=plan` with
  `session/set_config_option` returned updated choices and notifications.
  Plan prefixed `/plan` in model input; load replayed `/plan` and ` SWITCH_MARK`
  as two user chunks, not the original string. Unknown ID and bad level: `-32602`.
- Print changed on clean `--resume` with `--model gemini-3.1-pro-high`, then
  `--model gemini-3.8-flash --effort medium --mode plan`. Stderr explicitly
  warned that plan had no effect with slash expansion disabled. `init.model`
  reflected an explicit selection but was absent by default. `print/bad-model`
  returned `ERROR` before init and exited 1. No in-band print setter tested.
- Both actually sent Pro preview budget 1024 → Pro preview budget -1 → Flash
  `thinkingLevel: MEDIUM` → **Pro preview 1024 again** on fresh load/resume
  without flags. ACP load also showed default mode. Old text and even the dummy
  signature went to Flash. Acceptance by a real model is unknown. Save intended
  settings and reapply/verify before the next prompt, not just on session creation.
  `acp/mid`: set Flash during partial output, accepted at 1182 ms, before
  the tool proposal at 1431 ms. Its tool follow-up still used Pro. Only the
  next explicit prompt used Flash. Prefer switching at idle boundaries.
- `auto`: a synthetic first prompt count of 850,000 caused both to make
  a checkpoint request on the second turn then generate from `<CONTEXT_SUMMARY>`.
  That wrapper included recent requests and `ANSWER_2` as the summary. It
  persisted on restart. Print reported `checkpoint` DONE **with usage**, no
  summary delta. ACP showed no explicit checkpoint or summary even on load;
  old text still replayed. Gauge 850008 → 28 → 38, second prompt usage **66**
  including the checkpoint. Don't infer compaction solely from a gauge drop.
- `compact`: ACP didn't list compact in `available_commands_update`;
  trial `session/compact` returned `-32601` and `/compact` as prompt text went
  to the model literally. Print with slash expansion enabled made a checkpoint,
  `SUCCESS` with empty response; the next input used it. `literal` with print
  slash expansion disabled like #122 just sent `/compact` to the model. Don't
  silently enable commands to implement a button. This isn't Fleet compaction.

## Failures that matter to the UI

| Injection | ACP | Print |
| --- | --- | --- |
| HTTP `400`, `429`, `503`, or `later` (400 after success) | `agent_message_chunk` containing ⚠ and upstream details, `end_turn` without usage, exit 0 after stdin close | `error_message` DONE, result `ERROR`, `finished_reason: error`, exit 3. Stderr `AGY_ERROR:` JSON includes HTTP code and retryable false/true/true. Later error retained prior usage. |
| `missing` session | `-32002` | `ERROR` before init, exit 1 |
| `tool`: MCP `isError: true` | `tool_call` → `tool_call_update` failed, `rawOutput`, replayed failed call | `tool_info.error` and tool step ERROR |
| `limit`: `MAX_TOKENS` after preview | Showed and replayed discarded attempt **and** replacement, `end_turn` | ACTIVE preview then agent ERROR with usage, `error_message`, final `SUCCESS` with just replacement |
| `safety`: empty text + `SAFETY` | Replacement answer, both attempts counted | Agent ERROR with usage then replacement `SUCCESS` |
| `eof`: valid SSE frames then HTTP/1.0 close, no STOP or usage | `end_turn`, partial text retained | `SUCCESS`, partial response, zero totals |

The HTTP warning replayed as assistant text but the next model input contained
both user prompts without the warning. No reliable typed distinction from
ordinary text here. Don't parse a warning prefix as trusted control data. Both
interfaces sent the MCP error to the model and finished normally after a canned
answer. Both also made a follow-up with a native error notice on `limit` and
`safety` despite the API retry setting. For `limit` the next request omitted
the discarded answer. `acp/cancel` during the same partial stream returned
`cancelled`; partial thought/text replayed but were absent in the next input.
A stop or missing result isn't rollback. These outcomes are not retry policies.
`eof` is a **clean end of a close-delimited body** missing the model finish
signal, not a transport failure. Aborted chunked/HTTP2 streams are untested.

## Fleet implications

1. For a native UI keep a single private owner, serialize prompts by default,
   queue locally, and record sends, attachment references, selected settings,
   usage and observed finishes independently. On reconnect rebuild the view
   from load rather than appending duplicates. Mark uncertain work, don't
   automatically resubmit. Use native tool events for display, not execution.
   Validate and cap attachments before sending; don't promise original ordering
   or infer bytes from links. Make reasoning display and retention explicit.
2. If typed upstream failure detection is mandatory, **ACP alone fell short**.
   Show the timeline and stop reason, not a green success badge. Print is better
   for job supervision; check result and process, bound and redact diagnostics.
   Neither terminal status proves a complete upstream stream.
3. #122 holds a real MCP callback across Fleet `Yield`s. Swapping stdout formats
   doesn't implement that handoff, resolve steering vs queue, or permit arbitrary
   role changes. Its `runtime/native.py` currently counts only DONE agent steps:
   it would miss the metered `checkpoint` here. It also accumulates preview text,
   rejects `error_message` and discards stderr, so don't assume the observed
   native recovery/diagnostics reach Fleet. Test checkpoint and errored-step
   usage, preview reconciliation and failure reporting separately before changing
   that contract. The CLI model switch isn't a test of #122's context guards.

## Reproduce

On a disposable Linux x64 VM with merged `/usr`, `/usr/lib64`, Bash, iproute2,
util-linux, chroot, timeout, Python 3.11+ at `/usr/bin/python3` and unprivileged
user/network/mount/PID namespaces, from this directory:

```bash
set -eu
d=$(mktemp -d)
echo "Remove $d after inspection"
env -i PATH=/usr/bin:/bin curl -q -fsSL https://storage.googleapis.com/antigravity-public/antigravity-cli/1.6.1-5833254750781440/linux-x64/cli_linux_x64.tar.gz -o "$d/agy.tar.gz"
echo "30b9f46b8d3574f6b264ea4599d98ef026e32b46e0bcb1605221d8e2796968adf7ab5e5fafefde73719bca5fc3cc481fdc2716061d0463c76961533e3ebcf2c0  $d/agy.tar.gz" | sha512sum -c -
tar -xzf "$d/agy.tar.gz" -C "$d" antigravity
./run.sh "$d/antigravity" > "$d/all.jsonl"
grep -c '"pass"' "$d/all.jsonl"
# Or just a pair:
./run.sh "$d/antigravity" acp/auto print/auto
```

Use **only run.sh**. It checks the unmodified executable SHA-512 too, clears
ambient environment, brings up only loopback, chroots to tmpfs with read-only
system and probe mounts, drops capabilities and bounds runtime. Fresh private
home and work directory per case, reused only within that case. Updates off,
ACP telemetry disabled, print `--no-server -p ''` with stream-json both ways,
`AGY_CLI_MODEL_API_MAX_RETRIES=0`, limited profile and inert local MCP.
Print `init.tools` listed 60 names despite the empty profile tool list. Don't
infer effective capabilities from that list; the trace omits Gemini tool
schemas. Only the scripted MCP call is proposed. Fake Gemini checks the dummy key. `tool` and `mid` wait for MCP listing on ACP
plus 100 ms: an earlier immediate submission got `unknown tool` instead. Not
an MCP readiness contract. No credentials, login, cloud service, native history
edits, production isolation, Fleet runtime or live billing tested.

Only `modelProvider: gemini` with a dummy API key. Catalog, usage and errors
may differ under OAuth. Empty ACP client capabilities and preallowed MCP:
no agent-to-client requests exercised. A real client needs permission handling.
Didn't test session fork/close, additional directories, HTTP MCP, system prompt
append, tier, auto-review, subagents or an in-band print stop.

Each JSONL row is `[starting interface/case, elapsed ms, channel, value]`.
`send`/`recv` are decoded CLI frames. `exec`, `stderr` and `exit` describe the
process. `in:N` is request line, generation config and contents; `out:N` is a
scripted SSE object. `error:N` and `eof` mark injected HTTP errors and ends
without STOP. `title` is counted separately. `pass` includes the main request
count; checks cover selected observations, not every field. The checked-in
sample is hand-selected for brevity; `in:N:config`
also omits contents. Generate the full trace above to inspect omissions. Times,
IDs and chunking vary. The delays make ordering observable, not guaranteed.
