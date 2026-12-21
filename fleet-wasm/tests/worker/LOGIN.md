# Native sign-in with a Fleet worker

**One optional export, one key per configured provider, one child per active attempt.**
This is a Linux test component and test-only host binding, not a Fleet endpoint.
It combines the sign-in lifecycle in `scratch/native-sign-in-ae49d938` with the
pipe experiment in `explore/provider-step` on `scratch/worker-reconnect-17b6f0ab`.
No helper, socket, agent, terminal, new process capability or Fleet-managed token.

[The proposed contract](login/login.wit) is separate from declarative Connections.
`start` reserves the slot or returns `busy`. `status` recovers the current snapshot
across fresh guest calls, including after losing a response. `answer(id, code)`
consumes the reply slot before writing one bounded line to the original stdin.
`cancel(id)` requests termination, not logout. Poll for the result; don't retry a
mutation on transport failure. A random attempt ID fences old replies, not readers.
A terminal snapshot has no challenge. A new start replaces it. After two idle
seconds the fixture retires (polling extends this window). This is a test timeout,
not policy. **No attempt does not mean signed out.** Verify before trying again.

[The worker](src/component/login.rs) serializes requests, monitors both pipes,
child exit and a deadline independently of clients, and waits for process-group
cleanup before publishing a terminal result. A page reload retains the challenge.
Provider replacement or runtime restart loses the exchange. Stop admission and
await shutdown before reusing the home. `WasmRegistry::insert` alone does not do
that: it returns the old provider, and existing clones can still call it.

## Reproduce offline

From the repository root after installing the Rust `wasm32-unknown-unknown`
target and fetching dependencies. Linux user/network namespaces and `ip` required.

```sh
unshare -rn sh -ec 'ip link set lo up; cargo test --offline --locked -p fleet-wasm --lib wasm_workers'
```

[Host tests](../../src/wasm_workers/tests/login.rs) configure the same component
twice with distinct temporary homes and exact command grants. The single shell
fixture accepts only a synthetic reply naming its own PID. Tests race starts and
replies, check separation, cancellation, failure, abandonment, idle retirement,
replacement and a fresh registry/runtime. They check `/proc` and a private marker,
not just response strings. No real account or code.

Optional **prompt only**: use the test executable printed by Cargo above and
the unmodified `claude` binary from `@anthropic-ai/claude-agent-sdk-linux-x64@0.3.353`.
The ignored test must only run via this script:

```sh
sh fleet-wasm/tests/worker/isolated-prompt.sh target/debug/deps/fleet_wasm-HASH /absolute/path/to/claude
```

The script clears the environment, creates a disposable home and runs `unshare -rn`
with only loopback up. The child has just `HOME` and runs `auth login` with pipes.
The adapter cancels at the first paste prompt, checking for a Claude HTTPS link
without returning or logging it. It never exposes a reply slot or writes a code.

## Limits

* The test-only host reuses the fixture's existing pre-instantiation. Production
  would discover this export independently and gate reads and writes by admin,
  provider version and approved plugin/environment incarnation. Keep challenges
  and answers out of logs, caches, event history and agent interfaces.
* Exact command grants and temporary homes are not isolation. The plugin is trusted;
  grants constrain environment names, not values. No remote runner, cloud, or hard
  host-crash cleanup was tested. A buffered remote exec still needs a live channel
  and ownership/expiry guarantees. A production reload must fence overlapping owners.
* Only the fake CLI completed. Its exit status and marker are not evidence of a
  usable account. Verify login independently from the CLI's private state after
  completion or interruption. Persistence, revocation, refresh, real callbacks,
  provider-specific parsing and access policy remain open.
