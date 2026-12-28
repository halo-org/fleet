# Finish this turn: transport experiment only

`cargo test -p fleet finish_probe` uses the usual sandbox Wasm fixtures, including QuickJS. Build with the wasm32-unknown-unknown target, clang and llvm-ar, and with dependencies fetched (sandbox builds offline). Rebuild any prebuilt `FLEET_TEST_WASM` fixtures: the tools ABI changed.

The test worker requests completion either by calling `tool-calls.finish-turn()` or by emitting a terminal `finish(output)` event. The latter is promoted by the Wasm host after validation only for non-error output. Both use the existing tool calls grant for the experiment. Neither the host nor Code Mode recognizes any tool name or payload. JavaScript receives normal results.

Both paths record the request on the outermost driving call. A synthetic task handle is **only a measuring instrument**: durable with the store, observable after resolution, but user-visible, forgeable, potentially conflicting and changes revisions. No scheduler consumes it. No inference is actually suppressed. Do not ship either the encoding or this WIT change as-is.

## Findings

- Direct calls, hidden aliases, nested execute and concurrent requests all work. The request stays with one driver. Nested detach is ignored; actual outer detach still permits a late request. The scheduler must check eligibility at resolution, not at request time.
- An eager request can survive a failed requester whose error JS catches. The result variant avoids this. A successful leaf followed by an uncaught exception still leaves a request with an errored driver. Catching an intermediate wrapper failure allows the outer call to succeed, with that same request. This is a driving-call effect, not rollback up the call tree.
- The fixture translates a denied explicit request to a catchable error output. Denied automatic promotion instead fails execution (provider error). Real storage failures must propagate, not become ordinary results.
- A registry failure bypasses JS catch and stalls. Reopening Fleet on the same memory store, repairing the registry and revoking the requesting grant yields two cached successes then one fresh denial. A checkpoint forgetting a successful child receipt also leaves the request intact. Attempt-local flags and rescanning surviving receipts are insufficient.

## Suggested contract

One instruction on a successful terminal result. Host ORs it onto the driver **atomically with accepting the winning result**. The prototype writes before nested receipt completion, so a crash, dropped future or competing attempt can leave a false positive. No wrapper forwarding, no model-visible metadata. Count committed effects, even if the script discards the value. Only successful foreground driver resolution qualifies. Ignore interrupted, async and detached drivers; never label a later turn. Drain other foreground calls normally, then skip the next inference for this turn. Do not suppress recovery, discard pending input, cancel siblings or change presentation. Sibling errors and intervening steering need explicit precedence; prefer keeping the opportunity to respond. This branch tests transport, not those scheduling decisions.
