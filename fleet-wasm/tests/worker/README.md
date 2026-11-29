# Worker test component

This fixture exports an ordinary prompt provider and a private worker from the
same component. Fresh prompt calls exchange bytes with a persistent echo worker.
It also exercises startup failure and shutdown of a CPU-bound worker.

Its setup export describes a write-only `token` property. Its requirements
name workers, and credentials when the config has a `token`. A `requirements`
property selects a rejection (`invalid`), a worker connection (`workers`), a
call that never returns (`slow`), an invalid origin (`origin`) or registry read
access (`registry`).

Run the host tests from the repository root:

```sh
cargo test -p fleet-wasm wasm_workers
cargo test -p fleet-wasm --test setup
```

The tests build this fixture offline in `target/worker-fixture` and load the module
directly. Install the `wasm32-unknown-unknown` Rust target and ensure its linker
is available. Fetch workspace dependencies before running offline.
