# ACP image experiment on #122

Scratch only, based on `4d975c5`. ACP solves a real problem for this adapter:
stock print accepts text on its stream input, but not these image blocks. It
does **not** replace the worker, MCP or scheduler handoff. I would not switch
#122 in place without resolving the extra native title disclosure and the
weaker failure signal.

## What went over the wire

Run the [isolated launcher](README.md#offline-verification). The test uses the
real Fleet store, scheduler, Wasm host, embedded Node adapter and unmodified
Linux x64 CLI 1.6.1. Only Gemini is a loopback SSE fixture. The test preload
observes the ACP prompt writes, not provider traffic. Independently, the fake
Gemini checks what the CLI actually submitted for inference. These are
synthetic requests and answers, not evidence of model understanding or cost.

| Fixture | Bytes | SHA-256 prefix |
| --- | ---: | --- |
| A: Fleet store test PNG, 2 × 1 (`image/*` client block) | 72 | `78253200c249` |
| B: 1 × 1 PNG from the square tool | 68 | `63ef318d96b5` |
| C: generated 384 × 256 PNG | 295326 | `a266f2841a71` |
| C′: native JPEG of C | 75040 | `bd7ddfa655fa` |

The fixture uploads all three originals into redb. A uses the wildcard shape
produced by Fleet's API and preserved by the store. B and C have exact types.
The fixture compares decoded A and B byte for byte and pins the full digest
of C′. It checks the count of inline parts and the occurrences of each
encoded payload in each request. Actual
`session/prompt` image lists on **one** session: `[A]`, `[]`, `[C]`, `[]`. C crosses
multiple 64 KiB workspace writes unchanged but is **not** byte-identical at
Gemini. Do not promise lossless delivery, even for PNG.

| Destination | New work | All inline media in request order |
| --- | --- | --- |
| Flash Lite title | First client text and image | A |
| Pro preview 1 | Text, image marker, text | A |
| Pro preview 2 | `square(7)` → 49, first steer, second steer | A, B in `functionResponse.parts` |
| Pro preview 3 | `square(49)` → tool error | A, B |
| Pro preview 4 | New CLI process, queued turn after ANSWER | A, B |
| Pro preview 5 | Reopened store, new Wasm registry, worker and CLI, image-only client turn | A, B, C′ |
| Pro preview 6 | New text turn, fixture returns HTTP 429 | A, B, C′ |

A and B recur because the CLI sends native **history**. Neither is replayed
as a new Fleet prompt or tool result. The first call's result stays a tool
result, not a new user image. Tool dispatch checks the committed Fleet call.
The next argument comes from the actual native function response. The two
committed steers wait for operator confirmation and enter through the next
root hook. A probe with an image steer is refused before releasing the RPC.
The queued turn is absent from the first three requests. The fixture verifies
distinct Fleet calls, compaction, usage and completed turns, not just stdout.

The second case restarts with an unsubmitted image checkpoint. Concurrent
retries return the same ready response. Only one ACP prompt, one title and
one main inference occur. Killing the owner with the first result committed
but still held, fencing and restarting stalls with unchanged history. No blind
prompt retry, restored RPC or claim of exactly-once execution.

## Consequences

- Even with `--disable-telemetry`, `gemini-3.1-flash-lite` received A **and
  its prompt text** in a separate no-tools title request. Neither a trial
  `aiTitle: false` setting nor `AGY_CLI_NONINTERACTIVE_HEADLESS=true` prevented
  this here. Neither workaround is shipped. The test accounts for the request
  separately. The explicit opt-in is not an enforcement mechanism. Don't use
  this if the extra disclosure is unacceptable.
- The adapter marks image positions with blob URIs because native input groups
  text before images. Native metadata can also include private file paths.
  The adapter never follows a model-supplied URI. This test covers tiny PNGs
  and one larger client PNG, not large tool images, multiple images in a single
  message, JPEG/WebP input, the size ceiling or native compaction. No delivery
  receipt exists for arbitrary media. A successful ACP reply or text replay alone
  cannot tell you what bytes reached inference.
- ACP's `turnUsage` is cumulative per prompt, `used` a gauge. Input/read/output
  deltas and the context gauge in the first four segments were `10/2/7/17`, `15/3/8/23`,
  `20/4/9/29`, `25/5/10/35`. Don't add terminal totals twice. The synthetic
  title usage was absent. Nonzero cache writes are unverified. Waiting for
  the ACP tool announcement as well as the live RPC helps with stdout ordering.
  Matching arguments isn't a durable join: MCP lacks the ACP tool ID. Late
  usage, parallel tools and identical siblings remain risks.
- `end_turn`, text and clean exit are **not** proof of successful inference.
  The earlier `f08b972` probes saw HTTP failures rendered as assistant warnings,
  partial answers and discarded attempts. This scratch requires advancing
  output usage on the final reply. The 429 case stalls instead of committing
  the warning as a completed answer. This also refuses genuine unmetered
  answers and cannot detect every failure or discarded attempt. It does not
  infer error policy from prose. Slash command filtering and exact
  steering echo checks can also reject valid input.
- This adds a small ACP client, not a second agent loop. The Wasm component
  embeds the same four runtime modules; the model imports the existing read-only
  blobs interface and uses base64. No npm package, server setup grant, role
  workspace, new core semantics or change to the credential boundary. Base64
  costs roughly a third extra on the wire plus in-memory copies and sensitive
  staging in the ready journal. See the README for framing and isolation limits.

## Design references

`fc4cb75` (Python direct swap), `f08b972` (UI wire) and `80da260` (Node probes)
are scratch commits, not runtime dependencies. As in T3 Code's
[AntigravityAcpSupport.ts](https://github.com/pingdotgg/t3code/blob/64c0efd6cbbda6866586c0c70b358f1208014f77/apps/server/src/provider/acp/AntigravityAcpSupport.ts),
check image capability, send typed base64 blocks, resume without timeline replay
and reapply model selection. Fleet uses immutable blob metadata and bounded
reads rather than paths. No path-only image fallback, overlapping prompts,
client filesystem, terminal or permission approvals. Native authorization and
isolation remain prerequisites, not features supplied by ACP.
