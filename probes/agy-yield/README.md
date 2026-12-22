# Stock agy as a Fleet model: live yield and cold resume

**Cold recovery works as an explicit follow-up, not a retry.** After killing
agy and Fleet we could resume the conversation, report a committed reservation
and include steering in a new user request. Native history still said the
call was canceled. A new proposal for the same write **ran again**.

**A synchronous MCP call can be a Fleet generation boundary.** Unmodified
1.6.1 `--no-server --print` owns the native loop. Fleet's actual
`Models` port yields one normal `ToolCall` and continuation at a time. The
runtime commits the call, prepares and runs the tool and commits its result.
Only the next `generate` can answer that outstanding JSON-RPC request. No
inference proxy, proposal, ACK, transcript editing, stop hook or outer driving
tool. No changes to Fleet outside this directory.

This combines `scratch/harness-yield-resume` (8736cde) and the native stdio MCP
transport from `scratch/agy-delegated-tool` (ae76d2a). It adapts the sandbox
from `scratch/agy-acp-steering` (fbd096a) but **not** overlapping ACP prompts.
[`gemini.py`](gemini.py) is the offline endpoint, observer and crash supervisor,
not part of the adapter. The adapter never sees model traffic. Cold cases add
one explicit UI decision to the inputs supplied by Core: which completed Fleet
call to resume from.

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
# Or select cases: ./run.sh "$d/antigravity" cold post repeat
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
```

The launcher verifies the executable SHA-512. `env -i`, loopback only, tmpfs
chroot, read-only probe and system directories, no host homes or `/proc`.
The launcher drops the capability bounding set and sets `no_new_privs` inside
the chroot. Fresh temp HOME and empty cwd per job, child environment cleared
again, no shared server, updates disabled. The fake checks the dummy key.
No login, cloud inference or external tools. This isn't a production sandbox.

## Cold recovery

This extends d19f2c8 using the print SIGKILL barriers (3b5df44), steering
observations (359cd91) and separate effect journal from the ACP experiments
(6eae73d). No ACP here. One case owns a disposable directory containing a
file-backed `fleet_store::Store`, execution journal, agy HOME and workspace.
Only the restart shares them. This tests process loss on tmpfs, not power loss.

1. `stock(gasket)` returns a random SKU. The client queues `QUEUE_MARK`.
   The next native call reserves one unit by SKU. The fixture's only effect
   is to append and sync a journal entry with a random receipt. The client
   steers `STEER_MARK` during that call. Core commits the result and consumes
   the steer. It is now **in Fleet's log**, no longer in its pending inbox,
   but not yet delivered to agy.
2. At the next `generate`, compare the continuation and result to the stored
   events. The host has a live call and a replay cache from the first resume.
   Kill the process group either here or after releasing this barrier and
   observing delivery. Check **both** Fleet and agy exited by signal 9, reap
   descendants and start a new Rust process. No surviving `Models` client,
   runtime, store handle, held RPC or replay cache.
3. In `cold` only, first restart **without approval**. The host declines the
   generation (`Other`, `Recovery::Never`) rather than requesting a history
   rebuild. The agent stalls with the queue pending. Check unchanged events,
   no new agy launch, inference or journal entry. Restarting alone doesn't
   clear a stall.
4. The supervisor scripts UI approval with `--resume <Fleet call ID>`. It does
   **not** pass the conversation ID, receipt or steering. The runtime reopens
   the store, calls `ClientStore::resume_agent` to clear any stall, and Core
   generates again. Without a held job the new host requires a successful
   text result and a matching one-use approval.
   It takes the native ID from the committed continuation and launches stock
   `--resume <conversation ID> --print=<status and user update>` in the old
   HOME and cwd. The old relay socket is replaced. Any uncollected mailbox
   must match the Fleet delta before removal. The final print JSON must name
   that conversation, report `SUCCESS` with text and exit cleanly.

| Case | SIGKILL barrier | Script on resume | Gemini requests | Reservations |
| --- | --- | --- | ---: | ---: |
| `cold` | Before answering MCP #5 | Answer from status | 3 | 1 |
| `post` | `PostToolUse` blocked with the exact receipt and no error | Answer from status | 3 | 1 |
| `repeat` | Same as `post` | Request the same SKU again, then answer | 4 | **2** |

Example `post`, abbreviated (conversation `c1d7fe8e…`, agy PID 84 → 115).
The fake checks this ordered projection of request 3, including the native
call/response IDs, **one** user update and no queue marker:

```text
user   START_MARK
call   gem-1 → output SKU-2ea8087b
call   gem-2 → error Tool execution was canceled
user   Fleet: task interrupted. Stock call e41cf1ec…/2 completed: Reserved one SKU-2ea8087b, receipt 16419a37
       Do not repeat this call, even if marked canceled. Continue from this result.
       User update: STEER_MARK
