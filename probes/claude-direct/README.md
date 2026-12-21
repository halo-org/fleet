# Claude Code steps without the Agent SDK

**The JS SDK isn't necessary for this two-step exchange.** Claude Code still runs its own loop, invokes tools and saves a transcript. This is a scratch transport probe, not a Fleet plugin or a new way to authenticate.

## Reproduce

From this directory on Linux x64 glibc with Python 3.10+, iproute2 and unshare on `/usr/bin:/bin`, user/network namespaces enabled and no managed Claude Code configuration. This isolates networking and the environment, not the host filesystem.

```sh
d=$(mktemp -d)
npm install --prefix "$d" --ignore-scripts --no-audit --no-fund @anthropic-ai/claude-code@2.1.353
cli="$d/node_modules/@anthropic-ai/claude-code-linux-x64/claude"
sha256sum "$cli"              # compare with the tested build below
./run.sh "$cli"               # two processes, two Messages requests
./run.sh "$cli" --controls    # also fork three bad continuations
rm -rf "$d"
```

Only dependency download needs network access. Use `run.sh`: `env -i`, disposable HOME/cwd, `unshare -rn`, bring up only loopback, then pass the CLI an explicit environment with a dummy key and loopback base URL. The only HTTP server is the synthetic Messages SSE fixture. No live inference, account, login, auth hooks, credential forwarding, header overrides, SDK identity settings or transcript surgery. The unmodified CLI itself reported `cc_entrypoint=sdk-cli` on the wire. `--bare` skips OAuth/keychain reads per this build's help. This tests neither subscription access nor permission to use any particular credentials or distribute the binary.

## Observed on 2.1.353

1. `-p` with stream-json in and out, no built-in tools and only the local stdio MCP server. The probe passes a per-step manifest of aliases, descriptions and JSON schemas. The fixture sees exactly `mcp__fleet__digest` and `mcp__fleet__sum`. Its first SSE reply proposes both. Each gets a distinct assistant event UUID. The stub returns `PROPOSAL ONLY` twice. **`--max-turns 1` stops after tool execution**, exit **1**, `error_max_turns`, `stop_reason=tool_use`, `num_turns=2` despite one request. Not a general pre-request gate. Don't run real effects in MCP or accept arbitrary nonzero exits.
2. After exit, the host checks the complete proposals and receipts and actually computes SHA-256 of `Fleet` and `20 + 22` locally. A new process uses `--resume SESSION --fork-session --resume-session-at LAST_ASSISTANT_UUID`, with both `tool_result` blocks in one stdin user message. The wire assertion checks original prompt, both assistant uses and both matching results by ID and content (ignoring cache controls). No placeholders, extra messages or further MCP calls. The current tool list is now just `mcp__fleet__upper`. The fake answers `DONE`; exit **0**, `success`, `end_turn`.

The three controls **also** exited successfully. Forking at the session tip kept both placeholders instead of the real results. Cutting at the first proposal silently dropped the second call and result. Omitting one result at the correct cursor produced a synthetic missing-result error. Validate the batch before resuming. The shortcut assumes adjacent complete results, preserved local state and a known safe cut. It doesn't solve detached results, competing writers, lost disks, retries, compaction or portable history. Fleet scheduling and persistence aren't exercised.

## Compared with `explore/provider-step` at `7473f54`

| Path | Installed npm packages on Linux x64 | Runtime |
| --- | ---: | --- |
| Direct | 2 via the install above, or just the native executable if already installed | Claude Code + Python stdlib for this host/stub; zero third-party Python packages, no Node at runtime |
| Agent SDK 0.3.353 | 105 with `npm ci` (112 non-root lock entries); 2 with `--omit=peer` | Node + SDK + bundled Claude Code, no separate MCP child |

Counts are installed packages, not modules loaded. With Node 26.10.0 / npm 11.19.1 I reran the branch's `probes/step/probe.py` under the same network and environment isolation, first unchanged, then adding only `--omit=peer` to its offline `npm ci`. Both passed four requests and three structured results. Omitting declared peers worked for that exact JS entry point, not necessarily other SDK uses. The two distributions' native executables had identical SHA-256 `6c8bbf41f69362e84ab62bfc261cd6d191de8c8c004fe4c4a93774e4c08df399`.

The SDK gives typed options, in-process MCP and an explicit `PostToolBatch` stop. Direct execution trades that for a small stdio child, stream parsing and special handling of a limit error. Both rely on version-sensitive fork behavior. This binary accepts `--max-turns` and `--resume-session-at` but lists neither in `--help`; the SDK exposes `maxTurns` and `resumeSessionAt`. Pin and retest before relying on it. Neither path proves the service would accept or interpret the replay like the fixture.
