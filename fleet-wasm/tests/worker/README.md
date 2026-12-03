# Worker test component

This fixture exports an ordinary prompt provider and a private worker from the
same component. Fresh prompt calls exchange bytes with a persistent echo worker.
It also exercises startup failure and shutdown of a CPU-bound worker.

Its tools export lists the names in the config's `tools` array and the toolkits
in its `toolkits` object, which maps each toolkit's name to its aliases and tool
names. Each tool's description counts the lists so far, which the `tools` worker
counts. The config's `max_age_ms` is the list's maximum age in milliseconds, and
lists after the first `fail_after` fail. Executing a tool, or asking for its
interrupted output, returns the tool name, config and definition it received as
JSON text.

Its setup export describes a write-only `token` property. Its requirements
name workers, and credentials when the config has a `token`. A `requirements`
property selects a rejection (`invalid`), a worker connection (`workers`), a
call that never returns (`slow`), a call that computes forever without awaiting
(`spin`), an invalid origin (`origin`) or registry read access (`registry`).
With an `account` property, it declares an `account` connection that signs in
with an API key. With a `spin` property, describing connections computes forever.

Run the host tests from the repository root:

```sh
cargo test -p fleet-wasm wasm_workers
cargo test -p fleet-wasm --test setup
```

The tests build this fixture offline in `target/worker-fixture` and load the module
directly. Install the `wasm32-unknown-unknown` Rust target and ensure its linker
is available. Fetch workspace dependencies before running offline.
