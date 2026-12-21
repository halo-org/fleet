# Bootstrapping a provider-owned harness (scratch)

**Keep the session, not the exec.** A native `Models` provider can start with an empty
workspace home and use just `open`, `write` and `exec`. No preinstalled agent, setup
script, service manager, public listener, reverse callback or always-open connection.
An ordinary generation takes one open and one finite exec once installed. This is a
local feasibility result, **not** a live Sprites or vendor CLI integration.

This builds on [yield/resume](https://github.com/halo-org/fleet/tree/8736cded03d4943317a4ae298ab314d365a377b7/experiments/harness)
and the [duplex probe](https://github.com/halo-org/fleet/tree/cce91f8b154170e8b1eedb2d09602955cb867729/probes/sprites-duplex).
Only this nested experiment changes. No engine, kit, WIT, server or plugin changes.

## Reproduce

Linux, Rust, `/usr/bin/python3` with stdlib, Bash, GNU coreutils and util-linux.
After fetching public build dependencies, run offline (omit `unshare -rn` if user
namespaces aren't available):

```sh
cd experiments/harness
cargo fetch --locked
unshare -rn cargo test --offline --locked --workspace
unshare -rn cargo test --offline --locked --test loop resident_and_one_shot_costs -- --nocapture
cargo fmt --all --check
cargo clippy --offline --locked --workspace --all-targets -- -D warnings
```

[Tests](tests/loop.rs) use `fleet_core::run`, simulator storage with faults and
suspensions disabled, a test `Tools` implementation with deterministic output,
and real local processes. [Fake Sprite](tests/sprite/src/lib.rs) compiles the checked-in
[Sprites exec module](../../fleet-plugin-sprites/src/exec.rs) by path. It substitutes
the WIT record shape, intercepts the command query before URL encoding, runs the actual
Bash wrapper with `exec::body` input and returns buffered multiplexed bytes to
`exec::parse`. Bash gets only PATH and a fresh temp HOME in `/tmp`; the wrapper also
uses `/tmp/fleet-exec-<id>` for command spools.
[Fixture](tests/workspace/mod.rs) stands in for provisioning and atomic replacement;
it observes counts, injects faults and cleans up. No HTTP, plugin instantiation, real VM,
model endpoint or credentials. This tests local process survival past **wrapper** exit,
not what a remote exec gateway does with descendants.

## Binding and launch

1. The trusted host supplies [Binding](src/binding.rs) over `fleet_kit::Workspaces` for
   **one dedicated provider environment per agent**, not the role's checkout. It fixes
   name, configuration, ID and acting agent. Reject a different agent before opening.
   Model lookup doesn't provision anything. The adapter gets no context selector, read,
   cancel or release operation. `open` once per generation, reuse the grant through polls.
2. [Provider](src/lib.rs) embeds [fake.py](fake.py) and [host.py](host.py) as a single
   script. Every exec checks `.fleet/harness/<sha256>/runner.py` **inside** its launcher.
   Missing or corrupt? Drain stdin, return a reserved pre-launch status and marker,
   `write` the bytes with parent creation and run a fresh command once. Identical installs
   replace atomically. A new package gets a different directory and socket. No local
   installation cache needed, even when the adapter is reconstructed. A second miss
   surfaces a retryable installation failure, not another local install. Fresh command IDs,
   `is_retry=false`; no blind retry of an uncertain command.
3. Resident mode runs a short Python relay. Under a launch lock it connects to `run/sock`
   in the package directory (0700 directory, umask 077). Only a history start may spawn
   a supervisor. On a missing/refused socket, take a lifetime lock before removing a
   stale entry. Bind and listen before handing the socket and lock to a new session with
   stdio on `/dev/null`. No inherited wrapper pipes to hold the command open. Exit after
   30 s idle, including time waiting for a tool. A resume with no live runner expires.
4. Supervisor launches the cooperative harness child on its own pipes for each new loop.
   The child asks for tools via a small MCP-shaped JSON-RPC subset. The supervisor parks
   it at a synchronous call, returns a random pending ID and ends the relay. The adapter
   checks Fleet's offered tool names and emits `ResponseEnd(ToolCall, continuation)`.
   Fleet persists, runs the tool and persists the result. The next generation's relay
   answers that exact RPC; the **same child** may request another tool or finish. The
   child exits on final text; only the supervisor stays warm between turns.

## What persistence buys

[Workspace exec](../../fleet-kit/src/workspaces.rs) takes one closed input and returns
only on completion. The wrapper spools both streams and prints keepalives, not model
deltas. A persistent **foreground exec** waiting for a tool answer cannot first yield
its request. A persistent **background session** works with split, finite calls.
Unlike separate FIFO write/read execs (at least two per request/reply), a relay can
both submit and wait for one boundary in the same exec. No idle exec while Fleet works.

The comparison runs `twice` through two turns on the same home. Three generations per
turn (call, call, final), two actual tool invocations. `OneShot` has no listener or
continuations: spawn a fresh child per generation, replay completed calls from Fleet
history and stop at the next boundary. **Measured** local debug runs, median of three
isolated runs, time around `drive` including tools and store. Bytes are summed command
stdin / stdout, not wire bytes. Counts and children are per turn.

| Mode | Turn | open / write / exec | Harness starts | stdin / stdout bytes | ms |
| --- | --- | --- | ---: | ---: | ---: |
| Resident | empty | 3 / 1 / 4 | 1 | 1192 / 326 | 835 |
| Resident | warm | 3 / 0 / 3 | 1 | 1648 / 318 | 680 |
| OneShot | empty | 3 / 1 / 4 | 3 | 1902 / 326 | 986 |
| OneShot | warm | 3 / 0 / 3 | 3 | 3768 / 318 | 955 |

* Empty includes a missed launch (resends the first input) and a separate 11,795-byte
  package write, not counted in stdin. Both pay for Bash, digest verification and a
  Python command per successful exec. Resident adds one detached supervisor per cold
  session. It saves child startups, repeated history and 0+1+2 replayed tool requests
  per turn here, **not** workspace calls. With N calls, naive reconstruction repeats
  N(N+1)/2 prior requests. Real private inference or side effects could dominate or
  make replay unsafe. This fake reports zero usage; no billing or remote latency claims.
* For a warm generation with P preview frames: one open and 1+P execs. The `preview`
  child waits for an acknowledgement after each delta, proving these arrive before
  final text exists. The model stream emits TextStart, two TextDeltas, OutputEnd and
  one authoritative ResponseEnd. Each opaque next cursor costs a fresh exec; batch
  deltas, don't poll per token. Only text ending in a matching final answer is supported;
  a preview followed by a tool request stops the child and fails the generation rather
  than yielding the call. OneShot drains previews internally. Here the limit is
  four previews, 64 KiB messages, 2 s per step and 5 s per command. A slow real inference
  needs bounded waits or a pending state, not one indefinitely blocked exec.
* Logical calls aren't API requests. [Sprites open](../../fleet-plugin-sprites/src/workspaces.rs)
  reads a marker even warm; write stages then renames. With `api_beta`, those file
  operations also use exec. Expect roughly six requests for a warm three-generation
  turn without previews (three marker checks and three relays), before faults or auth
  refresh. VM creation, marker setup, network, WASM and base64 overhead are not modeled.
  [Plugin limits](../../fleet-plugin-sprites/README.md#limitations) include 32 concurrent
  beta execs, 10 MiB input and 590 s wrapped command time. Background work doesn't
  keep a Sprite awake.

## Failure probes

* **Lost response after remote progress.** Drop Fleet after the first RPC was answered
  and a second call received, before committing that call. Recreate the adapter and
  partition. Identical resume returns the same pending ID from the live supervisor's
  last-resume cache. Dropping the preview stream after its first delta and reconnecting
  also replays the same cursor. No new child or duplicate answer to the blocked RPC.
* **Sleep / process loss.** The fixture kills the detached process group, retaining disk
  and a stale socket. Also tested complete home replacement. The missing resume yields
  `InvalidContinuation`; [core](../../fleet-core/src/model_request.rs) rebuilds input.
  Only the fresh history start launches. A new child must match the trailing local
  tool keys and arguments in order before receiving recorded results. In both cases the
  committed prefix survives, the uncommitted second ID changes and each tool runs once.
  Killing between previews likewise yields one tool effect and one committed final text.
  Live previews are disposable, not a resumable client log.
* **Divergence.** Foreign tokens, changed context, wrong call IDs or non-result deltas
  can't resume. A replay mismatch stalls instead of passing an unrelated result or
  inventing a turn end. Tests also cover hidden/async tools, broken pipes, bounds,
  timeouts, steering and a subsequent turn. Two calls per loop isn't a spend limit:
  steering can restart a loop in the same turn.

## Boundary and gaps

Use the resident option when a harness must retain a blocked RPC. Prefer one-shot if
it can safely import a transcript cheaply. Neither provides exactly-once generation,
a durable start key, competing-worker fencing, acknowledged cancellation or general
replay of nondeterministic/private actions. A dropped future doesn't stop remote work.
One active loop per dedicated environment: locks protect launch, **not** ownership of
the conversation. Another history start replaces the loop. Only adjacent local call /
result pairs replay; intertwined messages, detached tools, native reasoning, compaction,
attachments, asynchronous RPCs and vendor permissions aren't solved.

Zero setup means no manual runner infrastructure **given an authorized workspace**
with the stated base tools. This is not a sandbox. Paths, IDs, file digests and socket
permissions do not separate same-uid code. The child, runner and private home are trusted;
never share them with untrusted tools or expose management credentials. The child PID log
and shutdown/poweroff socket messages are fixture instrumentation, not provider operations.

For product use the host must grant a dedicated environment, manage its ID, lifecycle,
credentials and cleanup (including old packages). Today's [tool host](../../fleet-wasm/src/wasm_tools.rs)
binds role workspace access; [model host](../../fleet-wasm/src/wasm_models.rs) does not.
A WASM provider would need a host-side grant, not arbitrary workspace selection or a
new duplex contract in core. Validate descendant survival, idle behavior, filesystem
permissions, real harness replay and credential isolation before relying on this path.