```

`cold` had the same cancellation despite **no** delivery. This isn't a repaired
`functionResponse` or replay of the original task. The fake returns the receipt
from that new user text. Fleet commits the answer, `Completed`, then the queue.
We compare every stored result to the execution journal, including IDs and
counts across the kill. No old call was automatically dispatched again in these
runs. In `repeat`, `gem-3` yielded a **new** Fleet call for identical arguments
(MCP #4 again on the new connection). Two journal writes, two results. Text
isn't enforcement. The fake tests transport, not real model decisions.

For a UI, mark the task interrupted, show the committed effect and undelivered
inputs, reconcile other effects, then offer **Continue**. Don't infer rollback
from cancellation, automatically resend a prompt or approve arbitrary writes.
Use a durable business operation key and tool-side receipts or require human
review for mutations. Neither argument equality nor any transport ID provides
that guarantee. This probe deliberately allows the duplicate in the control.

## Live job evidence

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

- [`main.rs`](src/main.rs) drives `fleet_core::run` with the file store,
  simulator roles and handlers (no faults or suspensions) and a fixture `Tools`
  implementation. It checks the stored call and `retry` flag at execution,
  compares each resume with the committed result and checks the final log.
  The second query must equal the random SKU from the first persisted output.
  The fake derives the second call and final answer from agy's native function
  responses.
- [`provider.rs`](src/provider.rs) checks the context, provenance, held call ID
  and result ID. A random process nonce plus ordinal identifies the Fleet call.
  Its token prefixes that ID with `antigravity.google/conversation_id` from
  MCP `_meta`. Neither the Gemini ID nor the MCP request ID is used as a key.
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
  the next held call. Both reopen the wake stream on the same store. Only the
  latter needs replay. Both require exactly two executions and three upstream
  requests, with no repeated steering.
- `error` verifies a stored `is_error` becomes MCP `isError` and a native
  `functionResponse.response.error` prefixed by agy. The job can still finish.
  Transport errors are not converted to tool answers.

## Limits

One trusted agent and fixed role, one synchronous text tool, two serial calls
at most per process, 64 KiB read limits for MCP input and final JSON, 20 s
outer timeout per attempt. Only short, trusted fixture text goes in argv.
The recovery prompt promotes tool output to **user text** alongside steering.
Don't interpolate untrusted results this way: show a reviewed, bounded status
instead of giving arbitrary tool text the authority of user instructions.
The in-process host uses blocking I/O between runtime polls. No general batch
boundary, concurrent calls, interruption, streaming progress, model switching,
compaction, usage accounting (zero placeholders) or guarantee that every native
effect goes through Fleet. Holds are short: the native timeout and cancellation
during a hold are untested. The host doesn't read MCP while waiting for Fleet.
Hooks can fail open; mailbox consumption alone is not delivery confirmation.
No steering while inference is in flight.

Cold resume assumes a known dead owner, intact home and unchanged context.
No fencing, durable approval, durable start key, recovery before commit or
exactly-once guarantee. Both barriers precede the next `PreInvocation`. If a
steer or result already reached native history, reporting it again could
repeat it. A missing mailbox isn't proof either way. Later crashes, lost HOME,
ambiguous writes and changed roles need reconciliation, not this shortcut.

The live cache covers the last identical resume only. Different steering on
retry can invalidate replay. A malformed or incompatible token can trigger
Core's `InvalidContinuation` fallback, but the adapter cannot import a rebuilt
transcript. A missing job with a valid result needs approval instead. The test
stops at the next generation after Fleet admits the queue into a **new** turn.
**That turn would stall**: the previous call's token may still be selected,
but its suffix now includes the assistant answer, not just a tool result and
client text. The adapter rejects that input without rebuilding. This tests
queue exclusion, not multi-turn support.
