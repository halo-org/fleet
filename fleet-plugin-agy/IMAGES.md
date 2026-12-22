# Where the screenshot went (stock agy 1.6.1)

**Yes at 10,240 bytes, no at 10,241 bytes in these tests.**
`fc4cb75` sends no image for a Fleet tool result. With a
small change to the model adapter, a normal Fleet `read` reached the mock
Gemini request byte-for-byte for the small PNG. **A larger one reached MCP
intact but disappeared from the model input.** The same native tool status
and offload message occur either way. Don't use ACP output, headless success
or an MCP receipt as proof of model delivery.

Scratch only, based on `fc4cb75` (Fleet ACP worker). Informed by
`scratch/agy-ui-wire` (`f08b972`) and `scratch/agy-acp-node` (`80da260`).
[Selected wire records](images.jsonl)
are observations from the [offline test](tests/images.py), not predictions
from the adapter. Three 25-case runs plus a separate baseline run. No live
service, model understanding or billing tested.

## Real Fleet path

All `fleet*` cases and `baseline` run [this ignored integration test](../fleet-wasm/src/wasm_models/agy.rs)
under the previous private provider binding. The first and **only** ACP
`session/prompt` is text `START_MARK`. The scripted Gemini proposes
`call_mcp_tool(fleet, read, {path: "screen.png"})` (`gem-1`). agy asks the
worker over stdio MCP. While the real request is held across `Yield`,
`fleet_core::run` executes `tools:read` from the unchanged Wasm tools plugin
against a separate read-only host workspace. No canned tool result here.
The test checks the file-backed store's ordered events, matching Fleet call
and result IDs, description and typed PNG attachment, equality of stored
blob and fixture file, final answer and completed turn. No extra input,
second read call or steering. The native `gem-1` and Fleet IDs differ.

- `baseline`: same lab and tools, original `fc4cb75` agy component. Even
  with a blob capability, it joins the description and `fleet://blob/…`
  reference into text. The trace shows a typed result in Fleet, **one text
  block** on MCP, no image at the mock endpoint.
- Scratch change: on exactly `[Text, Attachment(image/png)]` in a successful
  `ToolResult`, [the model component](src/request.rs) reads that blob ID
  through the existing read-only model blob capability. [The worker](runtime/native.py)
  returns the description and an MCP `image` block with `mimeType` and
  base64 `data` on **the pending reply**. No change to core, shared WIT,
  tools, stored events or steering. This narrow prototype matches the
  result **shape**, not a tool name. Denied access (`fleet-no-grant`) or
  exceeding the lab's 1 MiB blob read limit falls back to the previous
  reference text. Other blob errors propagate. Arbitrary layouts, multiple
  images, other media, client and detached attachments still use references.
- `tests/offline.py` observes outgoing worker frames only in the test. It
  doesn't patch agy. We compare the MCP result against the source and
  independently decode every Gemini `inlineData` with strict base64 and
  compare actual bytes, MIME, count and location. The fake observes HTTP
  requests directly, not the CLI's description of what it did.

## Wire observations

The fixture renders a synthetic 960×540 dashboard screenshot, not a capture
of a real user's desktop. A is teal (7,822 bytes, SHA-256
`6875b13eec6a799d8157c89b0bf106ed380f9567016dd2c0c51d186b6bf0fcc2`),
B is purple. L adds a gradient (103,956 bytes, SHA-256
`e03f71fa23a237ebfb9464d0b1aa9ee4779b79b10a6f323cb57b934393fbeb4a`).
For the boundary pair we add a valid PNG `tEXt` chunk to A, changing only
comment length, **not pixels**. Both encode to 13,656 base64 characters.
The difference tracks decoded file size, not encoded length. We didn't vary
text length to check if it contributes to a shared limit.

| MCP image next to the same text | Raw ACP `tool` | ACP Fleet `fleet` | Headless `print` |
| --- | --- | --- | --- |
| A | identical | identical | identical |
| A padded to 10,240 bytes | identical | identical | identical |
| A padded to 10,241 bytes | absent | absent | absent |
| L | absent | absent | absent |

- All three use stock agy and its own MCP client. Raw cases use an inert
  stdio MCP peer rather than Fleet. Print is `--no-server -p START_MARK
  --output-format stream-json --disable-slash-commands --agent fleet`.
  This tests MCP **output**, not image input on print stdin.
- The first `gemini-3.1-pro-preview` request has no image in these cases.
  In the second, the matching `functionResponse` has `response.output`
  containing the description and `[Resource offloaded to file:///…/media_0.png]`.
  Where delivered, there is **also** exactly one
  `functionResponse.parts[0].inlineData` (`image/png`) inside a message
  with role `model`, not a new user message. Otherwise no inline
  image anywhere in the request. ACP `rawOutput` and the displayed content
  were text in both cases; print's tool step also showed text. The file URI
  itself isn't media delivered to a remote model. Don't dereference it.
