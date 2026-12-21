# One Fleet generation with agy 1.6.1

**Use a confirmed PostInvocation stop for native proposals.** This is a soft
boundary, not a limit on inference. Use structured `finish` instead if a
process per generation and a documented proposal envelope matter more than
native tool history. Neither guarantees a single underlying model request.
Only the more fragile **held MCP** variant below got actual Fleet output into
native function responses. Don't make that variant the correctness path.

This extends the serial MCP finding in `scratch/agy-native-loop` (8e958dc) and
the receipt/stop experiment in `explore/batch-boundary` (5cbd326). Here the
real `fleet_core::run` records the model response and dispatches a `Tools`
byte counter against a simulator store. The next `Models::generate` supplies
its results, **not** a callback from the tool or a peek at the fake server.
The CLI-side MCP server never executes a tool. No Fleet product changes.

## What the public surfaces offer

- [Headless](https://antigravity.google/docs/cli/headless/) stream JSON runs a
  turn per prompt. There is no documented native result input block.
  [ACP](https://antigravity.google/docs/ide/extensions/acp/) has tool updates,
  permission decisions and cancellation, not an atomic batch/submit operation.
  In this build `--max-turns 1` exits 2 (undefined flag); `--print-timeout`
  is a duration, not a generation budget.
- [Hooks](https://antigravity.google/docs/hooks/?tab=cli) expose dispatch and
  invocation events. `PostToolUse.overwriteResult` replaces an already run
  tool's output **at that hook**, not a previously stored result next turn.
  `injectSteps` does not supply a native tool-result variant. Command hooks
  can fail open. The transcript projection and exact event ordering below are
  observations, not a version-independent API.
- The separate [Python SDK](https://antigravity.google/docs/sdk/sessions/)
  has `BudgetConfig(max_model_calls=1)` and a budget stop reason. It can deny
  pending tools, not park a complete batch for result submission. This is not
  a CLI flag. SDK review only, no SDK execution or private protocol.

## Two native boundaries

`adapter.py` runs one private headless session. One batch UUID plus ordinal
identifies each proposed call in Fleet. Preserve those IDs from history across
retries. The adapter records the matching native IDs from `toolCall.id`, never
from MCP request IDs or argument equality. Siblings are serial **in this
fixture**. Require a matching conversation, invocation, contiguous steps,
paired pre/MCP/post events, matching arguments and exact echoed result. Reject
ambiguous dispatch rather than guessing which sibling to answer.

1. **gate**: collect the individual calls, replying only with ID-tagged
   proposal receipts. No PreToolUse transcript needed. At PostInvocation,
   cross-check the ordered list against the finished planner step, terminate,
   require an idle custom-hook Stop and successful CLI result. Only now return
   the whole response to Fleet. This handled two identical 50,004-byte inputs.
   No tool waits on a live MCP lease. The next prompt carries committed results
   and messages as ordered, labeled **user text**. Native function responses
   stay receipts. Don't misrepresent them as execution or rewrite history.
2. **held / no-ids**: even with split SSE, the first PreToolUse's completed
   planner step contained both calls, but **no sibling IDs**. Return that
   validated plan at the first blocked MCP request, before dispatch two.
   On the next generation require the exact projected history prefix, join
   results by Fleet ID and release MCP in plan order. Cross-check subsequent
   dispatches and final stop as above. Then send the remaining input on the
   same session. Request two included both real outputs in `functionResponse`
   under their respective native IDs (supplied or agy-generated), plus the
   steering message once. Fleet completed sibling two first. A mismatch after
   Fleet commits can invalidate the session but cannot retract the proposal.
   An early projection that omitted a call would be particularly dangerous.

## Failure and scheduling checks

`async`, `detach`, `interrupt` and `retry` run in held mode and also with
`gate-` prefixes in receipt mode. Native outputs below describe held mode;
in gate mode all real results and detach notices travel in the next prompt.

- `async`: both calls suspend, Fleet ends the turn with both pending. Only
  the queued message starts generation two. Both native responses say pending.
  Waking the tools produces two later generations; each result enters as
  labeled text once. `detach`: one native detach notice, one real blocking
  output, then a late text result. No native replacement of pending output.
- `interrupt`: between generations, discard the process, interrupt the
  suspended tool in Fleet and send a new message. Fresh input includes its
  error and the other result. This does not test cancellation of a live
  `generate`; the blocking test shim can't do that. `expiry` (held only):
  the five-second probe lease kills the worker before the MCP relay deadline.
  `retry`: kill agy after request two arrives, before its
  answer. The bridge reports a model error; Fleet retries with unchanged input
  and IDs. Rebuild as text in a fresh home, not by re-executing the calls.
- `mixed`: the restricted agent still advertises `manage_task` (even for
  `finish`), and resource tools with MCP. The native PreToolUse hook asks to
  deny anything except `probe/count`. Reject the entire mixed proposal, not
  just the unsupported sibling. This is not enforcement: a failed hook could
  let a built-in run, and a persistent unsupported proposal could keep failing.
- `fail-tool`, `fail-stop`, `fail-post`: exit 1 from PreToolUse, Stop or
  PostInvocation. Discard rather than trust unpaired MCP or CLI success alone.
  With failed PostInvocation, PreInvocation number 1 stopped the extra request.
  `fail-after` does this **after** the held batch committed; retry the next
  generation only. `fail-both`: fail both invocation guards. **One extra
  inference escaped**, then CLI success. Reject and retry from Fleet history.
  Never put side-effect authority or a hard spend limit behind these hooks.
- `finish`: no MCP or hooks, fresh CLI with `--json-schema` per generation.
  Validate only final `structured_output`, allocate IDs externally and send
  the whole transcript next time. `no-finish`: JSON-looking text alone caused
  four model requests and CLI success without structured output. Reject it.

This is a fixed-agent text-only probe. The Rust stdio shim blocks for tests;
real integration needs cancellable I/O, bounded resources, proper isolation,
schema/context and provenance checks, usage accounting, compaction and safe
encoding of untrusted data. A worker is disposable: invalidate on a fork,
model/tool/config change, cancellation, timeout or missing evidence. Full
history replay here loses native roles, reasoning and cache fidelity. No
claims about real-model compliance, billing or arbitrary tool concurrency.

## Reproduce

Linux x86-64, Python 3.11+ in `/usr/bin`, Rust 1.98, Bash, `ip`, util-linux,
unprivileged user, network, PID and mount namespaces. Use a disposable VM.
Official Linux archive and SHA-512 from the 1.6.1 updater manifest:

```sh
cd probes/agy
set -eu
d=$(mktemp -d)
trap 'rm -rf "$d"' EXIT
curl -fsSL https://storage.googleapis.com/antigravity-public/antigravity-cli/1.6.1-5833254750781440/linux-x64/cli_linux_x64.tar.gz -o "$d/cli.tgz"
echo "30b9f46b8d3574f6b264ea4599d98ef026e32b46e0bcb1605221d8e2796968adf7ab5e5fafefde73719bca5fc3cc481fdc2716061d0463c76961533e3ebcf2c0  $d/cli.tgz" | sha512sum -c -
tar xzf "$d/cli.tgz" -C "$d" antigravity
./run.sh "$d/antigravity" > "$d/trace"
grep '^PASS' "$d/trace"
# Or select cases: ./run.sh "$d/antigravity" held gate fail-both finish
```

`run.sh` builds the standalone driver, verifies the extracted CLI, clears the
environment and runs everything under `unshare -rn --pid --fork` with only
loopback. It masks `/home`, `/root`, `/run` and `/tmp`. Each CLI gets a new
temporary home and workspace, disabled updater, dummy key, no shared server
and a loopback fake Gemini. This is not full filesystem confinement. The fake
provider inspects requests independently. It counts tool-enabled inferences,
not title requests. No login, live model, SDK, Fleet server or billing tests.
