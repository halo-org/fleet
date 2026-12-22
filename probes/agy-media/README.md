# Does stock agy 1.6.1 deliver Fleet attachments over ACP?

**Yes, without a workspace file.** For a small authorized MP4 on the tested
Gemini route, send this `session/prompt` block, substituting standard base64
of the original bytes. No file server, client filesystem capability, MCP or
native read permission needed. The URI is a label, not how agy got the data.

```json
{
  "type": "resource",
  "resource": {
    "uri": "fleet://blob/42",
    "mimeType": "video/mp4",
    "blob": "<base64>"
  }
}
```

Use `audio` with `mimeType: "audio/mp4"` and `image` with `mimeType: "image/gif"`
(both with base64 `data`) for the other two. **Transport evidence only.**
The receiver was a local HTTP recorder returning fixed SSE, not Google. It
cannot say whether a service accepts the MIME, decodes animation, samples the
right frames, hears audio or answers correctly. No Fleet implementation here.

## Wire results

December 22, 2026. 35 fresh sessions, 75 main requests to the fake
`gemini-3.1-pro-preview` route and 34 separate no-tools requests to
`gemini-3.1-flash-lite` (title). ACP v1 advertised `image`, `audio` and
`embeddedContext`, not a video block. Each case ran a second process after
clean exit with the same private HOME, cwd path and ID, `session/load`, then
a text-only `RESTART` prompt. Original staging files gone unless noted.

| First prompt | Main input | Title input | Main history after restart |
| --- | --- | --- | --- |
| `blob-mp4` as above, with text | exact `video/mp4`, `mediaProcessing: STATIC` | text only | exact video |
| `blob-m4a`, `audio-m4a` | exact `audio/mp4` | same audio | same audio |
| `blob-gif`, `image-gif` | exact `image/gif` | same GIF | same GIF |
| `named-*`: same blobs, `file:///attachment/test.ext` with **no** such file | same as `blob-*` | same as `blob-*` | same as `blob-*` |
| `only`: just the video blob | exact video | no request observed | same video |
| `mixed`: video blob, audio, GIF, interleaved text | joined text, video, audio, GIF | joined text, audio, GIF | all three |
| `samples`: two JPEGs and WAV | exact JPEGs in order and WAV | **all three** | all three |
| `link-*`: `resource_link` to `fleet://blob/42` | text naming resource and URI | same reference | reference only |
| `file-*`, `local-*`: `resource_link` to real file outside/inside disposable cwd | `@[absolute path]` and a `[File]` note, no MIME/size | path mention | no bytes |
| `missing-mp4`: nonexistent `file:` link | still a file mention | path mention | no bytes |
| `t3-*`: saved-path text, plus `audio` only for M4A | paths, bytes only for M4A | likewise | likewise |

“Exact” means matching decoded byte length and SHA-256 of `inlineData`, not a
metadata hint or a plausible answer. No `fileData` in the captured contents.
`STATIC` is a wire value, not evidence about temporal processing. The direct
MP4 part didn't have the time window of the tool result below.

- `untyped-mp4` (no MIME), `octet-mp4` (`application/octet-stream`),
  `empty-mp4` (empty blob) and `video-mp4` (deliberately nonstandard
  `type: "video"` with `data`) **silently lost the media**. Both endpoints
  got `BEFOREAFTER`, no bytes or useful reference. The client got the fake
  answer and `end_turn` just like successful delivery. In contrast `broken-mp4`
  (`!!!` instead of base64) failed with `-32602` at `prompt[1]` before either
  inference. Only the restart text caused calls in that case.
- No workspace dependency does **not** mean no local copies. After exit,
  `upload` records showed matching hashes in agy's private HOME under
  `.gemini/antigravity-cli/brain/<id>/.user_uploaded/` for all three direct
  formats. GIF and JPEG paths also appeared in main request metadata. We
  retained agy's state for the restart, not the original source files.
- Even with working inline media, text moved together without a separator.
  `mixed` became `STARTVIDEOAUDIOIMAGE`. Include explicit separators and an
  ordered legend, not positional assumptions. Load replayed the text chunks,
  not the media; `only` had no user chunk. File links replayed as links with
  name and URI, Fleet links as text. Keep Fleet's typed history, not a
  reconstruction from this timeline. The title path is a second disclosure,
  including saved paths and even the proposed JPEG/WAV fallback.

