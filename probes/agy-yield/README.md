# Stock agy as a Fleet model, one live job

**A synchronous MCP call can be a Fleet generation boundary.** One unmodified
1.6.1 `--print` process owns the job through its final answer. Fleet's actual
`Models` port yields one normal `ToolCall` and continuation at a time. The
runtime commits the call, prepares and runs the tool and commits its result.
Only the next `generate` can answer that outstanding JSON-RPC request. No
inference proxy, proposal, ACK, transcript editing, stop hook or outer driving
tool. No changes to Fleet outside this directory.

This combines `scratch/harness-yield-resume` (8736cde) and the native stdio MCP
transport from `scratch/agy-delegated-tool` (ae76d2a). It adapts the sandbox
from `scratch/agy-acp-steering` (fbd096a) but **not** overlapping ACP prompts.
[`gemini.py`](gemini.py) is the scripted offline endpoint and test
observer, not part of the adapter. The only inputs to the host are the model
context, continuation and input that Core supplies.

## Run

Disposable Linux x86-64 VM, repository Rust toolchain, Bash, merged `/usr`
including `/usr/lib64`, `/usr/bin/python3`, iproute2, chroot and util-linux
with setpriv and user, mount, PID and network namespaces enabled. From this
directory, use **only** `run.sh` with the pinned Linux executable. To obtain it as in
the prior probes (only dependency setup and download need networking):

```bash
set -eu
d=$(mktemp -d)
trap 'rm -rf "$d"' EXIT
env -i PATH=/usr/bin:/bin curl -q -fsSL https://storage.googleapis.com/antigravity-public/antigravity-cli/1.6.1-5833254750781440/linux-x64/cli_linux_x64.tar.gz -o "$d/agy.tar.gz"
echo "30b9f46b8d3574f6b264ea4599d98ef026e32b46e0bcb1605221d8e2796968adf7ab5e5fafefde73719bca5fc3cc481fdc2716061d0463c76961533e3ebcf2c0  $d/agy.tar.gz" | sha512sum -c -
tar -xzf "$d/agy.tar.gz" -C "$d" antigravity
./run.sh "$d/antigravity"
# Or select/repeat cases: ./run.sh "$d/antigravity" restart lost lost
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
```

The launcher verifies the executable SHA-512. `env -i`, loopback only, tmpfs
chroot, read-only probe and system directories, no host homes or `/proc`.
The launcher drops the capability bounding set and sets `no_new_privs` inside
the chroot. Fresh temp HOME and empty cwd per job, child environment cleared
again, no shared server, updates disabled. The fake checks the dummy key.
No login, cloud inference or external tools. This isn't a production sandbox.

## Evidence

Abbreviated `lost` trace (PID 114, conversation `3717b601…` throughout):

```text
Gemini #1  START_MARK → gem-1 stock(gasket)
agy holds MCP #4 → Fleet commits and prepares 408638ab…/1
execute: client queues QUEUE_MARK then steers STEER_MARK; tool generates SKU-a2ba2d5d
Fleet generate(…/1, [stored result SKU-a2ba2d5d, user STEER_MARK])
answer MCP #4; PreInvocation injects the new user message
Gemini #2  START_MARK, gem-1, output SKU-a2ba2d5d, STEER_MARK → gem-2 stock(SKU-a2ba2d5d)
agy holds MCP #5 → drop runtime before Fleet commits …/2
new runtime generates with …/1 again; host returns cached …/2 without writing MCP
Fleet commits and prepares …/2; executes stock(SKU-a2ba2d5d)
Fleet generate(…/2, [stored result 17 available for SKU-a2ba2d5d]) → answer MCP #5
Gemini #3  START_MARK, gem-1, output SKU-a2ba2d5d, STEER_MARK, gem-2, output 17 available for SKU-a2ba2d5d
agy SUCCESS → Fleet commits Answer: 17 available for SKU-a2ba2d5d, Completed, then QUEUE_MARK
```

- [`main.rs`](src/main.rs) drives `fleet_core::run` with a simulator store
  (no faults or suspensions), a real role and a fixture `Tools` implementation.
  It checks the stored call and preparation at execution, compares every resume
  with the committed result and checks the final log. The second query must
  equal the random SKU from the first persisted output. The fake derives the
  second call and final answer from agy's native function responses.
- [`provider.rs`](src/provider.rs) checks the context, provenance, held call ID
  and result ID. A random job ID plus ordinal identifies the Fleet call and
  doubles as its token. It is neither the Gemini ID nor the MCP request ID.
  [`native.rs`](src/native.rs) keeps agy and the MCP connection open across
  streams. agy launches [`relay.py`](relay.py) over stdio. The relay just
  transports bytes to the Rust host's private Unix socket.
- `queue` sends only a queued client message during the first execution.
  `steer` sends both via `ClientStore`. Core supplies only the new client text
  after the synchronous result, not its message mode. Before answering MCP the
  host writes that delta to a one-shot mailbox. [`hook.py`](hook.py) returns
  `{"injectSteps":[{"userMessage":"STEER_MARK"}]}` on the next native
  `PreInvocation`. The fake checks the **next wire input**, including the user
  role and order, one copy in later history and no queue marker anywhere. The
  second resume contains no new user input. This proves inclusion, not obedience.
- `restart` drops the runtime and Models client **before** the first resume
  reaches the host. `lost` does so **after** that resume has advanced agy to
  the next held call. Both take a new partition on the same store. Only the
  latter needs replay. Both require exactly two executions and three upstream
  requests, with no repeated steering.
- `error` verifies a stored `is_error` becomes MCP `isError` and a native
  `functionResponse.response.error` prefixed by agy. The job can still finish.
  Transport errors are not converted to tool answers.

## Limits

One trusted agent and role, one synchronous text tool, two serial calls at most,
64 KiB read limits for MCP input and final JSON, 20 s outer timeout per case.
The in-process host uses blocking I/O between runtime polls. No general batch
boundary, concurrent calls, interruption, streaming progress, model switching,
compaction, usage accounting (zero placeholders) or guarantee that every native
effect goes through Fleet. Holds are short: the native timeout and cancellation
during a hold are untested. The host doesn't read MCP while waiting for Fleet.
Hooks can fail open; mailbox consumption alone is not delivery confirmation.
No steering while inference is in flight.

The store and host survive a **runtime** restart, not process loss. The cache
covers the last identical resume only. No durable start key, ownership fencing,
recovery of a lost job or exactly-once guarantee. Different steering on retry
can invalidate replay. An incompatible continuation triggers Core's fallback,
but this adapter cannot import an existing transcript and stalls rather than
inventing a new job. The test stops at the next generation after Fleet admits
the queue into a **new** turn. **That turn would stall** with this provider:
Core can still find the previous call's token, but there is no held RPC and
the rebuilt history is not a fresh prompt. This tests queue exclusion, not
multi-turn support.
