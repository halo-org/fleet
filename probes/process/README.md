# One process protocol over Sprites WebSocket exec

**Use WebSocket if the child must get a reply before it exits.** It removes real uncertainty about duplex HTTP, not the cost of crossing providers. Share a non-TTY process protocol, not a workspace grant. Keep the existing one-shot `exec` contract for callers. Do not replace Bash cancellation with closing a socket.

Scratch experiment on `3bf1e09`, compared with [explore/provider-process](https://github.com/halo-org/fleet/tree/ce7fab597a0c7de14037bf6cf50d2b0d8fecc57d/probes/process). No production linker, capabilities, core, kit, scheduling or retry changes. No live API, account, login, inference, provider provisioning or paid calls.

## Reproduce

Linux, default target directory, Rust 1.98.1, Bash, Python 3, `ip` and user/network namespaces. Build dependencies first. The last command runs with only loopback; omit `unshare` and `ip` for a non-isolated run.

```sh
rustup target add wasm32-unknown-unknown
export CARGO_PROFILE_DEV_DEBUG=0
cargo build --locked --release --target wasm32-unknown-unknown \
  -p fleet-plugin-sprites -p probe-model --features fleet-plugin-sprites/probe
cargo test --locked -p fleet-wasm --lib --no-run
unshare -rn sh -ec 'ip link set lo up; cargo test --locked --offline -p fleet-wasm --lib websocket -- --include-ignored --nocapture'
```

The feature build overwrites `fleet_plugin_sprites.wasm`. **Don't install it.** Rebuild without `probe` before normal use. The local server checks the exact requests but only launches fixed test commands, with a cleared environment plus `PATH=/usr/bin:/bin`. It is a scripted fixture, not a gateway to deploy.

## What ran

```text
WasmModels::generate → model.wasm → remote.run(command, stream<input>)
  → host task + separate Store → Sprites.wasm backend.run(target, command, stream<input>)
  → websocket.{connect,send,receive} → tokio-tungstenite → ws://127.0.0.1:<port>
  → local fixture → actual Bash or Python child with pipes
```

* [WIT](wit/probe.wit) and [test linker](host.rs): the model gets an already-bound process import. It gets no Sprites token, socket, workspace selector or host process grant. The binding is powerful: it permits arbitrary commands in the target; the fixture's command checks are **not** runtime policy. Only the Sprites Store gets the [transport](transport.rs). It receives a separate origin grant, default none. Reuse `WasmOrigin` matching (`wss` → `https`; test-only `ws` on 127.0.0.1 → `http`), not the HTTP grant itself. Only Authorization and the API version request header are allowed, no duplicate, Host/Origin, upgrade or framing overrides. No redirect or retry. One selectable response header for capability negotiation. These are test settings, not a config schema or UI.
* [Sprites guest](sprites.rs): extra export on the real plugin reuses workspace name parsing, query encoding and `credentials.get("sprites")`. It sends the fake bearer `offline` to the approved origin. Sprites owns every exec byte and control. The host owns upgrade, masking, message boundaries and ping/pong during reads. Split halves allow a pending receive during send. One operation per direction, 1 MiB message and incoming frame caps, 2 MiB write buffer limit, three-second handshake deadline. No proactive heartbeat, graceful close handshake, aggregate quotas or bounds on guest allocations before lifting. WSS with rustls/WebPKI compiles; the fixture **does not test TLS**.
* [Model guest](model/src/lib.rs): adapts both fixed input (just EOF for Bash) and interactive replies to one API. This is a test driver using `models.generate`, not actual `tools.bash` or a real CLI auth flow. One bounded channel per direction bridges Store-local Wasmtime streams (`mpsc::channel(0)` with one reserved item per sender). One ordered stream of stdout/stderr chunks and terminal exit or error, not two independently blocked pipe readers. A slow reader can still stall the process. Bounds are on items, not total bytes. Both directions need concurrent draining for large simultaneous transfers; this caller is lockstep.
* Input is **data, EOF, kill**, not `stream<u8>` where closure means success. Keep the writer until exit, even after EOF. Loss of either caller stream, including dropping the whole model Store, ends input to the independently driven backend. It requests KILL instead of sending EOF and drains for exit even if nobody is reading. The test observes backend completion separately. Kill can queue behind input; a blocked write, lost session, trap, host shutdown or the probe's six-second backend deadline can defeat cleanup. Socket resource drop itself only disconnects. An already-sent EOF can't be undone.

## Evidence

[Fixture](fixture.rs) and [peer](peer.py): 13 cases per profile plus one legacy-only case. The assertions are causal, not timing thresholds. This verifies the local path and the modeled subset of the protocol, **not** live interoperability or service limits.

| Cases | Observed |
| --- | --- |
| `duplex` | Child reads prompt; ping/pong; 1 MiB of binary stderr checked byte-for-byte by the model; fresh 128-bit nonce on stdout split across messages. Model echoes it with 96 KiB of binary stdin in one WIT item, split into four WS messages. Same child requires exact reply **and EOF** before writing `done`. Exit 0. |
| `bash`, `early` | Real foreground Bash argv shape with stderr merged, no data, EOF, stdout, exit 0. Separately, exit 9 while stdin is still open reaches the model as a process outcome, not an upload hang. |
| `kill`, `drop`, `after-eof` | Explicit kill, or drop `generate` at `running` before/after stdin EOF. Fixture requires a text KILL, not a disconnect or implicit EOF, kills and reaps the child and reports 137. This status is fixture policy, not a guarantee about Sprites' signal status. |
| `unsupported` | No legacy signal advertisement. Guest returns an error and disconnects without a signal. By fixture policy the child survives disconnect; the fixture checks that and kills it itself. No HTTP fallback implemented. |
| `tty`, `bad`, `lost` | Wrong session mode, `03` without a status byte and close 1012 without exit are errors. No restart. |
| `denied`, `no-key`, `unauthorized`, `redirect` | Even with HTTP granted, missing WS or credential grant prevents connection. 401 and 302 fail without another connection. Separate request tests cover scheme, authority, userinfo, port and header denials. |

## Which wire protocol?

Checked December 21, 2026. Direct upgrade GET `wss://api.sprites.dev/v1/sprites/{name}/exec`, bearer authorization, repeated percent-encoded `cmd` in argv order, no `tty`. No multiplexed control endpoint. Both use **binary WebSocket messages**: `00 + stdin`, `04` alone for end of stdin, `01 + stdout`, `02 + stderr`, `03 + one status byte`. Not HTTP chunks, not a length-prefixed byte stream. TTY has different framing and no separate stderr. Some interactive CLIs need a terminal; a device-code or line-oriented flow is a better fit here.

* [Sprites 1 contract](https://docs.fly.io/sprites/api/websockets/execute-command.md), [Go URL builder](https://github.com/superfly/sprites-go/blob/3b0cbc80cb22290265fe5d991aea08aeb3bf2281/exec.go#L632-L711), [receive loop](https://github.com/superfly/sprites-go/blob/3b0cbc80cb22290265fe5d991aea08aeb3bf2281/websocket.go#L578-L676): omit version, add `path=argv[0]` and `stdin=true`. Accept text `session_info` asynchronously. [Legacy signaling](https://github.com/superfly/sprites-go/blob/3b0cbc80cb22290265fe5d991aea08aeb3bf2281/exec.go#L585-L617) checks `X-Sprite-Capabilities: signal`; otherwise the SDK can [POST by session ID](https://github.com/superfly/sprites-go/blob/3b0cbc80cb22290265fe5d991aea08aeb3bf2281/client.go#L358-L385). Disconnect is not kill; don't infer a v2 grace period.
* [Sprites 2 contract](https://docs.fly.io/sprites/api/2026-12-01/websockets/open-an-exec-session.md), [Go dial](https://github.com/superfly/sprites-go/blob/378703f5452ff1ba2348f647e3abaf1ddaf8cb6b/exec.go#L426-L485), [framing](https://github.com/superfly/sprites-go/blob/378703f5452ff1ba2348f647e3abaf1ddaf8cb6b/exec.go#L591-L662): `Sprites-Api-Version: 2026-12-01`, no `stdin`/`path` query, wait for text `session_info`. The [older beta header](https://docs.fly.io/sprites/sprites-2/overview.md) used by Fleet's HTTP path is not what this test sends. Send `{"type":"signal","signal":"KILL"}` as text. [Signal by ID](https://docs.fly.io/sprites/api/2026-12-01/exec/signal-an-exec-session.md) is also available. Last disconnect gives 30 seconds to reattach, and an exited session is retained for 30 seconds. Output offsets don't acknowledge stdin. Budget for 32 simultaneous execs per Sprite.
* Deliberately strict subset: require an explicit status byte on both profiles, following the documented binary format. The [legacy Go receiver](https://github.com/superfly/sprites-go/blob/3b0cbc80cb22290265fe5d991aea08aeb3bf2281/websocket.go#L662-L669) also treats bare `03` as zero; this probe would fail such a legacy success rather than infer one. We validate the nonempty session ID but don't save it. No attach, optional SDK text exit fallback, token refresh or arbitrary notifications. A close is not an exit. Don't blindly replay starts or input. The [versioned HTTP command](https://docs.fly.io/sprites/api/2026-12-01/exec/run-a-command.md) has no stdin ([Go rejects it](https://github.com/superfly/sprites-go/blob/378703f5452ff1ba2348f647e3abaf1ddaf8cb6b/exec.go#L147-L158)); its timeout isn't evidence of a socket lifetime. No assertion that the [earlier compatibility POST](https://github.com/halo-org/fleet/blob/ce7fab597a0c7de14037bf6cf50d2b0d8fecc57d/probes/process/README.md#what-sprites-supports) cannot work, only that duplex buffering is no longer an assumption.

## Surface and migration

| Earlier experiment | This path | What remains |
| --- | --- | --- |
| `fixed` and `duplex` on both sides plus backend `cancel` | One `run` per side, explicit control items. Fixed input is an adapter. | Separate authority and target selection. Combining the two methods is not specific to WS. |
| HTTP upload/body race, negotiation, partial frame decoder and trailers | One WS message per event, one connection, independent send/receive. | Two Stores, live task, two bounded bridges, concurrent pumps, terminal checks. |
| Remote shell wrapper, FIFO, stop directory, watchdog and second cancellation exec in a fresh Store | No wrapper, helper service, polling, second exec or second Store **for cleanup** in the live signal cases. | We gave up pre-start fencing, group kill, remote deadline and recovery after losing the backend. This is not equivalent `cancel(id)`. |
| No new crates | Test-only `tokio-tungstenite` 0.30 with `connect` and `rustls-tls-webpki-roots`, explicit rustls ring provider and Tokio net feature. | +10 third-party package versions in the Linux `cargo tree -p fleet-wasm -e normal,build,dev` diff, including tungstenite, SHA-1 for upgrade, new digest stack and WebPKI compatibility crate. Normal dependency graph unchanged. |

The [current linker](../../fleet-wasm/src/wasm.rs) doesn't link raw sockets. [WASI HTTP 0.3](../../fleet-plugin-sprites/wit/deps/http.wit#L423-L459) returns a response, body stream and trailers, not an upgraded transport; [Wasmtime 50's defaults](https://github.com/bytecodealliance/wasmtime/blob/v50.0.1/crates/wasi-http/src/lib.rs#L132-L144) forbid guest Connection and Upgrade headers. Relaxing an HTTP origin check isn't a WebSocket implementation. A new host resource is a real capability and maintenance cost: three async methods plus drop, ~190 lines here including grant tests. Sprites' scratch adapter is 142 lines vs [180](https://github.com/halo-org/fleet/blob/ce7fab597a0c7de14037bf6cf50d2b0d8fecc57d/fleet-plugin-sprites/src/sprites/probe.rs) plus HTTP refactoring and the earlier shell wrapper. Local release Wasm: Sprites 544,175 → 656,066 bytes (+111,891 vs the earlier probe's reported +85,244), model 146,109. This adds a parallel path, not a size win. No production binary or throughput estimate.

**Bash:** keep [workspace access](../../fleet-wasm/wit/workspace-access.wit) bound to the acting agent and directory. A common collector could send fixed input and EOF, continuously drain, and retain head/omitted/tail per channel, removing the [remote output spool/base64](../../fleet-plugin-sprites/src/exec.rs) at the expense of transferring all output. Keep timeout vs status, command identity, unsafe-to-retry, background log and [interrupt checkpoints](../../fleet-plugin-tools/src/bash.rs). Before removing fencing, solve cancellation during startup and after Store loss. Keep a small stdin-fed launcher or equivalent to keep arbitrary scripts, environment and secrets out of URL logs. This test puts only fixed public args there. HTTP still provisions and handles files.

**Provider-owned CLI:** bind a separately authorized private environment and restricted launch profile, not the role's workspace. Keep the management token out of the child and CLI login state away from agent Bash. A blocked login or harness continuing across calls needs an independent owner (e.g. a [private worker](../../fleet-wasm/src/lib.rs) with this route, or a remote supervisor), session/attempt identity, expiry and recovery. `generate` drops its Store at response end. A socket doesn't solve installation, sign-in persistence, permission prompts, uncertain delivery or exactly-once execution. For one request per process without replies, keep the simpler fixed-input option unless the same transport already exists.