## File reference plus one authorized read

`read-*` gave the model a `file:` link to one generated `/work/test.ext`.
`fetch-mp4` instead used T3-style text with `/attachment/test.mp4` outside
cwd. **No initial media**. Only in this tool experiment did the fake issue
`read_file` with that exact `Path`. An exact-argument `PreToolUse` guard and
one ACP `allow_once` for that call let agy read the file. No ACP filesystem
server. `deny-mp4` requested a second, existing copy at `/work/other.mp4`
instead: hook denial in the function response, no permission grant, no bytes.

- **Next** main request: original bytes nested in
  `functionResponse.parts[].inlineData`, not the user part. MP4 was `video/mp4`
  with `STATIC`, low resolution, 0–60 s and `FRAMES` + `AUDIO` metadata;
  M4A was `audio/m4a` (not Fleet's `audio/mp4`) with 300 s end offset;
  GIF `image/gif`, high resolution. These are defaults, not measured duration
  or evidence that the silent MP4 had an audio track. Full tiny files crossed
  the wire. No media in the title.
- **After removal**: history still included the tool response, now with an
  omission notice and no bytes, yet `end_turn`. `keep-mp4` retained the
  identical staged file across restart: bytes again, **no new ACP grant**.
  Don't treat one permission as limiting future transmission. A link is not
  a portable capability or a guarantee the model will request the read.

## What T3 Code does

Source inspection, not a run of T3. In `pingdotgg/t3code` at
`64c0efd6cbbda6866586c0c70b358f1208014f77`:

- `docs/user/providers-antigravity.md:47` describes native video via saved
  paths. `packages/provider-acp/src/server/adapter.ts:12496–12550` uses
  `providerMessageTextWithAttachmentPaths` in
  `packages/provider-core/src/server/attachmentPrompt.ts` to append a saved
  path for **each** attachment before appending native blocks.
- `apps/server/src/orchestration-v2/Adapters/AntigravityAdapter.ts:413` calls
  `buildAntigravityPrompt` in `apps/server/src/provider/acp/AntigravityAcpSupport.ts:374–598`
  and strips its duplicate text block. It stats the resolved file. MP4 video
  and GIF here are **path only**. No video blob, special video block or
  video `resource_link`. The native image allowlist excludes GIF. Audio,
  including `audio/mp4`, `audio/m4a` and `audio/x-m4a`, is inline when
  advertised and within T3's budgets (20 MiB/file, 30 MiB combined inline
  image/audio, 50 MiB total native); otherwise path only. PDF gets a file
  link and supported text gets an embedded text resource. These are adapter
  choices, not measured limits of this executable.
- `AntigravityClientFiles.ts` in the same `acp` directory is a bounded text
  reader, not a binary transport. `AntigravityTurnOutcome.test.ts:79` notes
  a 1.5.31 media-budget failure (25,165,824 bytes) after two video reads via
  `read_file`. Together with `fetch-mp4` this suggests how the docs can be
  true **without** automatic video delivery. We reproduced the attachment
  shape, not T3's full prompt, tool policy, managed runtime or account backend.
- `AntigravityTurnOutcome.ts:65–69,342–352,389–399` treats over-budget or
  invalid media in native history as a broken session: even another text
  prompt can fail on the saved media. T3 reports a fresh session next turn.
  Treat this as a risk to test, not a verified 1.6.1 failure or limit.

## Fleet decision (base `eceea03`)

Prefer the typed blob for small MP4s **if** that provider/model path is
validated and the disclosure is acceptable. It preserves more information
than sampling and doesn't require a shared workspace, a tool round trip or a
stable file. Use existing `ContentBlock::Attachment`, check stored metadata
and resolve only authorized attachments through `fleet_kit::Blobs`, not
arbitrary URIs, filenames or text. Bound decoded and encoded bytes including
history. Fleet store allows up to 40 MiB per message across up to 20 blobs
(`fleet-store/src/blob_records.rs`); that is **not** an agy budget. Reject or
explicitly describe unsupported input rather than silently submitting text.

Keep agy's HOME private per agent, with retention and cleanup tied to Fleet
access and deletion: revoking access to a blob won't erase copies. Plan to
rebuild a fresh native session from authorized Fleet history, adapting or
omitting incompatible media explicitly on recovery or model switch, rather
than changing the Fleet agent or stored events. Keep this in a provider
adapter. The separate `fc4cb75` scratch worker sends text and expects MCP
calls, not these native reads.

