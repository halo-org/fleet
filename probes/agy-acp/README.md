# Fleet as a client of stock agy 1.6.1

**Follow-up:** [Eager vs default ACP tools](EAGER.md) tests direct MCP
schemas, permissions and image results without a prompt catalog. The
original ACP cases below omit `eagerMcpServers`.

**Use ACP for the conversation. For Fleet tools, add one scoped HTTP MCP
endpoint if reachable, otherwise a trusted stdio server.** No MCP at all for
an observer UI. I couldn't get tools over the ACP pipe itself. The big saving
over #122 comes from letting agy run the whole task, not from changing the
wire format of a `Models` adapter.

This is a Node experiment, not a plugin. [client.mjs](client.mjs) drives only
stock CLI pipes. [probe.mjs](probe.mjs) scripts and checks the cases. The fake
Gemini and inert MCP service in [fixture.mjs](fixture.mjs) and the subprocesses
in [peer.mjs](peer.mjs) are test instruments. No provider traffic goes through
the client. One prompt, no client-driven model steps, result injection, or
native history edits. `acp/load` also sends a new prompt after each restart.

## Reproduce

Use a disposable Linux x64 VM with merged `/usr`, `/usr/lib64`, iproute2,
util-linux namespaces and setpriv, Bash, chroot and a standalone Node binary (tested with
26.10.0, no npm packages). From this directory use **only `run.sh`**. Supply
the pinned executable or fetch the prior probes' release first:

```bash
set -eu
d=$(mktemp -d)
trap 'rm -rf "$d"' EXIT
env -i PATH=/usr/bin:/bin curl -q -fsSL https://storage.googleapis.com/antigravity-public/antigravity-cli/1.6.1-5833254750781440/linux-x64/cli_linux_x64.tar.gz -o "$d/agy.tar.gz"
echo "30b9f46b8d3574f6b264ea4599d98ef026e32b46e0bcb1605221d8e2796968adf7ab5e5fafefde73719bca5fc3cc481fdc2716061d0463c76961533e3ebcf2c0  $d/agy.tar.gz" | sha512sum -c -
tar -xzf "$d/agy.tar.gz" -C "$d" antigravity
./run.sh "$d/antigravity" > "$d/trace"
grep '^PASS' "$d/trace"
# Or select cases. print/ask's headless denial on stderr is expected.
./run.sh "$d/antigravity" acp/tunnel acp/http acp/stdio acp/reject print/ask
```

The wrapper checks the executable SHA-512, clears the environment and creates
user, mount, PID and loopback-only network namespaces. Tmpfs chroot, empty
capability bounding set, no new privileges, read-only probe and system
binaries/libraries. The chroot hides host homes and `/proc`. Disposable HOME
and empty cwd per case except the two `/http` cases use the same immutable
empty tmpfs. Only `acp/load` reuses its own home. Updates off, ACP telemetry
disabled, no shared server, fake SSE on 127.0.0.1 checking the dummy key. HTTP
MCP uses a separate loopback port; local metadata discovery gets 404. No login,
live service, credentials or real effects. This is not a production sandbox.

`client`, `acp` and `print` trace the UI wire. `gemini` is the actual model
request; `proposal` is the scripted response part and `aux` (title) is
separate. `http` logs MCP live; `stdio.log` and
`hook.log` are read back after exit, not interleaved by time. `PASS` reports
first-request declarations and counts of permissions, MCP calls and loop
requests. The fake intentionally proposes calls even when not declared.
It tests handling, not whether a real model would discover or choose them.

## What can go over ACP?

`initialize` with protocol 1 and **empty client capabilities** reported
`mcpCapabilities: {http: true}`, load, resume, list, fork, close, additional
directories, image/audio/embedded context, and Antigravity extensions including
system prompt append and turn usage. Advertisement is not a test of all of
those. `session/new` returned the ID before any prompt, model/effort/mode
selectors and no custom agent selector. No client FS or terminal handlers.

