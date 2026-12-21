# Fixed requests, live response

**Yes for local pipes; not a drop-in Sprites transport.** Unlike the two-FIFO
experiment on `origin/scratch/sprites-duplex-7393b0b0`, the first exec stays
attached and streams stdout directly. No daemon, output polling or streaming
upload. No changes to Fleet. Run offline from the repo root on Linux (Bash 5,
GNU coreutils, util-linux flock, Python 3.11+ for tests only):

```sh
env -i PATH=/usr/bin:/bin timeout 15 python3 -I -S -u -Werror probes/sprites-post/probe.py
```

Each local process models one exec, **not** HTTP. `run.sh ID MS fixed CMD ...`
passes the complete body straight through, including EOF. One request. Choose
`open` up front to leave room for later input. A transient cat copies the initial
body under a directory lock. The per-command timeout watchdog holds a write-only
fd so neither request completion nor gaps between writers deliver EOF. The child
has only the read end. The watchdog waits on a separate control FIFO and closes
its writer on `eof` without extending the original deadline.

After readiness (here, command output), use `send.sh ID write SIZE` with a fixed
body, or `eof` with the last bytes or an empty body. One extra exec per batch.
Keep draining stdout concurrently: waiting for a write ack first can deadlock.
One ordered client, fresh never-reused IDs, trusted directory and same VM/user
assumed. The lock prevents interleaving, not reordering. A successful send means
written, not consumed. A short final upload can deliver a prefix but won't request
EOF. A lost acknowledgement is ambiguous; never blindly retry. Closing the
response isn't cancellation. Output may hit SIGPIPE; silent commands can run to
the deadline. Losing the wrapper alone still leaves the watchdog, not a durable
lease. Losing the entire group of helpers can give false EOF or strand files.

`probe.py` checks a PID-dependent prompt/answer, 2 MiB binary payloads in both
requests, truncated and intentional close, writes after EOF/exit, blocked FIFO
open and full pipe (one-second writer budget), undrained output, leader exit,
group timeout after EOF, response drop and wrapper SIGKILL. Cleanup kills the
command group **even on leader exit** to release inherited pipes. This is a probe
policy, not the existing workspace contract. Escaped processes, stopped VMs,
uninterruptible IO and PID reuse defeat shell cleanup guarantees. Status 124
is ambiguous with a child exit. No explicit cancel fence like `exec.rs`.
Teardown isn't synchronized with writers: if unlink races `tee` after its FIFO
check, it could create a regular file and report a spurious success.

## Versus WebSockets

This could fit today's HTTP-only WASI grant if Sprites actually flushes small
responses early and allows concurrent execs sharing the FIFO namespace. Neither
is verified. `fleet-plugin-sprites/src/sprites.rs` joins upload and send, then
`send_exec` collects the response; the existing `exec.rs` also spools both
streams. A live path must consume incrementally, handle idle limits, frame
stdout/stderr and exit safely (raw binary collides with the current marker
parser), and bound output. Tests use raw OS pipes, not that wire format. The
plugin README's beta limits (32 execs, 10 MiB input, 600 s) also matter: leave
slots for writes or all sessions can wait on each other. The workspace port
itself currently takes fixed input and returns completed output.

Prefer a native duplex exec WebSocket for frequent or latency-sensitive writes
if available: one session, no second slot or per-write shell startup, no FIFO
ownership protocol. It still needs explicit stdin half-close, flow control and
remote termination semantics; socket loss isn't a reliable EOF or kill. Fleet's
current WASI HTTP interface doesn't expose an upgraded socket, so that route
costs host/bridge work. For rare follow-ups the split POST shape is interesting,
but the shell lifecycle, delivery ambiguity and missing wire guarantees make
this prototype a poor production substitute without further validation.