- The adapter doesn't implement this cutoff. Even for L the outgoing Fleet
  MCP image matched. The difference appeared downstream of the
  reply. For example, `fleet-10240` returned 10,240 bytes on MCP and the
  same bytes in the function response. `fleet-10241` returned all 10,241
  bytes on MCP but only text in the function response. This isn't a
  documented guarantee for other versions, transports, media, multiple
  blocks, models or auth paths.

### Native steering, not a Fleet workaround

In the raw ACP cases we wait for the actual `tools/call`, then, if testing
steering, send exactly one overlapping `session/prompt` (RPC 4) in the same
session. We wait for RPC 3's `end_turn` **before** releasing that MCP call.
At that point there was still just one main inference. The next request
contained START, call, result, then the steered user input. RPC 4 finished
after the answer. In `same`, we sent RPC 4 at 398 ms while the call was
held. RPC 3 returned at 424 ms, then we released the result. Main #2 arrived
at 438 ms and RPC 4 returned at 445 ms. No extra tool execution for steering
and no hooks injecting these prompts. The Fleet adapter still uses one
prompt per task.

| Cases | Inline PNGs on the native follow-up, in order |
| --- | --- |
| `user`, `user-large`, `user-text` | A or L once on the original user message. A text-only steer didn't copy A. |
| `steer`, `image-only`, `steer-large` | A or L once on the **new** user message after a text-only result. Image-only had empty user text. |
| `user-steer` | Original B, steered A. No substitution. |
| `tool-text` | A once inside the response, none on the text steer. |
| `same` | A twice, once on each of the two explicit deliveries (tool, user). No deduplication. |
| `same-large` | L **only** on the steer. The tool copy was absent. |
| `distinct`, `history` | Tool A, user B. `history` then proposed a separate inert MCP ping. Request 3 retained that prefix with one of each, not extra injections. |

A first-prompt user upload also appeared in **both** the separate ACP
`gemini-3.1-flash-lite` title request and main #1. Its appearance again
on #2 is history, not a fresh upload. No tool or steer image in the title
requests. No print title seen. The title call happened despite ACP telemetry
being disabled. Native metadata exposed agent-local paths in model input.

Don't silently turn a tool result into another user action to get around
this. It changes attribution and can duplicate the image. No automatic
resend, path scanning, resizing or second prompt in the Fleet path. The
raw overlap experiment is a controlled ordering, not a guarantee about
races, cancellation, crash recovery, replay, prompts sent in bursts, how
the real API would validate the request, or whether the model used the image.

## Reproduce

Use a disposable Linux x64 VM with the [offline prerequisites and pinned
archive download](README.md#offline-verification). From the repo root,
with `$d/antigravity` extracted **after checking the archive SHA-512**:

```bash
set -eu
export CARGO_PROFILE_TEST_DEBUG=0
run=fleet-plugin-agy/tests/isolated.sh
"$run" "$d/antigravity" images > "$d/images.log"
grep '"pass"' "$d/images.log"
# Or select cases, e.g.:
"$run" "$d/antigravity" tool print steer same fleet fleet-large
# Compare the original adapter in the same host fixture.
mkdir "$d/old"
git archive fc4cb75 | tar -x -C "$d/old"
(cd "$d/old" && cargo build --locked --target wasm32-unknown-unknown --release -p fleet-plugin-agy)
"$run" "$d/antigravity" baseline "$d/old/target/wasm32-unknown-unknown/release/fleet_plugin_agy.wasm"
# Original integration checks:
"$run" "$d/antigravity"
```

Only run via `isolated.sh`. Dependency setup and public download outside
the lab. The launcher checks the executable SHA-512, clears the environment,
unshares user, network, mount and PID namespaces, brings up only loopback,
masks homes and uses disposable tmpfs, a read-only lab and dropped capabilities.
Fresh home and cwd per case, updates disabled, limited profile, preallowed
fixture tools, dummy API key checked on the loopback SSE server, no live auth,
login or cloud calls. Not a production sandbox. No provider history edits,
artifact reads, inference proxy, implicit file or URI resolution, synthetic
user fallback or forced native follow-up. Stock agy itself manages private
files and session history. No promise of zero local writes.

JSONL: `[case, elapsed ms, channel, value]`. `main:N` and `title` are Gemini
request contents. `out` is a scripted response part. `send`, `reply`,
`update`, `print`, `held` and `release` describe CLI or MCP traffic.
For Fleet, `events`, `prompt`, `mcp` and `update` are collected **after**
test exit; their times are collection times. `pass` counts image bytes
on the first MCP result and in its Gemini function response, **not** user
uploads. Binary fields are replaced by decoded byte count and SHA-256.
IDs, native paths, timing, title ordering
and compression may vary. The checked-in subset omits setup and repeated
frames; regenerate for all observations.
