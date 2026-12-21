# One Fleet response via agy `finish`

**Use a fresh, isolated print job per `generate`, not a paused agent.** This
works as a proposal transport on the CLI's Gemini API-key path, subject to a
roughly 192 KB user-text cap. Account login and live Gemini were not tested.
It does **not** turn agy into a single inference or a tool-free process.
Preventing autonomous effects requires isolation. Neither `--agent` nor
`--json-schema` guarantees it.

## Suggested contract

Use the fixed schema in `probe.py` (`FIXED`, 337 bytes compact). For example:

```json
{
  "text": "Checking both files.",
  "calls": [
    { "key": ["read"], "input": { "path": "a" } },
    { "key": ["files", "read"], "input": { "path": "b" } }
  ]
}
```

Require both fields and close both envelope and call objects. Use a string
(empty for calls only), an ordered array (empty for text only), one or two key
strings for `ToolKey::Tool` or `Toolkit`, and an object for input. Put the
current visible `ModelTool`s and labeled history in one bounded user message.
Look up exact keys. No splitting, lossy normalization, model-supplied IDs or
async policy. Reject ambiguous definitions and malformed envelopes. The lab
also rejects the whole batch for any unoffered key or schema mismatch to
measure what a strict gate catches. **Not a proposed Fleet policy change**:
Fleet already has unknown-tool and tool input error outputs. Prefer preserving
those feedback paths over retrying the same prompt without feedback. Arbitrary
plugin schemas would also need bounded, offline validation with the right
dialect and reference scope.

Drain stream-json through exit. Require exit 0, exactly one final successful
`result` with `structured_output`, one clean `finish` step and no native tool
steps. Ignore `response` and deltas. `decode` illustrates this conservative
gate. It rejects even ERROR → DONE for the experiment; allowing a single
successful correction is a separate choice. Give each occurrence a fresh
agent-history-unique ID and take `is_async` from the current definition. Emit
one `ResponseEnd` with optional text first and all calls. Fleet alone appends,
executes and schedules. Don't feed an ACK to agy.

Still open: safely carrying `ModelContext.system_prompt` in the agent body,
pinning and identifying the served model for provenance (default model here,
no model ID in `init`), and mapping `ModelUsage`. Mock input, output and total
tokens accumulated across requests. That sum is **not** final context size.
`context` and cache writes aren't in the observed result. Thinking and cache
accounting weren't exercised.

## Observed on Linux x64, agy 1.6.1

These include observations from the trace, not just assertions. The final
suite had 36 fresh CLI jobs, 58 mock requests and one failed `exec`.

- **Wire.** One NDJSON user message then EOF. The CLI sent a Gemini
  `streamGenerateContent` POST. Agent instructions appeared in `systemInstruction`.
  `contents` had one user item wrapped in `<USER_REQUEST>` plus time and settings,
  not native role or tool history. The supplied schema appeared unchanged in
  `finish.parametersJsonSchema`, not a response format. Despite the long
  `init.tools` list, only `finish` and `manage_task` were declared.
- **Batch and replay.** Both fixed and typed schemas round-tripped text plus
  seven proposals, including identical reads, two toolkit reads, `write_role`
  with dynamic maps and nested config, code mode with a nested `Promise.all`
  script (one opaque string), and an async agent. Separate collision probes
  included `finish`, `manage_task`, `a.b` vs `a_b`, and `files__read` vs
  `["files","read"]` (adversarial keys, not all legal product aliases).
  Fresh jobs received the exact projected transcript with IDs, reverse-order
  results, an error, detach, steering, async-only answer, next user and late
  results. Rebinding `delegate` from async to sync changed only new proposals.
  History still arrived with no tools available. No Fleet tools were executed.
- **Size.** A typed `calls.items.anyOf` branch per key with singleton `enum`,
  description and original input schema worked here, including nested rejection.
  At 512 entries (128 aliases of the real four-tool toolkit), the 409,447-byte
  schema failed inline with `E2BIG` but reached the wire intact via a private
  schema file. A fixed shape with the catalog as JSON in its schema `description`
  also passed by file. Both inflate the request and stdout (`init` and `result`
  echo the schema). Neither proves real Gemini accepts or uses those schemas.
  Simply nesting schemas can break root-relative `$ref`s.
