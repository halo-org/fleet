# Dynamic Fleet schemas through Claude Code

From `probes/step` on Linux x64 with Node 26, Rust 1.98, iproute2 and user namespaces:

```sh
npm ci --ignore-scripts --no-audit --no-fund
rustup target add wasm32-unknown-unknown
bash schemas.sh
```

The Rust example lists eight real tools from the tools, agents and tasks components with `WasmRegistry::tool_list` and no capabilities. The script runs the SDK and its unmodified bundled CLI inside a fresh user/network namespace with only loopback, cleared environment, temporary home and working directory, dummy key and a fake streaming Messages endpoint. Only the catalog is real on the Fleet side. The role aliases and model proposals are fixtures. MCP returns inert receipts, never calls Fleet execution.

**Use `McpServer.server`**. This gives the low-level MCP `Server` handlers while passing a real `McpServer` instance to the Agent SDK. Register the tools capability and handle `tools/list` and `tools/call` directly. No JSON Schema to Zod conversion. On SDK 0.3.353 and MCP SDK 1.32.3 the wire descriptions and parsed input schemas matched exactly, including nested edits, closed objects, integer bounds, arrays and enums. This does not validate arguments or establish live API acceptance.

**Keep an explicit alias map per catalog.** The CLI added `mcp__fleet__` to Messages and SDK assistant calls and stripped it for MCP calls. Four unsafe raw controls produced only one wire entry: `raw.name` and `raw:name` collapsed to `raw_name`, and neither 121-character name appeared. Budget 64 characters including the prefix here; hash the complete structured key, not the sanitized stem. Reject residual duplicates. The probe checks six collision-prone aliases, including a standalone `file__edit` and toolkit `file`’s `edit`, through assistant blocks, MCP arguments and IDs, async mapping and the next HTTP request.

**Prefer `tools: []` for Fleet-only steps.** With 256 extra aliases (270 total), all schemas appeared even with `ENABLE_TOOL_SEARCH=true` (~183 KB initial request). Allowing `ToolSearch` with that flag instead sent names in a reminder, search and a placeholder, no Fleet schemas (~16 KB). An actual `select:` search loaded one exact schema with `defer_loading` and a tool reference before the selected call. Marking every entry `_meta["anthropic/alwaysLoad"] = true` restored all 270 inline. Search adds a CLI-local tool round trip that a Fleet proposal boundary must distinguish. These are pinned CLI observations, not service limits, token costs or session refresh guarantees.

# Does a provider environment require a public service?

No, for this experiment. These are **offline transport probes**, not a working Fleet plugin. `probe.py` invokes the current Sprites plugin's actual buffered Bash command wrapper locally in a temporary home. It simulates the provider's open/write with an empty directory and three copied files, not a cloud account, isolation boundary, new Fleet API or permission grant.

## Reproduce

Linux x64, Python 3.14, npm 11, Node 26 on PATH with npm next to the Node binary, bash, iproute2, coreutils, user namespaces. From here:

```sh
# Populate npm's default ~/.npm cache before the offline install.
npm ci --ignore-scripts --no-audit --no-fund
unshare -rn sh -ec 'ip link set lo up; python3 probe.py'
# Optional. Use unmodified agy 1.6.1 for the second path.
unshare -rn sh -ec 'ip link set lo up; python3 login.py test "$1" "$2"' sh \
  "$PWD/node_modules/@anthropic-ai/claude-agent-sdk-linux-x64/claude" /absolute/path/to/agy
```

**Generation.** The first command installs the pinned SDK/CLI into the empty home from the prepared package cache. Subsequent commands run a fresh Node process and an unmodified Claude Code subprocess with an isolated home, dummy key, loopback fake inference and in-process MCP. No active helper needs to survive a command. The only localhost HTTP listener is the test double for Anthropic. There is no listener in the adapter.

The first response proposes two tools. The second receives both committed results and proposes one more. The third receives its result and a steering message. The fourth sees a follow-up after an ordinary answer. All four calls check the actual Messages input. PostToolBatch stops the CLI after private proposal receipts. `forkSession` at the last assistant block on the next invocation removes those receipts and lets the original batch see structured tool results instead. No tool actually executes. Disposable process restart here tests a preserved disk, not loss of that disk. This is a version-specific optimization, not a guaranteed transcript-import contract. Forking repeatedly copies history and needs cleanup. For long conversations prefer warm sessions or a verified checkpoint plus portable suffix.

**Sign-in.** A long-running buffered command owns an unmodified CLI with open stdin, polls for its paste prompt and accepts another short command over a private local Unix socket. Tested with Claude Code 2.1.353 and agy 1.6.1: both reached a browser link and paste prompt without a PTY. Only the host part is observed by the test, then the commands are cancelled. A synthetic third program demonstrates a later reply to the original process. No credentials, real codes, authorization requests, new accounts, keyring state or billing. A production design needs a private, short-lived login channel, no logging of sign-in material, explicit cancellation, bounded attempts and authentication status verification. The fixed socket and arbitrary command parameters in this local test are not production interfaces.

**Limitations.** No real Sprites VM, wake or proxy, token persistence, real subscription or CLI behavior after login. The buffered wrapper cannot deliver live previews by itself. The process-per-call path adds startup cost. The fixture uses npm's populated cache, so timings are not representative of a cold VM. No claim that any generic provider grants private isolation or that role-selected workspaces are safe places to run these commands.
