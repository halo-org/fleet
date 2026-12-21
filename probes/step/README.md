# Does a provider environment require a public service?

No, for this experiment. These are **offline transport probes**, not a working Fleet plugin. `probe.py` invokes the current Sprites plugin's actual buffered Bash command wrapper locally in a temporary home. It simulates the provider's open/write with an empty directory and three copied files, not a cloud account, isolation boundary, new Fleet API or permission grant.

## Private model bootstrap (scratch)

From `probes/step`, Linux x64 glibc, Node 26 + npm 11, Python 3.14, Bash, GNU coreutils, `flock`, `ip`, unprivileged user, network and PID namespaces:

```sh
cache=$(mktemp -d)
env -i HOME="$cache" PATH="$(dirname "$(node -p process.execPath)"):/usr/bin:/bin" \
  npm ci --ignore-scripts --no-audit --no-fund
./run.sh "$cache/.npm"
```

Only dependency preparation uses the network. [run.sh](run.sh) clears the environment and runs [check.py](check.py) in `unshare -rn --pid --fork` with only loopback. Exiting the PID namespace kills remaining descendants, including on test timeout. Every spawn gets a fresh empty temporary HOME. One test server serves lockfile tarballs from the prepared npm cache and fake Messages SSE. The workspace starts without packages or a cache. No auth flow, service to deploy, live model or cloud access.

**One API, separate grants.** The host would open a private environment per configured provider/account, not per tool, model name or release. [bootstrap.py](bootstrap.py) gets only that bound `read/write/spawn` shape, not a selector. The local fixture uses atomic file replacement and finite subprocesses (stdin, captured streams and checked exit), not WIT or a real VM. The three source files stand in for plugin bytes. Agent ID comes from model context, never the prompt.

* **Install.** Hash the installer and source checksums. On a missing ready file upload identical bytes, then take a per-version `flock` inside the workspace, recheck, discard stale staging, verify inputs, `npm ci` without scripts, check the native executable and SDK import, then publish the directory by same-filesystem rename. No mutable `current`, no lock during inference. Two synchronized misses fetched the Linux binary once. SIGKILL after staging v2's ready file but before rename left v1 usable. A new open rebuilt v2 and resumed v1 history with a changed adapter prompt (same pinned SDK 0.3.353).
* **Session.** One fresh process per generation. Warm path: read marker, spawn, write a fresh opaque checkpoint; resume adds one read. Each agent has its own cwd, `CLAUDE_CONFIG_DIR` and token → session/cursor records. No implicit latest session. Two agents got separate proposals and resumed with committed results; checked the request bodies and on-disk JSONL for cross-talk. Foreign and traversal tokens failed before inference. Both versions used the same synthetic account file outside either tree. This proves retention of a dummy key, **not** CLI login persistence. Native credential storage, refresh races and whether auth can be separated from CLI config are untested. Don't share or clone an entire signed-in profile to solve this.
* **Tools.** Disable built-ins, settings sources and ambient MCP servers; grant only the in-process proposal stub. Stray `CLAUDE.md` instructions stayed off the wire. A planted `.mcp.json` and a fabricated `Bash` call created no file. Rejecting an unexpected tool in SDK output is too late to prevent execution. Without `maxTurns: 1` a repeatedly fabricated call caused multiple fake requests despite that rejection. With the cap, one.
* **Negative control.** The ordinary tool couldn't see `.fleet/account/dummy` by default but **could** reach `../private/.fleet/account/dummy`. Directories prevent mix-ups, not same-UID access. Require real backend isolation and never give the model's binding to an agent tool.

Trusted disk, lock and rename semantics assumed. The marker isn't an integrity scan or power-loss guarantee. No garbage collection, same-agent writer fencing, automatic inference retries, crash recovery after a lost reply, or general transcript reconstruction. The CLI includes environment details such as cwd in model input. Don't put secrets in paths.

## Original transport probes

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