- **Silent loss.** Putting that catalog in user text cut off the tail and all
  history. With just history, 190,000 ASCII filler bytes fit, 193,000 did not.
  The wire had 192,000 bytes including the opening wrapper, then a truncation
  marker. **No failure on stdout**; even a valid proposal for an unseen key
  passed local validation because the mock knew the answer. Preflight bytes
  with headroom before launching. Compact oversized history through Fleet;
  move or reject oversized catalogs rather than repeatedly compacting history.
- **Failures.** The fixed shape admits unknown keys and bad nested inputs;
  local validation caught them. Violations of the supplied schema became
  `finish ERROR` and `functionResponse.error`, then more inference. Eight bad
  finishes then a good one gave nine requests, one CLI turn, 585 mock tokens.
  An exploratory repeated-invalid run was still retrying at our 25 s cutoff.
  JSON-looking text alone gave four requests and `SUCCESS` without structured
  output. Two valid finishes gave two DONE steps but only the last result.
  A preamble in a separate SSE frame polluted `response`, not
  `structured_output`. Numeric
  `9007199254740993` came back as `9007199254740992`; use strings for exact IDs
  and guard unsafe numbers. Validation can't restore lost precision.
- **Native attempts.** With `excludeDefaultComponents: true`, `tools: [finish]`,
  deny settings and no MCP, `run_command`, `read_file`, `write_file` and
  `call_mcp_tool` returned unknown-tool errors. The wire names for command and
  files were checked in a separate declaration-only control with those tools
  listed. The suite also tries `view_file` and `write_to_file` from `init`.
  No workspace change or canary disclosure observed. **`manage_task` list
  actually ran**, even after `finish` in the same response. Other task actions
  weren't tried. These jobs can still end with valid structured success.
  Rejecting after the fact detects activity; it cannot undo it.

For a plugin, use `process.spawn-group` with an exact-allowlisted launcher, no
inherited env, private home, no real workspace or other capabilities, updater
off, bounded time/output and kill on cancellation. Fail on any `omitted` pipe
bytes; they could hide steps. A group isn't containment.
No continuation; reject incompatible continuation/compaction via existing
errors. This is a transport experiment, not a plugin, `get`/`compact`
implementation, test of model compliance, live costs, actual parallelism,
security proof or faithful replay of reasoning, media or trust boundaries.

## Reproduce

From this directory on a disposable merged-usr Linux x64 VM with Rust, Bash,
`uv`, `/usr/bin/python3` (tested 3.14), `ip`, `chroot`, `setpriv` and unprivileged
user, PID, mount and network namespaces. Same official archive as
`scratch/agy-native-loop` (`8e958dc`). Only setup downloads dependencies.

```sh
set -eu
d=$(mktemp -d)
curl -fsSL https://storage.googleapis.com/antigravity-public/antigravity-cli/1.6.1-5833254750781440/linux-x64/cli_linux_x64.tar.gz -o "$d/agy.tar.gz"
echo "30b9f46b8d3574f6b264ea4599d98ef026e32b46e0bcb1605221d8e2796968adf7ab5e5fafefde73719bca5fc3cc481fdc2716061d0463c76961533e3ebcf2c0  $d/agy.tar.gz" | sha512sum -c -
tar xzf "$d/agy.tar.gz" -C "$d" antigravity
uv pip install --python /usr/bin/python3 --target "$d/deps" jsonschema==4.25.1
./catalog.sh > "$d/catalog.json"
./run.sh "$d" > trace.jsonl
grep '^{"pass"' trace.jsonl
# Or select groups: ./run.sh "$d" history shapes invalid native precision
rm -rf "$d"
```

`catalog.sh` uses `git archive HEAD` and temporary Rust tests to export real
plugin listings. For wasm-only code mode it compiles the description and
`list_tools` method without the JS engine. The role bindings, responses, ID
allocation and results in history are simulated, not observations of the Fleet
runtime. `run.sh` checks the executable, clears the environment and runs in
a temporary chroot with loopback only, a dummy key, a new home and a canary
workspace per launch. No login, ACP, private APIs or external inference.
`request`/`reply` in the trace are observations at the mock, **not** plugin
inputs. `stdout` is the parsed CLI stream. The lab intentionally lets retries
finish or time out and records even responses that production should reject.
