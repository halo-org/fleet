# Worker test component

This fixture exports an ordinary prompt provider and a private worker from the
same component. Fresh prompt calls exchange bytes with a persistent echo worker.
It also exercises startup failure and shutdown of a CPU-bound worker.
See [native sign-in](LOGIN.md) for the separate login export and offline tests.

`cargo test --offline --locked -p fleet-wasm --lib reconnect_to_worker_owned_child`
uses Linux `/proc` and grants only `/bin/sh -c` with the exact `challenge.sh` script.
With `interactive_seconds`, the prompt name selects a one-shot worker. `start`
returns `challenge:PID`. The worker waits for client closure before accepting
`reply:PID` on another connection. Only that child can return `accepted:PID`.
The test checks wrong-key and stale replies and PID disappearance on success,
expiry (2 seconds instead of 10) and provider replacement. Keys and PIDs are
not authorization. No credentials or workspace backend are involved.

Its tools export lists the names in the config's `tools` array and the toolkits
in its `toolkits` object, which maps each toolkit's name to its aliases and tool
names. Each tool's description counts the lists so far, which the `tools` worker
counts. The config's `max_age_ms` is the list's maximum age in milliseconds, and
lists after the first `fail_after` fail. Executing a tool, or asking for its
interrupted output, returns the tool name, config and definition it received as
JSON text. Five tools behave differently when executed. `image` creates an
image and returns it. `detach` continues in the background with the checkpoint
`task <call ID>` and runs until it is interrupted. `suspend` suspends until its
input's `until` with the checkpoint `wake <call ID>`, repeats the
suspension on retry and on wake returns `Woke from <checkpoint>.`. Interruption with a checkpoint returns
`Stopped <checkpoint>.`. `compose` runs the `steps` of its input
through tool access, each `{"list": null}`, `{"call": [key, tool, input]}` with
a tool alias or a toolkit and alias pair, `{"state": null}`, `{"save": state}` or
`{"checkpoint": [state, keys]}`. It returns a JSON array with the result or
error kind of each step, followed by the images that calls returned. `message`
runs the `steps` of its input through the agents interface, each
`{"send": [key, text]}` to the calling agent, or `{"edit": [key, send, text]}`
or `{"withdraw": [key, send]}` of the message from the `send` step with that
index among sends. It returns a JSON array with the message ID, `null` or error
kind of each step.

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
