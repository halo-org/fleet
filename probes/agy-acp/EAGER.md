# Eager Fleet tools in restricted agy ACP 1.6.1

**Yes to per-tool Gemini functions and dropping the duplicate prompt catalog
for this session server. No to dropping MCP or the authorization checks.
Images work as tool results with or without eager.** This is a stock CLI
probe on `80da260`, not a change to Fleet Models or print.

[T3 Code at 64c0efd](https://github.com/pingdotgg/t3code/blob/64c0efd6cbbda6866586c0c70b358f1208014f77/apps/server/src/provider/acp/AntigravityAcpSupport.ts#L111-L128)
checks the agent version (>= 1.5.26). I tested only 1.6.1. `initialize`
didn't advertise eagerness. [client.mjs](client.mjs) adds just this field
alongside `cwd` and `mcpServers` on `session/new` or `session/load`:

```json
{
  "_meta": {
    "antigravity": {
      "eagerMcpServers": ["fleet"]
    }
  }
}
```

## What the model actually gets

In `pair` the same loopback HTTP MCP server listed `lookup` and `get_chart-2`.
No catalog in the role, user message, or ACP append. Both actual Gemini
`systemInstruction`s were just `ROLE_MARK` wrapped in system prompt tags.

| Observation | Default | Eager |
| --- | --- | --- |
| Gemini `tools[].functionDeclarations` for Fleet | `call_mcp_tool`, requiring `ServerName`, `ToolName`, `Arguments`. No tool names or schemas. | `mcp_fleet_lookup`, `mcp_fleet_get_chart-2`, no wrapper. Descriptions prefixed with the MCP server and individual `parametersJsonSchema` objects. |
| Forcing the other call shape (`opposite`) | Unknown direct tool | Unknown wrapper |
| Wrong `n` type (`type`) | String reached the inert MCP handler | Rejected before hook, permission or dispatch |
| `stdio` session server | Wrapper works | Direct works |
| `global` only, private config with `inheritMcp: true`, `mcpServers: []` | Wrapper | Still wrapper |

Both still declared `list_resources`, `read_resource`, `manage_task`.
These are native **function declarations**, not new implementations in agy.
The direct schemas preserved the integer, nested required field, minimum,
enum and explicit `additionalProperties: true`. Omission became `false` at
the top level of `lookup`; nested `geometry` passed through unchanged.
agy added a required string `toolSummary` to both. Omitting it failed
validation. In `collision`, a tool already requiring its own integer
`toolSummary` worked nested under `Arguments` by default. Eager failed to
build the toolbox (duplicate `required` entries): a warning as an ACP
assistant chunk, `end_turn`, **zero main inferences**. Reserve that name
or keep incompatible schemas off this path. Optional `toolSummary` wasn't
tested. Don't generalize these two names to arbitrary aliases, lengths,
collisions or schema dialects.

## Execution, identity and authorization

`pair` made two successive calls in **one prompt**. In the eager sample
`gem-2` was `mcp_fleet_get_chart-2` with `color`, `geometry` and `toolSummary`.
The default hook instead saw `call_mcp_tool` with `ServerName: fleet`,
`ToolName: get_chart-2` and the two tool arguments under `Arguments`.

- `PreToolUse.toolCall`, ACP permission and tool updates, and the next Gemini
  history agreed on function name, call ID and raw arguments. The ACP kind
  was `other` direct vs `execute` wrapped. Without an ID on the proposal
  (`anonymous`), agy supplied a UUID shared by hook, updates and Gemini
  history. Neither ID is a Fleet execution ID.
- Both made real MCP `tools/call` requests for `get_chart-2` with just
  `color` and `geometry`. **agy removed `toolSummary` after the hook.**
  MCP had its own RPC ID (5 here), conversation and root IDs matching the
  hook and ACP session, an artifacts path and a progress token. No `gem-2`.
  The progress suffix resembled hook `stepIdx` (2 then 4), not a documented
  join key. Don't correlate identical concurrent calls by arguments or order.
- The HTTP peer generates a fresh UUID **at dispatch**. Its text appeared in
  ACP `rawOutput` and the next Gemini `functionResponse.response.output`
  under the original function name and ID. `isError: true` (`error`) gave
  a failed update and that marker in `response.error`. No result was supplied
  through ACP. The fake scripts proposals and answers, not those UUIDs.

| Test | Hook / ACP permission / MCP counts, per mode unless noted |
| --- | --- |
| `pair`, no rule, select `allow_once` | 2 / 2 / 2. At each question the hook had run and that call hadn't dispatched. |
| `permit`, hook returns `decision: allow`, no rule | 1 / 1 / 1. Still asked. |
| `reject`, select `reject_once` | 1 / 1 / 0. Failed update, `end_turn`, no follow-up inference. |
| `image`, exact `mcp(fleet/lookup)` allow | 1 / 0 / 1. Same rule works direct. |
| `deny`, exact deny, hook returns allow | 1 / 0 / 0. Deny-rule error back to model. |
| `block`, wildcard hook returns deny despite exact allow | 1 / 0 / 0. Guard error back to model. |
| `wrapperGuard`, same deny but matcher `call_mcp_tool` | Default 1 / 0 / 0. **Eager 0 / 0 / 1**. |
| `broken`, wildcard hook logs then exits 1, exact allow | **1 / 0 / 1**. Fails open. |

## Image tool output, not prompt input

`pair` returned text plus a valid 1px PNG on the second call. `image`
returned **only** MCP `{type: "image", mimeType: "image/png", data: …}`.
Both modes sent the exact base64 and MIME in the next Gemini request at
`contents[].parts[].functionResponse.parts[0].inlineData`. No user attachment,
file read by the client or follow-up user message was needed. At the same
time `response.output` and the ACP completion had a text offload notice
pointing at `file:///tmp/.../media_0.png`. ACP completion content was text,
not the PNG. Don't infer model visibility from that UI or expose private paths.

`image` then cold-loaded the same state twice, resupplying the server.
The prior function response including image bytes survived both times without
redispatch. ACP replay included the offload text. Omitting `_meta` on load
switched eager back to wrapper declarations; reapplying it restored direct
ones. `session/resume` wasn't tested. This tests outbound serialization to
fake `gemini-3.1-pro-preview` (hook model label `gemini-3.1-pro-low`),
not live acceptance, model understanding, size limits, retention after
compaction, or other model/account paths.

## Implications for Fleet

- Replace the wrapper instructions and JSON copy in the **prompt** with
  eager **session** MCP on new and load for compatible catalogs. Keep the
  restricted profile and the trusted catalog for listing, name mapping,
  permissions and validation. The default forced calls work only because the
  fake already knows what to ask for. Keep discovery guidance on lazy paths.
- `4d975c5` uses **print**, global MCP and a wildcard guard that only accepts
  the wrapper. This isn't a flag-only change to that adapter. For an ACP
  variant, replace the global registration rather than duplicate it (same-name
  servers untested). Wait for discovery before relying on direct declarations.
  Map exact approved direct names to catalog entries, reject others,
  check session/root/model, remove only the reserved top-level summary when
  comparing with MCP, and independently gate the MCP callback. Retain
  one-outstanding-call constraints and Fleet's own call IDs. A wrapper-only
  matcher can miss the call entirely; a wrapper-only allowlist inside a
  wildcard hook would reject it. The probe doesn't implement Fleet's held
  callback, `Yield` or recovery protocol.
- `fleet-plugin-agy` at `4d975c5` renders attachments as references in
  `src/request.rs` and sends text-only MCP results in `runtime/native.mjs`.
  Sending an image still needs authorized blob resolution, limits and a real
  MCP image block. This is distinct from the ACP **prompt** media experiment
  at `f08b972`.

## Reproduce and inspect

Follow the [launcher instructions](README.md#reproduce) through archive
verification and extraction. Run **only** via `run.sh`:

```bash
./run.sh "$d/antigravity" eager > "$d/eager.trace"
grep '^PASS' "$d/eager.trace"   # 31 cases
./run.sh "$d/antigravity" eager default/pair eager/pair eager/image
```

Same SHA-512-pinned Linux x64 executable, cleared environment, loopback-only
network namespace, tmpfs chroot, private disposable home and cwd per case,
updates and telemetry off, dummy key checked by fake Gemini. No credentials,
login or cloud inference. Empty ACP client capabilities, `--agent fleet`,
`tools: []`, no default components or customization inheritance, command
automation off and command/file/URL deny rules. HTTP unless noted. The
probe waits for `tools/list` plus 100 ms before prompting. This is test
instrumentation, not an ACP readiness signal: an immediate global-stdio
trial got unknown tool before listing. Only the pinned binary ran.

[eager.jsonl](eager.jsonl) is a selection from one run, `[case, channel,
value]`. `counts` covers all cases (hook records, permission decisions,
MCP calls, main requests excluding titles). `catalog` is the MCP list,
`proposal` the scripted SSE part, `http` the incoming MCP RPC, `mcp.result`
the outgoing ID/result. `initialize` extracts agent info and Antigravity
capabilities from the ACP reply. `endpoint`, `names`, `declarations` (MCP
only), `systemInstruction` and `history:N` (last call/response objects in
request N) are extracted from actual requests to the fake, not available
to the ACP client. Hook
fields are read back after exit, not in timeline order. See [eager.mjs](eager.mjs)
for assertions and rerun for full frames. IDs, paths and ordering may vary.
