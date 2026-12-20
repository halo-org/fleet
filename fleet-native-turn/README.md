# Native turn driver spike

Scratch only. No server flag, credentials, external inference, or claim that either Claude Code or agy speaks this adapter protocol.

```sh
# Unix with /usr/bin/python3 (or FLEET_TEST_PYTHON set to an absolute interpreter path)
rustup target add wasm32-unknown-unknown
cargo test --locked -p fleet-native-turn
```

The integration tests build the host and tools WASM components (or use `FLEET_TEST_WASM`), create an in-memory transactional Fleet store, and run a Python subprocess in a fresh host directory. The only registered providers are local plugins. The double makes decisions from replies, not a sequence of generations supplied to Fleet.

## Where to split the loop

`fleet_core::run_with_driver` selects a `TurnDriver` after binding the role, before model lookup. `native:sim` is a routing label, not a registered model. Other selections still use `Models`. No store, wire, WIT, or existing caller changes. The branch deliberately experiments with a core API, not a proposal to stabilize it.

```text
Fleet consumes input, loads visible tools and opens the agent's workspace
  driver starts child with portable history
    child: initialize, tools/list, text, tools/call
  Yield(response with call, live process waiting on this RPC id)
Fleet commits response -> prepares call -> runs plugin -> commits result
  driver checks committed events and sends the matching MCP reply
    child: more calls ... or text, completion and clean exit
  Complete(response)
Fleet atomically appends response + Completed, parks and admits queued work
```

A yield is a **commit boundary**, not the end of a generation inferred from the absence of synchronous calls. Fleet, not the MCP server, executes the call. This preserves top-level call IDs, parameter binding, hidden-tool rules, retry preparation, plugin call scope, interrupts, tool-origin messages and durable results. Calling `Tools::execute` directly from a bridge wouldn't create that scope. Using nested tool access from a wrapper tool would require a driving call and hide the inner calls from the event log.

The process is owned by reconciliation, not a global agent-to-process map. Only a successful append can retain it. Append retries reuse the response and expected cursor. Conflicts discard the process and reload. Dropping the attempt kills the direct child; it cannot undo effects, kill arbitrary descendants, or prove a pending store operation rolled back.

## Adapter contract and loss

* The trusted double gets one private JSON bootstrap line on stdin. It then acts as an MCP client over the pipes: JSON-RPC 2.0 lines, a pinned `2025-06-18` handshake, `tools/list` and serial `tools/call`. Private `notifications/fleet/text` and `notifications/fleet/complete` stand in for native output events. This multiplexing is **not** a drop-in CLI transport. A real adapter needs a separate harness event/input channel and an MCP endpoint, e.g. a stdio shim with a private per-attempt connection. No listening socket here. Fleet's MCP plugin is a client of external tools, not this reverse bridge.
* The listing assigns short names within the snapshot. `_meta` preserves direct vs toolkit keys and async status. Only listed names are accepted. Use stable names before enabling cached listings. Transport IDs correlate replies, not durable operations. A Fleet ID is derived from the input cursor, avoiding existing IDs. A real harness may emit the same call through both event streams; correlate it, don't execute it twice.
* Each call commits buffered text and one `ToolCall` in a synthetic `ModelResponse`. This is a transcript, not the harness's actual generation grouping. Final text commits only on explicit completion, EOF and successful exit. No live previews, native built-in tool trace, reasoning, cost accounting or native compaction. Usage is zero for the simulator. On switching back, that can suppress threshold-based compaction until the next model reports usage; a context overflow must fall back to model error recovery. A built-in operation observed only in a trace must not be turned into an executable Fleet call.
* The store keeps actual tool outputs. The MCP view maps text, object structured content, `isError` and attachment references (not bytes or access grants); non-object structured data becomes text. No output schema in `ModelTool`. RPC validation errors aren't tool calls. Provider and storage failures are not `isError` replies.
* Matching detach outputs can satisfy a pending request. An async call can get a started acknowledgement rather than a fabricated final result. Late results re-enter through history. Fleet still schedules suspension, interrupts and background work; the double tests synchronous tools, not a concurrent MCP/task protocol. No streaming progress, cancellation RPC, approvals or parallel request support.

