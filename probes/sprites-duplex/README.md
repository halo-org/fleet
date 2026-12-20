# A model runner on a named Sprite

Keep the runner separate from the role's workspace. For the first integration I'd use a
**private, supervised service** on an explicitly provisioned Sprite. A model plugin can
POST input and read a separate event stream (or bounded long polls) using ordinary
WASI HTTP. No public shell, Fleet core change or dependency on streaming uploads.
If Fleet must own provisioning or reuse the Sprites connection across model plugins,
add a **runner capability** to the Sprites provider, not to `Workspaces`.

## Offline experiment

From the repo root on Linux with Python 3.11+, Bash, coreutils, util-linux, iproute2
and unprivileged user namespaces:

```sh
env -i PATH=/usr/bin:/bin unshare -rn sh -ec '
  ip link set lo up
  timeout 45 python3 -I -S -u -Werror probes/sprites-duplex/probe.py
'
```

Runs on loopback with no credentials or downloaded dependencies. The Python client
uses `/v1/sprites/runner/exec` with the example beta header and `timeout_ms=15000`.
The fake does **not** implement version-specific behavior or enforce Sprite limits.
It models two possible transports, not the behavior of either version.

- **Direct:** a chunked HTTP/1.1 POST to a cooperative server streams a Bash child's
  output while it is still reading stdin. Each prompt yields progress and a tool
  challenge. The client waits for the challenge and echoes its token in the result.
  Two turns, one PID, six output lines before request EOF, then exit 0.
- **Control:** bypass HTTP. Run the checked-in Bash `SCRIPT` from
  `fleet-plugin-sprites/src/exec.rs` with the same child and hold stdin open.
  Verify the challenge is in the spool file but not on the wrapper's stdout.
  Close stdin; the harness exits 17 and only then does the wrapper return the challenge.
- **Split:** independently start the child with two private FIFOs. The fake buffers
  both directions of every POST. Start a one-line read exec, then use another exec
  to write stdin. Each short helper runs through that same `SCRIPT`. Same two turns
  and PID check, then explicit stop. Costs six reads, four writes and one stop.
  This works without inbound service access or streaming through the HTTP gateway.

This is a transport probe, not an SDK or Fleet integration. Python constructs the
requests and checks a small subset of the multiplexed response. The fixture launches
the resident process locally, not via Sprite lifecycle APIs. One reader, small text
lines, no stderr pressure or network failures. FIFOs lose data on disconnect and
cannot fence competing clients. Use a bounded, sequenced supervisor protocol rather
than literal FIFOs in production.

## What can be reused

- `fleet-plugin-sprites/src/{config,authentication,sprites}.rs`: reuse name checks,
  per-provider credential lookup/rejection, beta header, create-if-needed and finite
  setup/helper exec. Factor out the Sprite client from workspace errors and policy if
  a second implementation needs it. Don't invent a workspace ID or call workspace
  open/release: those own markers, repos, env and cleanup. Bind a trusted runner
  profile to a named Sprite, pinned command and setup. Isolate sessions and model
  credentials from agent commands; don't send the Sprites management key to the child.
- Both plugin paths POST repeated `cmd` and `stdin=true`. `send_with` joins the whole
  upload with `client::send` **before** consuming the response. `send_exec` collects
  it. The wrapper spools stdout/stderr and emits keepalives, then bounded base64
  output. A live path must bypass all three barriers. Do not apply the wrapper's
  byte-marker parser to arbitrary binary stdio. Do not replay a possibly started
  process or a consumed body on auth failure.
- **Sprites 1:** no plugin-imposed beta cap; that says nothing about indefinite
  sessions, early response bytes or reattachment. **Sprites 2:** same path with the
  beta header, not `/v2`. The plugin documents 10 MiB input, 32 concurrent execs
  per Sprite and a 600 s ceiling (590 s for the wrapped command plus 10 s to report).
  See `fleet-plugin-sprites/README.md` and commit `197292c` for the 30 s default.
  A long-lived beta runner can't depend on a single such exec. Background work
  doesn't keep the VM awake. Budget for sleep/restart and per-poll slot usage.
- `fleet-plugin-sprites/wit/deps/http.wit` exposes request and response byte streams,
  request transmission completion, response trailers and timeouts. For a complete
  request followed by incremental reads, see `fleet-plugin-openai/src/wasi_http.rs`.
  `fleet-wasm/src/wasm_http.rs` checks configured HTTP(S) origins then delegates to
  Wasmtime's default hooks. `wasm.rs` links WASI HTTP 0.3, not raw sockets. No WebSocket
  or upgraded stream handle is exposed. If interactive exec requires WebSocket, an HTTP grant
  alone won't do it. A trusted, exact-allowlisted local bridge via `process.spawn-group`
  is possible but runs outside WASI, needs deployment, and killing it isn't remote kill.

## Where the boundary goes

| Choice | Tradeoff |
| --- | --- |
| User-managed service | Smallest Fleet change. Grant the model provider only the exact service origin and its own scoped credential. Operator owns install, private routing, auth, supervision and upgrades. Prefer this when already available. |
| Separate runner provider | Best for Fleet-managed reuse. A new model-side grant maps approved profiles to provider exports. Sprites owns VM setup, transport and cleanup; models own CLI semantics. Requires host routing, WIT and capability checks. Start inside one plugin if no cross-plugin reuse yet. |
| Extend workspaces | Wrong lifetime and authority. `fleet-wasm/wit/workspaces.wit` runs commands to completion. `workspace-access` follows the acting agent and is bound in `wasm_tools.rs`, not `wasm_models.rs`. Adding streams alone wouldn't fix selection, release or credential isolation. |

`WasmModels::generate` uses a fresh instance. A provider-private `workers` instance
can own the session between calls, keyed by agent and compatible model/profile,
not shared by separate providers. Budget for 64 workers and 64 connections per
provider and no durability across shutdown. `process` and `workers` WIT give useful
shapes, not a remote provider route. Keep the runner surface small: start/attach to
an approved profile, bounded stdin/stdout/stderr, half-close, wait, explicit stop.
Fence stale owners by incarnation. Use operation IDs and acknowledgements, idle
expiry and remote cleanup: loss of a worker, request or connection proves neither
termination nor rollback. Reject unavailable continuation state with the existing
model errors and reconstruct from Fleet history. Transport alone doesn't establish
Claude Code or agy tool boundaries, cancellation semantics or safe replay.

**Still to verify:** replay the early-output test in a real Wasmtime component
against loopback, driving the request writer and response reader independently.
Then separately confirm each API's interactive transport, buffering, framing,
limits, idle behavior, auth, disconnect and stop semantics before relying on direct
exec. No live API or SDK was consulted or invoked for this probe.