For large recordings, selected intervals, portability or an unverified native
route, **prefer bounded observations** if permitted. `fleet-kit/src/extraction.rs`
provides `Media::inspect` / `extract` on a `BlobId`; `fleet-media` runs
sandboxed decoders outside the agent. Request timed JPEGs with a small FPS,
size and interval budget and optional corresponding WAV (`ImagesAndAudio`),
or just audio for M4A. Label timestamps and gaps. `fleet-models/src/openai/video.rs`
illustrates limiting requests to attached sources; its provider tool protocol
is not ACP. `samples` tested the wire shape with generated equivalents, not
that Rust pipeline. Sampling can miss events, inflate size and expose frames
to the title model where the MP4 didn't. GIF is a Fleet **image**, not an
accepted recording for this extractor. Don't promise animated understanding
or an existing GIF sampling fallback. None of this needs a core change.

## Reproduce offline

Based on the launcher and binary pin at Fleet `f08b972` (`probes/agy-ui`),
with restrictions from `34e4478`. Use a disposable Linux x64 VM, merged
`/usr`, Bash, `ip`, util-linux namespaces, `chroot`, `timeout`, system Python
3.11+ and FFmpeg with lavfi and libx264. No Cargo dependencies. Supply the
unmodified `antigravity` extracted from the pinned official release in
`34e4478:probes/agy/README.md` (1.6.1-5833254750781440, Linux x64). This run
verified the archive before extraction:

```sh
echo '30b9f46b8d3574f6b264ea4599d98ef026e32b46e0bcb1605221d8e2796968adf7ab5e5fafefde73719bca5fc3cc481fdc2716061d0463c76961533e3ebcf2c0  agy.tar.gz' | sha512sum -c -
```

From this directory, **only via [run.sh](run.sh)** (it checks the executable
SHA-512 before launch; set `FFMPEG` to a trusted absolute path if needed):

```sh
./run.sh /absolute/path/to/antigravity > trace.jsonl
# Or append case names: blob-mp4 mixed read-mp4 keep-mp4 untyped-mp4
jq -c 'select(.[1]=="pass") | [.[0], (.[2]|map_values(map(map(.mimeType))))]' trace.jsonl
```

- FFmpeg (here n9.0.2) generates and decode-checks synthetic inputs outside
  the agent root: 1 s 32×32 two-frame H.264 MP4, animated GIF, AAC M4A from a
  250 ms 440 Hz tone, two JPEGs and WAV. `fleet-kit/src/media.rs` classified
  the same MP4 and M4A fixtures as `video/mp4` and `audio/mp4`.
- Each case gets fresh user, mount, PID, IPC, UTS and loopback-only network
  namespaces, tmpfs chroot, read-only binary and system bins/libs, minimal
  devices, no host HOME, sockets, project or `/proc`, dropped capabilities
  and no new privileges. Generated inputs removed before launch except the
  specific staged inputs where needed. Cleared env, disposable HOME and cwd,
  updates disabled, telemetry flag off, dummy key, loopback fake only. No
  live inference, login, ADC or cloud backend. No default components or MCP;
  strict permissions with file, shell and URL denials except the guarded read
  variant. Even `tools: []` leaves `manage_task` advertised. The isolation
  and fixed peer contain this experiment, not a claim that hooks fail closed
  or that agy never attempts other traffic.
- [probe.py](probe.py) checks stop reasons, inline digests and order, link
  mentions, guard outcomes, permission counts and missing-file notices. The
  fake fails the case on unexpected HTTP methods, endpoints or key.
- [wire.jsonl](wire.jsonl) contains selected records from one run:
  `[case, channel, value]`, including all prompts, replies, staged and
  upload digests, permissions, guards and `pass` rows.
  `pass` groups observed inline data by request in each channel, last main
  request after restart. `[]` means no request, `[[]]` one without media.
  For representative cases `main` and `title` include the route and contents
  from the fake, **not** something the ACP client can inspect. Base64 replaced
  with decoded sizes and SHA-256. IDs, times and encoder outputs can vary.
  No tests of large inputs, real model limits, compaction, crash recovery,
  model switching, concurrent sessions, or restart without agy's saved state.