## Replay and failure boundaries

The driver receives the full committed log, newest first. Cold start reverses it and projects messages, readable assistant output, tool identities, arguments, results, detaches and turn boundaries. It skips compactions in favor of original events and excludes opaque reasoning, continuations and provider payloads. It never edits the stored history. The live path reuses the child only for the expected call/reply suffix, unchanged context and identical workspace binding. Steering, an unrelated async result arriving during a synchronous call, or a detach immediately followed by its result all force cold replay. This sacrifices native state rather than omitting a committed event: the live MCP reply alone cannot deliver the other activity. Suspension or a stall (even from a background tool) can also drop the process. Full scans on every step are expensive; no bounded context or cache policy here.

The double understands replay explicitly. Tests cover a queued follow-up; malformed framing; interruption; a rejected host path; an unsuccessful exit **after** a committed write followed by manual resume in a fresh runtime; and a previously prepared write from another provider. In the latter case the actual file plugin refuses an unsafe retry and the child sees the error, then reads the existing file. A completed write isn't executed merely to rebuild history. This is **not exactly-once**: a real CLI can request the same effect as a new call. An MCP request ID isn't a cross-process idempotency key. Native session resume would need an identity and a verified Fleet cursor, plus a strategy for missing or divergent state. Without reliable rehydration, stop for human recovery rather than silently start an empty session.

Driver errors, including timeouts (30 seconds per process step), use Fleet's existing recoverable stall and model-error label. This is conservative experiment policy, not a classification of every process error as permanent. No failed turn is invented. Fleet's own tool retry and stall semantics still apply. The child is trusted: the frame cap isn't a total resource budget, and clearing its environment is **not isolation**.

## Placement and plugins

The harness runs natively beside Fleet. The test gives both driver and tools the same `AgentWorkspaces` factory. It opens the actual `host:default` binding, with an operator-approved absolute cwd mounted at the same host and guest path. The child sees a file written by a WASM tool. Reject directory views, other providers and mismatched paths rather than silently running in Fleet's cwd. This assumes trusted mounts and a stable mapping, not a confinement guarantee. The native child has host authority outside plugin grants.

For remote or sandbox workspaces, prefer keeping a tools-only CLI outside and disabling its built-ins if supported. Otherwise co-locate the CLI and an authenticated bridge in the environment. `WorkspaceAccess::exec` takes finite stdin and returns captured output on completion; it cannot conduct this interactive exchange. A guest path is not a host path. The experiment does not add remote process control, manage workspace release leases, or enforce built-in restrictions.

Existing WASM tools work unchanged. A pluggable harness is a separate question: a **trusted native adapter** can implement this trait. A WASM adapter could investigate private workers and process grants, but today's provider exports don't include a turn driver, and workers don't inherit per-call authority. Keep tool dispatch in Fleet. Nothing here enables loading a driver via the plugin registry.

## Versus `Models`

Keep `Models` for request/response providers. It already has streaming previews, continuations, context repair, compaction, WASM registration and the product's task-message projection. One `generate` has one final response; waiting inside it for a Fleet-executed call would deadlock because the runtime hasn't committed the call yet. A models adapter can instead end each generation at a synchronous request and rendezvous on the next generation. It must then own process lookup, cleanup and cursor correlation outside the stream, and async-only output normally completes the turn. This experiment makes that rendezvous explicit, can continue after async-only output, and ties cleanup to reconciliation. It still reuses model-shaped context, responses and stall reasons, bypasses `TaskModels`, and needs a fallback models provider. It is not a second scheduler.

Before adopting a core port, test a real CLI's ability to accept replay, correlate MCP calls with its trace, suppress native side effects and signal definitive completion. Those constraints matter more than whether the trait is called a driver. If a CLI only provides an opaque, non-replayable session, delegation as a separate task may be more honest than claiming a portable Fleet turn.
