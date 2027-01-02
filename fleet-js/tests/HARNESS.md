# Where should a worker operation live?

Run `cargo test --locked -p fleet-js --test harness -- --nocapture`.
This scratch probe is based on PR #175, not the main branch. It uses real
`fleet-js` programs, async scheduling and snapshot restoration. The host,
worker responses, nested effects, caller identity and grant checks are mocks.
The first-64 pending admission rule models `fleet-plugin-codemode/src/script.rs`;
this does not run the plugin. `tools.lookup` stands for an existing private
parent tool such as a restricted record read. No actual credentials are used.

Each worker needs one private lookup midway through drafting. Every eighth
result causes a reviewer to be spawned, consulted and stopped. The root script
sends itself a summary. Three placements of the lookup:

- `turn`: children return JSON instructions as final text. Parent validates,
  looks up by the child's assigned identity and starts another child turn.
  No delegated tools. Requires a cooperative model; changes turn structure.
- `callback`: children stay in a turn waiting for a request to be serviced on
  the live parent VM. `receive` and `reply` are hypothetical. The listener
  starts first. With 64 children waiting, resolving `receive` leaves 64 blocked
  turns ahead of `lookup`; no effect can progress. Limiting the window to 16
  works for this graph, not a general guarantee.
- `bound`: a fresh, separate interpreter with a single bound operation for
  the worker. No ambient parent runtime access. This makes the operation
  independent of the parent's pending slots. The mock has no global resource
  limit, sandbox, durable operation receipt, or real cross-agent delegation.

At eight workers, save and restore the parent VM before and after every host
resolution. The host remains in memory. At 64, compare two concurrency windows.
These are deterministic counterexamples, **not** cost, model quality or
throughput measurements. Extra turns do not imply extra inference versus a
normal model tool call. Real plugin pool limits, external effects, cancellation
and replay still require host-level handling. No code here changes Fleet.
