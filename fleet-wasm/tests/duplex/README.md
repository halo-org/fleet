# Scratch: a model worker owning a duplex child

Question for Josh: can fresh `models.generate` instances share a private stdio
harness without extending Fleet? This is a test component, not a shipping plugin.
It uses the existing Fleet WIT and the real `WasmRegistry` implementation of
`fleet_core::Models`. No server, agent loop, model account, SSH or remote service
is involved.

## Run offline

With the workspace dependencies cached, the `wasm32-unknown-unknown` Rust target
installed and Python 3 at `/usr/bin/python3`, opt in from the repository root:

```sh
cargo test --offline --locked -p fleet-wasm-test-duplex --features probe --test duplex -- --nocapture
```

The test builds the guest in `target/duplex-fixture` and loads the resulting
module through `Wasm::compile`. Each configured provider gets only `workers`
and a one-entry `process` grant for the exact executable, arguments (including
the fixture source) and working directory. No environment inheritance or
variables. The temporary directory is not mounted in WASI. The child runs
outside WASI with host permissions, as would any other allowed command.

## Protocol

Each generate sends the last user text on a new connection to key `echo`.
The worker serializes connections. It calls `spawn-group` and `write-stdin`
**once per worker**, retaining the stream writer and stdout reader across
connections. It polls stdin completion, stderr drainage and `wait` alongside
the request loop. Ending a connection's request stream does not close child
stdin. Dropping the retained writer does.

A request is one UTF-8 frame. A reply is a series of nonempty UTF-8 frames
followed by a zero-length frame. The four-byte big-endian length is independent
of pipe or WIT read boundaries. Frames are limited to 1 MiB. A child EOF is not
a successful reply. The fixture omits tools, history translation, compaction,
real usage accounting and continuations.

## Observations (Linux)

Yes, without changing Fleet's runtime or public WIT. The five tests exercise:

- Two complete `generate` streams from the same PID, with the child's counter
  advancing from 1 to 2. The host releases each echo **only after** reading the
  first `TextDelta`. The second echo is 192 KiB, larger than the 64 KiB worker
  pipe. Each reply also requires draining 256 KiB on stderr. Both end with the
  accumulated text in `OutputEnd` and one matching `ResponseEnd`.
- Graceful registry shutdown: stdin EOF observed by the child, local group
  gone, new connections rejected. The leader forks a 60-second sleeper that
  inherits its file lock. The test requires the lock to become available
  within two seconds of shutdown, not just the leader to exit.
- Two configurations of one component, same worker key: dropping the last
  owner of one stops its blocked group without stopping the other.
- With a reply blocked, dropping the response and requesting shutdown
  took the full five-second grace period. Fleet cleaned up the group
  without the child reaching its EOF handler. This worker does not act on
  a dropped connection while it is waiting on stdout.
- A child exiting after its first frame fails that generation rather than
  producing `ResponseEnd`. A subsequent independent request starts at count
  1. No automatic replay. A mismatched argument list is denied before spawn.

## Boundaries

- A successful connect does not mean the command started. The write can
  race worker startup failure, returning only a generic interruption. On
  that path the guest checks `connection.closed()` for the worker error.
- One worker key here means one child **per configured provider**, not one
  conversation. Never share a stateful session across unrelated agents. Pick
  suitable keys or multiplex by request/session ID. Workers are not durable.
- The fixture reads a whole request before replying, buffers one stdout frame
  at a time and expects no unsolicited stdout between calls. Real harnesses
  may need an independent reader and routing even while idle. Drain stderr
  concurrently and keep diagnostics bounded. Do not wait for stdin completion
  after each request: it completes when the retained writer closes or fails.
- This deliberately serial adapter can get stuck behind an abandoned request.
  A real protocol needs cancellation, deadlines, recovery after child loss
  and explicit acknowledgements. Connection closure is not rollback. Do not
  blindly repeat uncertain work. Limit idle lifetime and concurrent sessions.
- A pinned noninteractive SSH client with a fixed destination and remote
  command could expose the same pipes. Use a trusted executable/config and
  host key policy, no PTY, no prompts, no dynamic shell input. Pinning checks
  command strings, not binary contents or the meaning of stdin. Process
  access is host authority. Local group cleanup only covers processes that
  stay in that group, **not** a remote process tree. Remote cleanup would
  require its own lifecycle contract, e.g. disconnect handling plus a lease.
  This was not tested over SSH.
