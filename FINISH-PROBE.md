# Withdrawable turn end: scratch comparison

Run `cargo test -p fleet finish_probe` with the prerequisites below. Rebuild Wasm fixtures first if pointing `FLEET_TEST_WASM` at prebuilt binaries. The original notes below describe the parent commit, not the storage on this branch.

**Pick `request-turn-end(key) -> token` and `withdraw-turn-end(token)` if one nested invocation must undo another's request.** This is like self-send/withdraw, not a real message. A plugin can return the token through ordinary data for explicit delegation. There is no JS magic, name matching by the host, task handle, wrapper forwarding requirement or scheduler change. Code Mode here has no tool-calls grant. The fixture has it. Like the earlier probe this borrows a broad grant; consider narrower authority before shipping.

- Store one ticket per (agent, outer driver, complete path of generation/key pairs, local request key). An exact retry returns the same random token even if retired. To re-arm, issue with a fresh key. A caller's own checkpoint doesn't reset its local keys. Forgetting and reusing a **child** key creates a distinct path, not a revocation.
- Any granted invocation under that driver with the token may retire it. No separate withdraw key or read/list API. Repeats succeed, foreign/unknown tokens conflict. Keep tombstones while open. If a plugin loses the token and its issuing path, it loses the ability to withdraw. Do not casually expose tokens.
- Each operation commits independently. Sample `any live` in the transaction accepting the outer result, only for non-error, foreground, not interrupted. Close access and discard the ledger; the probe retains count and eligibility for assertions only. No inference suppressed.

## What actually ran

- `Promise.all`: two same-name setters followed by one clear left zero. Different names left one. Same local request key in two siblings gave different tokens; two withdrawals of one left one. A sibling withdrew a token returned through nested `execute`. Foreign-driver use conflicted (live via store, later turn via Wasm). Resolved access closed.
- `set-turn-end(key,name,bool)` uses driver-wide names but invocation-local operation receipts. Exact replays do not rewrite; changed arguments conflict. This works for intentionally shared switches, not independent requests. Opposite writes race by commit order. Namespacing the name by invocation prevents accidental clears but also deliberate sibling withdrawal.
- Forced provider error after both withdrawals, before child output. On retry the plugin replayed only the original positive operations: zero active. Separate registry stall and Fleet reopen over the same memory store: revoked grant, cached request/withdraw and named writes, one live survivor, fresh request denied. Checkpoint/forget/reuse returned a fresh token; the old one still withdrew just the old request.
- Active but ineligible: errored outer call, interruption, async and outer detach. Caught leaf failure **can still qualify**. These are eager effects, not transactions on successful leaf output. A dropped attempt can leave a request behind.

## Smaller options and limits

If only the issuer needs withdrawal, retire by invocation-local key instead of passing a token. If withdrawal isn't needed, keep only the sticky bit. A raw boolean lets one sibling undo everyone. A counter double-counts retries. Rescanning child results loses forgotten effects. One implicit token per invocation works only if it can never re-arm or own two requests.

Not tested: disk/process crash, competing attempts, resource exhaustion, scheduling/steering precedence or suppression. The private ledger rewrites the full driver record and scans tokens without a budget. Bound it before shipping. Denial handling in the fixture matches a diagnostic because the WIT groups denial with storage errors; don't use that as a contract.

---

# Parent probe: finish this turn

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
