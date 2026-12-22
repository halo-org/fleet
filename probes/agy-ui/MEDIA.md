# Stock agy 1.6.1 ACP media: admission isn't delivery

**Preflight the decoded bytes: 20 MiB per item, 30 MiB combined per prompt.**
That prevents two specific RPC rejections in this build. It doesn't guarantee
that a request will run, that every attachment will reach the answering model,
or even that the bytes will be the same. Don't advertise a safe count or a
second universal byte threshold. This does not propose an inference proxy.

[48 cases, 65 prompts](media.jsonl), December 22, 2026. Real pinned Linux x64
CLI, Gemini API-key mode with a dummy key and **only a local fake**. Default
main route `gemini-3.1-pro-preview`, separate `gemini-3.1-flash-lite` title.
We observed what left agy, **not** model acceptance, perception, tokenization
or cost. We consider only ACP data, stderr and process status client-visible;
we didn't examine native session files. See [reproduction](#reproduce) below. No Fleet runtime changes.

## What can be validated up front

| Probe | Result |
| --- | --- |
| `png20`, `wav20`, `pdf20` vs `*plus` | Each at 20,971,520 bytes passed the ACP size check. One byte more: `-32602`, `prompt[1]`, `media exceeds 20MB limit`. No main or title request for the rejection. WAV at equality still failed later. |
| `png30`, `png30plus`, `mixed30`, `mixed30plus` | 31,457,280 total passed; 31,457,281 rejected, `-32602`, `prompt[2]: total inline media exceeds 30MB limit` in the two-item cases with leading text. `mixed30plus` then sent `FOLLOW` in the same session; only that text reached both requests. |
| `repeat32` | Two **identical** 16 MiB PNGs rejected at block 2. Don't deduplicate the byte sum. |
| `pdfmixed`, `mixed-fit`, `mixed-fit-rev` | Inline PDF `resource.blob` counts too. 15 MiB PNG + 16 MiB PDF rejected. 10 MiB WAV + 20 MiB PDF, either order: both reached main unchanged. That's 30 MiB raw, over 40 million base64 characters. |
| `four`, `under` | Four distinct noisy 1660² PNGs totaling 33,084,152 bytes: rejected at block 4. Four 1510² totaling 27,375,822: all arrived as JPEG (6,949,040 bytes total). Don't subtract estimated compression savings before submission. |
| `issue`, `issue-under` | Like [#59638](https://github.com/pingdotgg/t3code/issues/59638), not its files or ordering: text, 17,000,000 and 5,300,000 byte WAVs, 17 generated PNGs, 42,720,961 bytes. Failed at **block 10** (eighth PNG). Same images with 4,000,000 and 3,200,000 byte WAVs: all 19 arrived, images converted. |

`initialize` reported `image`, `audio`, `embeddedContext` true, not byte
limits. Block indices are **zero-based ACP blocks**, not attachment numbers.
`mismatch` rejected PNG declared JPEG. `fakewav` forwarded three non-WAV bytes
labeled WAV. `unsupported` accepted the same bytes as `audio/blah`, sent **no
bytes** to main, just a model-facing unsupported-type/path note despite audio
upload metadata. ACP showed a normal answer and usage. `gif` passed a tiny GIF;
that doesn't establish animation support. Validate content independently.

## What arrived, in what order

- `order`: text A, PNG1, B, WAV1, C, PNG2, D, WAV2, E, PDF, F became **ABCDEF**
  without separators, then PNG1, WAV1, PNG2, WAV2, PDF in both requests. Main
  adds native wrappers/metadata. `reverse` sent just the media in reverse order; agy preserved it.
  `duplicate` kept both copies of each. `many` preserved all **101** small
  PNGs, in order. No general maximum established. `transformed` kept the same
  relative media order across conversions. Don't use text position to bind a
  caption or rely on the ordinal of a survivor after omissions.
- `cut`: same 8² pixels, padded PNGs of 131,071 / 131,072 / 131,073 bytes:
  unchanged / 599-byte JPEG / same JPEG. `pixels`: a solid 2000×1000 stayed
  identical; 2001×1000 → 2000×999 PNG, **29,025 → 39,507 bytes**; 1500×2001 →
  1499×2000, 4096×2048 → 2000×1000. `transformed`: a noisy 2500×1600 PNG →
  2000×1280 JPEG. These are examples, not a general encoder specification.
- `jpeg`: resubmitted ten copies of agy's 3,022,682-byte JPEG output as a new
  ACP prompt. Main carried all ten plus the first turn's copy. `history`: six
  turns with distinct 12 MiB WAVs, then cold `session/load` + `FOLLOW`. All
  **72 MiB** were still in request 7; replay user chunks were just text. Fake
  usage was tiny, not an estimate of real context. This contradicts applying
  the issue's proposed 24 MiB request / 18 MiB decoded cap here. T3's [older
  fixture](https://github.com/pingdotgg/t3code/blob/6bee9cfa022327c41ac9422ca7cc2ec9e433c6b9/apps/server/src/provider/acp/AntigravityTurnOutcome.test.ts#L79-L82)
  records a 25,165,824 limit after **tool reads of two videos on 1.5.31**.
  No tool-read media or video tested here; ACP preflight can't bound those.
- `title-all`: title got three 10 MiB items. `title-skip`: title skipped the
  10 MiB + 1 WAV but included the following PNG and short WAV; main got all.
  `mixed-fit` and reverse: title got only WAV. Title isn't a delivery receipt,
  or necessarily a privacy-preserving subset of main.

## Accepted prompts that didn't work as expected

**Text loss:** in `twotext`, title got all 240,004 ASCII characters. Main text
including wrappers ended with `<truncated 48661 bytes>` and lacked the final D,
closing wrapper and upload metadata. Both got the PNG.

**Fresh session:** `wave12` and `two6` (one 12 MiB or two 6 MiB WAVs) reached
main. `wave13`, `two7`, `wav20`, `mixed30`, `three` (three **7,000,000** byte
WAVs as in the issue) and `withtext` (same 12 MiB WAV plus 180,003 text bytes)
got **no main request** for that prompt. An `agent_message_chunk` warned
`no messages fit within the context token budget`, then `end_turn` without
usage. `wave13`'s later `FOLLOW` worked; its main request lacked **both** the
previous text and the audio. `three` sent all three to **title**.
This isn't the 1.6.0 report's third-file-only omission.
Don't hardcode even 12 MiB as safe, or treat warning-shaped text as typed RPC.

**After a short successful turn:** agy can checkpoint. Number 2 below is a
request for a continuation summary, number 3 is the request producing the
visible answer from `<CONTEXT_SUMMARY>`. The fake returned `ANSWER_2` as the
summary; a real summary could retain information but cannot guarantee fidelity.

| Case | Request 2 | Request 3 |
| --- | --- | --- |
| `three-warm` | All three WAVs | Zero, three token-budget omission notes. Still absent on `FOLLOW`. |
| `mixed-warm`, `reverse-warm` | PNG1, 7 MiB WAV1, PDF, 7 MiB WAV2, PNG2 or reverse | PNG1, PDF, PNG2 or reverse. Both WAVs omitted. |
| `image-compact` | 18 previous JPEGs plus new 14 MiB WAV | First ten JPEGs only. |
| `auto` | 18 new tiny PNGs | First ten; eight omitted. |
| `auto-pair` | Eight earlier + eight new tiny PNGs | First five of **each**, earlier group first. |
| `auto-one` | Single new 1 MiB WAV | No inline media. |

Only `auto*` forced pressure via 850,000 synthetic first prompt tokens as in
`f08b972`. The other rows used ordinary tiny synthetic usage. **Silent to the
client**: omission text in Gemini input, not an ACP attachment failure. Normal
`ANSWER_3`, `end_turn`, metered result (66 synthetic tokens across requests 2
and 3). Gauges changed but don't identify missing files. The checkpoint **did**
receive bytes; absence in the answer request doesn't mean they never left agy.

## T3 Code today, not just the issue

Source inspection, not a T3 runtime test. `pingdotgg/t3code` main
[`6bee9cfa`](https://github.com/pingdotgg/t3code/tree/6bee9cfa022327c41ac9422ca7cc2ec9e433c6b9),
December 22. Rechecked these files at `3f6a5ae1`; unchanged.
[#59669](https://github.com/pingdotgg/t3code/pull/59669) merged
December 18 after the 1.6.0 report.

- [Shared caps](https://github.com/pingdotgg/t3code/blob/6bee9cfa022327c41ac9422ca7cc2ec9e433c6b9/packages/contracts/src/chatAttachment.ts#L14-L19)
  include 100 attachments, 10 MiB/image, 80 MiB total images and 50 MiB file.
  [Antigravity's builder](https://github.com/pingdotgg/t3code/blob/6bee9cfa022327c41ac9422ca7cc2ec9e433c6b9/apps/server/src/provider/acp/AntigravityAcpSupport.ts#L373-L604)
  has **both** a 50 MiB native total and a separate 30 MiB decoded image + audio
  sum. 20 MiB/audio, 1 MiB/text file. It checks capabilities/types, stats,
  bounded reads and actual lengths. Images use header-based MIME fallback to
  declared type. Files over individual/overall budgets can stay path-only;
  oversize images can error. An otherwise eligible image or audio item that
  would cross 30 MiB is **skipped**, not a break: later smaller items may fit.
  Four 8 MiB images thus inline three by inspection. The [test](https://github.com/pingdotgg/t3code/blob/6bee9cfa022327c41ac9422ca7cc2ec9e433c6b9/apps/server/src/provider/acp/AntigravityAcpSupport.test.ts#L565-L602)
  permits rejection or staying under budget; it doesn't check model delivery.
- [Paths in text](https://github.com/pingdotgg/t3code/blob/6bee9cfa022327c41ac9422ca7cc2ec9e433c6b9/packages/provider-core/src/server/attachmentPrompt.ts#L172-L195)
  apply even to skipped items. [Assembly](https://github.com/pingdotgg/t3code/blob/6bee9cfa022327c41ac9422ca7cc2ec9e433c6b9/packages/provider-acp/src/server/adapter.ts#L11193-L11270)
  puts message text ahead of attachment blocks, with possible app context before
  and runtime instructions after. PDF uses `resource_link`, **not** inline blob.
  `filelink` with a real readable PDF in cwd produced `@[path]` plus file
  metadata, no PDF bytes. A readable path, permission and tool use are separate.
- [Adapter](https://github.com/pingdotgg/t3code/blob/6bee9cfa022327c41ac9422ca7cc2ec9e433c6b9/apps/server/src/orchestration-v2/Adapters/AntigravityAdapter.ts#L495)
  now has [promptFailure](https://github.com/pingdotgg/t3code/blob/6bee9cfa022327c41ac9422ca7cc2ec9e433c6b9/apps/server/src/provider/acp/AntigravityPromptFailure.ts),
  but for storage-full exits. [Fallback](https://github.com/pingdotgg/t3code/blob/6bee9cfa022327c41ac9422ca7cc2ec9e433c6b9/packages/provider-acp/src/server/adapter.ts#L11631-L11647)
  [curates](https://github.com/pingdotgg/t3code/blob/6bee9cfa022327c41ac9422ca7cc2ec9e433c6b9/packages/provider-core/src/server/failure.ts#L229-L234)
  `-32000`, not this `-32602`. [Saved history error handling](https://github.com/pingdotgg/t3code/blob/6bee9cfa022327c41ac9422ca7cc2ec9e433c6b9/apps/server/src/provider/acp/AntigravityTurnOutcome.ts#L342-L353)
  needs an explicit error. T3 can also [read native SQLite steps](https://github.com/pingdotgg/t3code/blob/6bee9cfa022327c41ac9422ca7cc2ec9e433c6b9/apps/server/src/provider/acp/AntigravityTurnOutcome.ts#L433-L534)
  to check apparent success for errors. Whether our context warnings leave such
  steps is unknown. This isn't per-attachment confirmation.

## Fleet advice

1. Keep version-specific validation at the agy client, not in core. Check
   capabilities, allowlisted formats and real file content. Bound reads, pixel
   dimensions, decompression, count, text and serialized frame size for resource
   safety. The [40 MiB source read](../../fleet-media/src/lib.rs#L101-L104) for
   Fleet's media decoder is not an agy limit. Count actual decoded bytes of
   **every** inline item, including duplicates and embedded binary blocks,
   after Fleet's own conversions but before agy's. Recheck at send; keep a
   block-to-attachment map. Show which file crossed which cap and how to
   shrink/remove it. Don't expose arbitrary provider errors/paths or retry
   the same oversized payload blindly.
2. Preserve original bytes, order and references separately. Make reduced,
   linked and excluded items explicit before sending. Prefer a short leading
   manifest and stable labels; don't imply exact interleaving. Don't silently
   downgrade to paths or split turns: splitting can avoid admission errors,
   not guarantee simultaneous access. Offer smaller batches, crops, shorter
   audio or transcripts with consent. Account for title and summary disclosure.
3. Label ACP submission, not verified delivery. Neither stop reason, usage,
   transcript replay nor a small file proves inclusion. If complete ordered
   evidence is required, stock ACP alone is insufficient; don't claim it from
   preflight. No change to Fleet retry or completion semantics follows.

## Reproduce

Use the [prior setup](README.md#reproduce) for the verified release. From here,
**only through the wrapper**, on a disposable Linux x64 VM with room for large
base64 frames and temporary copies:

```bash
./run.sh "$d/antigravity" media > "$d/media.jsonl"
# Or select cases
./run.sh "$d/antigravity" media order png30plus three three-warm auto-pair
```

[media.py](media.py) reuses `f08b972`'s client, limited profile and fake SSE
peer with no MCP configured. Same cleared environment, network/mount/PID/user
namespaces, explicit sole-loopback check as in `80da260`, tmpfs chroot, read-only
mounts, capabilities dropped, private temporary HOME and cwd per case, telemetry
and updates off. No credentials, login, real inference, account, billing, cloud
backend or native history edits. No claims for other builds, models or auth modes.

JSONL rows: `send` ordered prompt blocks, `requests` `[title or main number,
contents]` in arrival order, each content `[role, ...parts]`. Binary entries
are `[MIME, decoded bytes, SHA-256 first 16 hex, optional width, height]`.
Text over 3,000 characters is abbreviated with byte count, edges and omission
lines. `routes` maps request labels to model paths. `updates` after setup
keeps update bodies except the command list and abbreviates content as above.
`result` has RPC replies in prompt order, `exit` process statuses. Cases without a
recorded title wait one extra second before stdin closes. IDs, paths,
timing and some updates vary. `check` asserts selected findings. PNGs use
seeded noise or flat RGB and optional valid ancillary padding; WAVs use Python
`wave`, mono 8 kHz 8-bit PCM except explicit marker cases. PDF is a blank page
with optional whitespace padding. These exercise transport, not media quality.
