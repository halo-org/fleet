# Delegate one Fleet tool call to agy

**Let agy finish the job.** One already committed, synchronous `delegate({task})` call starts one stock CLI print job. agy owns prompting, inference, MCP calls and follow-ups. The parent gets one text `ToolOutput` from `response` after `SUCCESS`, clean exit and MCP EOF. The bridge never handles model traffic. `gemini.py` is a test upstream, not part of the adapter.

```text
Fleet drive: Check gasket availability for the east depot.
  agy → Gemini #1 → fleet/find_part(query=gasket)
    agy/1 → ToolKey::Toolkit(parts, find) → SKU-842
  agy → Gemini #2 with gem-1 functionResponse → fleet/stock(query=SKU-842)
    agy/2 → ToolKey::Tool(stock), role config depot=east → 17 available
  agy → Gemini #3 with both functionResponses → East depot has 17 gaskets.
Fleet appends ToolResult(drive, "East depot has 17 gaskets.")
```

`chain` checks this trace. `lookup` starts with the SKU and takes exactly two model requests. The probe uses a synthetic, non-secret `--print=<task>` argument, including a leading dash in `lookup`. The fake derives the next arguments and answer from actual native function responses. No synthetic ACK, pause, session editing or structured proposal. `src/main.rs` manually drives preparation, retry, interrupt and append, **not** the full scheduler. `src/fixture.rs` seeds a real in-memory Fleet store and supplies recording `Tools`. The bridge uses the actual [PluginToolAccess](../../fleet/src/plugin_tool_access.rs) via [kit](../../fleet-kit/src/tool_access.rs), not a WASM component. agy launches `relay.py` on stdio; a private Unix socket carries MCP to the in-process Rust server. No Fleet credentials or ambient API for the child.

## Run offline

Linux x64 disposable VM, Rust toolchain for this repo, Bash, `/usr/bin/python3`, iproute2 and util-linux with user, network, mount and PID namespaces. From this directory:

```sh
set -eu
d=$(mktemp -d)
trap 'rm -rf "$d"' EXIT
curl -fsSL https://storage.googleapis.com/antigravity-public/antigravity-cli/1.6.1-5833254750781440/linux-x64/cli_linux_x64.tar.gz -o "$d/agy.tar.gz"
echo "30b9f46b8d3574f6b264ea4599d98ef026e32b46e0bcb1605221d8e2796968adf7ab5e5fafefde73719bca5fc3cc481fdc2716061d0463c76961533e3ebcf2c0  $d/agy.tar.gz" | sha512sum -c -
tar -xzf "$d/agy.tar.gz" -C "$d" antigravity
./run.sh "$d/antigravity"  # optionally append case names, e.g. lookup chain retry
```

Only downloads and Cargo setup need networking. `run.sh` verifies the binary from `scratch/agy-native-loop`'s pinned archive and starts each case in its own namespace with only loopback. Fresh temporary HOME and empty cwd per attempt, cleared env, updater off, no shared server, dummy key checked at the fake endpoint. Use only the launcher. Masking home directories is not full filesystem or process isolation. No live inference, login, subscription, billing, policy or model-quality test.

## What mattered on 1.6.1

- **Discovery:** `no-guide` checks that with `excludeDefaultComponents: true` and `tools: []`, the request had generic `call_mcp_tool` but no `find_part`, even though MCP listed it. Don't assume lazy schema files are readable. Put the curated names, server and argument shape in the custom agent. The CLI also advertised resource helpers and `manage_task`. Tool configuration isn't containment.
- **Authority:** [tool-access.list](../../fleet-wasm/wit/tool-access.wit) includes hidden tools. Allow only reviewed, visible, synchronous lookups by exact role key **and** listed provider name. No delegation recursion, shells, scripts, general file/blob reads, writes, messaging, task control or open-ended MCP proxy. Keep `enabledTools` and exact `mcp(fleet/…)` permissions narrow. `deny` forces a denied request: agy reports a permission error to Gemini, zero executions. `invalid` supplies an extra key: the bridge rejects it before dispatch. Missing or malformed arguments are also MCP errors; an unknown tool aborts the attempt. Re-list before calling; that's not atomic with role edits and doesn't pin config or implementation. Restrict the role itself. Treat all text as untrusted data, including tool output sent to the provider.
- **Failure:** `tool-error` stores `is_error` and returns MCP `isError`; Gemini sees `functionResponse.response.error` and agy can still finish successfully. A provider/store error instead aborts the attempt with its Fleet error, never a fabricated tool result. `retry` repeats the same prepared driving call in a fresh CLI. The first lookup replays from its receipt; the failed second lookup executes again with the same nested ID and `is_retry=true`. `conflict` changes that second input and Fleet refuses it. No final append on conflict or limit. Bridge failures aren't assigned Fleet recovery policy here. Repeating an over-limit sequence will fail again. An unsupported output is already receipted before conversion fails, so an identical replay will keep failing until the bridge changes.
- **Keys:** `agy/1`, `agy/2` count dispatches within the driving call, not Gemini IDs, JSON-RPC IDs or argument hashes. Invalid requests consume request budget but not keys. `corrected` drops a rejected request on retry and verifies the valid call keeps its ID. `limit` proves identical calls get distinct IDs and the third is stopped. This only covers matching prefixes. A fresh agent can reorder, skip or add work; a new position can repeat an effect and a shorter replay can abandon unfinished work. No exactly-once spend or effects. Don't enable mutations on this basis. Receipts share the outer budget and disappear on resolution. No checkpoint/forget or native resume here.
- **Interrupt:** `interrupt` drops execution while a nested lookup is blocked, marks `drive` interrupted, calls host-side `ToolAccess::interrupt` and verifies the same nested ID is interrupted before storing the outer error result. No second inference. This mirrors [WASM host order](../../fleet-wasm/src/wasm_tools.rs), not a guest interrupt import. Drop kills the direct child; namespace exit cleans remaining descendants. No rollback, per-RPC cancellation or proof of remote cleanup. Removed tools may no longer be available for cleanup.
- **Bounds:** one connection, serial calls, two requests to tools per attempt, 12 seconds per attempt, 30 seconds per case, 64 KiB each for aggregate inbound MCP, CLI stdout and receipt budget, one text block up to 4 KiB per nested reply. No attachments, structured output, arbitrary schemas, stderr budget, token cap or guarantee on internal inference count. Nested calls ignore `is_async`, wait through detach and cannot suspend. Avoid those tools rather than promising Fleet background semantics.

## Why not `Models`?

[Models::generate](../../fleet-core/src/ports.rs) ends in one response whose calls Fleet commits **before** execution. There is no driving tool scope there. `scratch/agy-native-loop` found callbacks could hide the rest of a batch until answered. Unlike the peer Claude gate and cooperative turn-driver experiments, this needs neither a batch boundary nor a continuation. Only the outer call participates in Fleet history, queue/steer, interruption and model switching. No inner event replay, per-step approval, usage accounting or compaction by Fleet. A different parent model sees the outer result, not agy's session.

For a plugin, keep dispatch inside [tools.execute](../../fleet-wasm/wit/tools.wit) with `tool_access: true`. Pin a trusted launcher via [process.spawn-group](../../fleet-wasm/wit/process.wit) with exact command, args and cwd, no inherited env. Send task and scoped MCP traffic over its pipes, not arbitrary argv or a shared listener. The launcher would own the isolated CLI and stdio relay. This is a proposed packaging path, not implemented here. No core, WIT or product changes.