| Case | What actually happened |
| --- | --- |
| `acp/tunnel` | Tried the [MCP-over-ACP draft](https://agentclientprotocol.com/rfds/mcp-over-acp.md) `mcpServers: [{type:"acp",name:"fleet",serverId:"fleet:1"}]` despite no `acp` capability. Setup succeeded. No `mcp/message`, no MCP declaration, forced `call_mcp_tool` returned unknown tool to Gemini. |
| `acp/stdio` | `session/new` with `{name,command,args,env:[{name,value}]}` launched the Node peer in cwd. Its environment included the supplied marker **and** agy's `GEMINI_API_KEY`. Discovery and `tools/call` worked without global MCP config or MCP inheritance. |
| `acp/http` | `{name,type:"http",url,headers:[{name,value}]}` reached the Node listener with the expected header, no stdio peer or hook. Two identical proposals in successive rounds required two approvals. The single prompt ended after both real MCP replies and a third inference. |
| `print/stdio`, `print/http` | Both worked via private `~/.gemini/config/mcp_config.json` with `inheritMcp: true` and an exact allow. **HTTP can remove the stdio relay even in print.** ACP removes the need for per-session server config files and static approval here. |
| `acp/load` | Fresh process, same home, `session/load` with no servers or append replayed completed output. Gemini retained the old function response, but only `manage_task` was declared and the appended catalog was gone. Supplying both again on a second cold load restored both and a new call worked. |

The MCP peer handles `initialize`, `tools/list` and `tools/call`, returning
method-not-found for `server/discover`. Both transports carried conversation
and root IDs in `_meta`, not the Gemini/ACP tool ID. Don't correlate by
argument equality, progress token, arrival order or MCP request number.

## Permissions are not tool implementations

`session/update` `tool_call` and `tool_call_update` are **notifications**.
They carry `toolCallId` (`gem-1` here), inputs, status and, for this successful
MCP tool, `rawOutput`. The only reverse ACP request seen was
`session/request_permission`. Its pending `toolCall` exposed the ID and raw
server, tool and arguments. Select an offered option, not an execution result.
The probe checks dispatch counts at the decision and checks real
`functionResponse` values in the next inference.

| Policy | Permission RPCs / MCP dispatches | Outcome here |
| --- | --- | --- |
| ACP no rule, select `allow_once` | 1 / 1 per call | `RESULT_MARK` from the peer, then native follow-up |
| `acp/reject`, select `reject_once` | 1 / 0 | Failed update, `end_turn` without assistant answer or second inference |
| `acp/allow`, `print/stdio` | 0 / 1 | Exact `mcp(fleet/lookup)` allow bypassed the question |
| `acp/deny`, `print/deny` | 0 / 0 | Explicit deny-rule error to Gemini, then answer |
| `print/ask` | 0 / 0 | No way to ask here. Exit 0, `SUCCESS`, empty answer, `denied_actions`, no follow-up |

Neither completion signal proves success. On rejection even an `in_progress`
update sometimes followed the denial before `failed`, with zero dispatches.
ACP also gave cumulative turn usage
and streaming updates. With synthetic 10 input (2 cached) + 3 output + 4
thought per step, ACP reported 17 total per step; print reported 15 plus 2
cache reads. Print `step_update` includes tool parameters/output and step
index. Neither UI stream offered a way to fill in a missing result.

## How restricted is restricted?

- Both use `--agent fleet` and the actual profile in `setup`: empty tools,
  no default components, customization inheritance or subagent eligibility,
  command automation off, settings denying shell, file and URL operations.
  ACP also sets `--include-default-customizations=false`. `ROLE_MARK` reached
  Gemini. Print `init.tools` still listed `run_command`; both `native` cases
  actually rejected the forced command as unknown.
- **Not tool-free.** No server: `manage_task` alone. `acp/task` successfully
  listed background tasks without a permission question. With session MCP:
  also `call_mcp_tool`, `list_resources`, `read_resource`. Without inheritance,
  a global server still **started and listed** on both interfaces, but only
  resource helpers and task management were declared. `acp/mixed` added a
  session server; a forced call through the now-present wrapper to the ambient
  global tool failed as not enabled. Resource helpers were declared but not
  exercised. Keep HOME clean anyway.
- With default components excluded, the generic wrapper instructed the model
  to read a schema file but the lookup name/schema weren't in the system
  prompt. `acp/components` restored the lazy name listing, not the schema.
  `acp/http` uses `session/new` `_meta.antigravity.systemPrompt.append` for
  explicit tool instructions and schema. This **adds to** a static profile,
  not a demonstrated replacement for tool restrictions or `--agent`.
- `acp/config` changed the actual Gemini endpoint via `session/set_config_option`
  (`model` → `gemini-3.8-flash`) and `session/set_mode` (`plan`) added `/plan`
  and planning instructions. `acp/slash` expanded explicit `/plan` even here.
  Only `print/slash` used `--disable-slash-commands` and sent it literally.
  I didn't see that flag in `acp --help` or try passing it to ACP. Treat ACP
  prompt text as native user input, not an inert transcript transport.
- On both paths a command `PreToolUse` deny stopped MCP before dispatch and
  `PreInvocation` number 1 injected `STEER_MARK` as user text after the tool
  response. ACP echoed a user chunk. `acp/block-task` also stopped `manage_task`;
  `acp/broken` exited the same guard nonzero and the task tool ran. Hooks can
  fail open. No hook needed for normal tools or interactive MCP approval.

## Boundary I'd keep

1. Provision an isolated agy owner, private writable native state, fixed
   profile/settings and a trusted cwd. Both `/http` cases worked with a
   **read-only empty cwd**. The UI needs neither agent workspace access nor a
   generic script staging or process grant if that owner is preprovisioned.
   It needs a session channel. **Raw ACP is powerful:** a client choosing a
   command, URL, headers, cwd, session ID or prompt extensions is trusted.
   Pin these at the owner; don't forward arbitrary browser RPC. Stdio launch
   precedes approval. Isolate secrets and network; scope and authenticate the
   tool endpoint independently. A marker header is not authentication.
2. For native tasks drop #122 (`74415e8`)'s `Models`/Yield bridge, segment
   tokens, held-call handoff across generations, bootstrap/worker/relay stack
   and per-generation reconnects. Keep a live owner, native session ID,
   submission/completion log, cancellation, quotas, fencing and cleanup.
   **This gives up Fleet scheduler ownership** of calls/results, retry,
   detach/async and turn semantics. An MCP-facing adapter still has to
   authorize and execute real Fleet tools if wanted. ACP alone doesn't expose
   them or commit Fleet events. This fixture doesn't run Fleet.
3. Queue locally. For best-effort steering see `fbd096a`: overlapping prompts
   can settle the older RPC early and reorder. For ordered boundary injection
   keep the hook and inbox (`359cd91`); this test injects a fixed string, not
   a delivery guarantee. After owner loss reload and reconcile effects; don't
   resend blindly (`6eae73d` found canceled native results even after effects).
   No crash, real account, billing, remote transport, parallel ownership or
   other CLI version claims from this run.
