# One bound workspace, two ways to acquire it

**Unify the operations, not the grants.** A CLI model gets a private home, not a way to pick a machine. A tool gets the acting agent's workspace, not a way to borrow the model's login. Both need the same operations once the host has chosen a destination. Running arbitrary commands is already strong authority over everything in that environment. An allowlist for a CLI is not a substitute for choosing the right environment.

This is an incompatible exploration on top of `3bf1e09`, not a deployable upgrade. It replaces the approach in [the earlier probe](https://github.com/halo-org/fleet/tree/6ad3ab3/fleet/tests/provider_environments). No core or scheduling changes. The Rust ports, WIT, host bridge, agent tools, tool store and workspace plugins are real changes. **Private provider registration is a test host**, not a new setting in Fleet. No live credentials, HTTP access to Sprites, CLI login or VM creation.

## Boundary

| Question | Agent tool | Private CLI provider |
| --- | --- | --- |
| Who acts? | Original calling agent, even through a parent reference | Host-authenticated configured provider, not the prompting agent or compiled plugin |
| Who selects the destination? | Host loads roles, parameters and authorized resolver results | Admin selects one trusted concrete publication; host allocates an ID |
| What persists? | Ordinary ID (default: subject's ID), role config and optional view; one invocation can pin a selection | Private ID for this provider in this Fleet store, backend scope and approval. No role config or view |
| Who owns cleanup? | Existing agent release policy for direct roles without explicit IDs; not borrowers, explicit IDs or resolver results | Explicit admin purge of a detached slot, never agent settlement, close, deletion or handle drop |

* [Kit backend](../../../fleet-kit/src/workspaces.rs) and [WIT](../../../fleet-wasm/wit/types.wit): target is `workspace(id)` or `private(id)` within a concrete workspace. Actor is `agent(id)` or `provider(name)`. The key is backend resource scope + workspace + target, **not** actor, role, directory, plugin or edit version. A provider name is for attribution, not proof of ownership. The host controls assignment. An ID is not a bearer token. `Workspaces` is a trusted backend port with lifecycle operations, not the interface granted to a guest. Direct native callers of that port are trusted too.
* [Resolution](../../../fleet-workspaces/src/lib.rs): `AgentWorkspaces` keeps live resolution, subject-cycle detection, access-scoped agent lookups, parameter evaluation and inside-out directory composition. A resolver may return an agent reference or **only an ordinary** `(configured, id)`. It cannot select a private target, set the actor or transfer release authority. The final backend must be in the tool's namespace snapshot. Resolver plugins and role writers are trusted to select ordinary configurations, including named sprites and declared connection refs. This does not add a new ACL among ordinary workspaces. Relative directories are views, not sandboxes.
* `ProviderWorkspace` needs only `Workspaces`, never agents, roles or `WorkspaceResolvers`. No role, model input, environment JSON or consumer config is merged. The same opaque `Binding` implements [BoundWorkspace](../../../fleet-kit/src/workspace_access.rs) for both. The consumer can neither construct the implementation's binding nor submit a new context on a subsequent operation.
* [Consumer WIT](../../../fleet-wasm/wit/workspace-access.wit) imports `open()` returning a resource with `read/write/exec/cancel`. The [host](../../../fleet-wasm/src/wasm_workspace_access.rs) stores the view in that store's resource table; methods borrow it. A raw handle is not portable between stores. Dropping it releases the local reference, not the VM or remote process. There is no guest-supplied name, purpose, directory, ID, config, enumeration or release. `WasmState::new` starts without an active session. Tool execution gets agent access; private access is injected only in `generate`, not model get/compact, tools, setup, credentials, resolvers or workers. The two grants are mutually exclusive in this prototype. If a component needs both entry points, configure two providers, not a guest switch.

## Recovery is not serializing a capability

The old Bash checkpoint contained a guest-writable workspace name, config, ID and view. Checking just the acting agent would not prove that any of them were authorized. Replacing it with a Wasmtime handle would not work either: interrupt and retry use fresh stores. Re-resolving after a role change could cancel on the wrong machine.

For operations needing continuity there is **one optional tool-only entrance**, `open-pinned()`. The [host pin](../../../fleet-store/src/tool_access.rs) uses the driving agent/call and nested generation/key path, with a null suffix no guest key can produce. First write wins, conflicts fail, and the pin shares the scope's byte budget and cleanup without advancing the guest checkpoint generation. It stores only the ordinary selection and view; the actor comes from the current invocation. A repeated open uses the pin and the current restricted backend snapshot, without provisioning. Interruption cannot mint a pin or do a live open. Bash checkpoints just whether it pinned and the log path. File edits and skill copies retain one live binding, not a durable pin. [Tests](../../../fleet-wasm/tests/subagents.rs) remove the role workspace before retry and interruption; [store tests](../../../fleet-store/tests/tool_access.rs) cover nested forget, conflict and guest checkpoint isolation.

This pins a *logical* ordinary destination, not a historical backend implementation or account. Removing the backend grant prevents dispatch; replacing a backend under the same authorized name can still change the physical destination. A pin intentionally outlives role edits for the invocation. It is a full view, including on interrupt, not cancel-only. First provision and pin creation are not atomic: a lost race can provision before the conflicting pin is rejected. With legacy pending Bash checkpoints there is no authenticated binding to recover. Retry and interrupt report interruption with any saved log path, without replay or cancellation. The old program may still run. Drain before migrating or retain a separately isolated legacy host until those calls finish. Never promote old guest bytes to a pin.

## Sprites: check both directions

[Destination selection](../../../fleet-plugin-sprites/src/workspaces.rs) runs in the backend, not only at role evaluation or `open`. The same validation covers direct read/write/exec, cancellation and release, including aliases registered against the same account. Unsafe retries can fail earlier without effects.

| Target | Physical name | Configuration and release |
| --- | --- | --- |
| Ordinary | `fleet-<32 hex>` | Ordinary role settings; delete the managed sprite |
| Shared by explicit name | Valid name outside both generated spaces | Ordinary settings; remove only that ID's worktrees/markers |
| Private | `fleet-p-<32 hex>` | Provider actor and exactly `{}`; delete the managed sprite |

[Config parsing](../../../fleet-plugin-sprites/src/config.rs) rejects explicit `fleet-p-*` and exact generated ordinary names. Rejecting ordinary generated names too is a separate, intentionally stricter cleanup rule: a shared alias must not silently lose its VM when the ordinary owner is released. This breaks sharing a managed sprite by name. Migrate such roles and clean up old worktrees before rollout. No reserved numeric range. Private routing does **not** set `config.sprite`: that would invoke shared cleanup. A credential reference, setup, repo, even an empty `env` override is invalid on a private request. Command environment values remain literal strings. The credential for the Sprites API stays with the backend. The local host and sandbox reject private requests; distinct directory or ID does not imply isolation.

This protects against consumers using the upgraded Fleet path, **not** other holders of an organization key, old components or ambient VM/control-plane access. Inventory and resolve existing generated-name conflicts first: the existing create path accepts an existing VM. Upgrade all aliases together or use a separate account. Audit network reachability, control sockets and credentials available inside the VM. Treat private IDs and paths as potentially observable in diagnostics, not secrets.

## Approval and lifetime

The [test catalog](host.rs) models one published backend at a time. Proposed product input, separate from the existing tool `workspaces` list:

```json
{
  "capabilities": {
    "environment": { "provider": "dev", "version": "7" }
  }
}
```

1. Preview can signal need, not confer authority. Select a trusted, reviewed, concrete provider. [The probe](sprites.rs) builds a fresh one-provider registry from a publication, rejects a resolver at the selected name and requires `fleet.private-environments: true` in metadata. Self-description is **not trust**. Cloning the live registry would silently follow subsequent `insert`s. Reject self-grants, unverified scopes and dependency cycles. No provisioning in preview, validation, connection enumeration or publication.
2. One random full-width ID per approved consumer. Share across models, callers and turns of that provider, not across configured providers of the same plugin. Use different providers for different accounts. Treat code upgrades as access to prior login state. Same plugin, target and verified scope can keep the ID after explicit reapproval. A new generation invalidates old openers. Changed plugin, target, scope, revocation or deletion detaches the old ID. Never reuse on recreation. Stale approval blocks open.
3. A lease covers open through resource drop. The probe reports busy on mutation during a borrow. This deliberately coarse lock is not a production revocation protocol. Stop admission per slot, drain or explicitly terminate holders, then replace; never hold the registry write lock across backend I/O. A stuck guest can prevent drain. Dropping a future does not roll back creation, commands or deletion.
4. Revocation is not erasure. Detached records retain cost and login risk. Explicit purge confirms the current publication in the original scope and calls `release` without open. Retain failures for retry/manual cleanup. No purge of an active slot. Prefer purge before retiring a backend.
5. **Missing for shipping:** persist active and detached records atomically with provider writes, deletes and multi-provider upgrades in [ProviderStore](../../src/provider_store.rs); activate only on publication and keep no-op writes idempotent. The test uses JSON snapshots, not crash-safe transactions. Persist a backend incarnation and verify account namespace, component trust and credential generation on use and cleanup. The probe's scope is a trusted fixture. A name/version or a frozen registry does not pin a rotating credential or prove the Sprites organization. Suspend if unverifiable. Add explicit admin consent, cost, recovery, login/logout and purge flows. A worker would need its own post-publication admission and drain; workers reachable from preview must not inherit this grant.

## Minimal change versus clean break

* **Smallest safe intermediate:** keep the old consumer ABI *only for ordinary agents*. Give providers a second implicit opener or exec import. Still change every eligible backend to distinguish private targets and reject reserved names, and gate rollout across aliases. Old agent bindings remain forgeable among ordinary environments. Two operation surfaces and two future streaming bridges are the price. A host-only prefix check, fabricated agent, passing `sprite` as config or wrapping the local process capability does not solve reverse access or cleanup.
* **This branch:** break both sides once. One host-minted resource and one backend interface; two selection policies. Keep resolver output deliberately narrower than backend input. The cost is rebuilding components, migrating pending calls and keeping pins. This changes the experimental `0.0.0` WIT in place; version incompatible interfaces for a staged rollout. The split target/actor makes mismatches testable and attribution explicit. If only these two pairs will ever be valid, a single tagged request carrying ordinary `(id, actor, config)` or private `(id, owner)` would eliminate invalid combinations. Keep the target projection independent for locks and cleanup either way.
* **Next transport step, not implemented here:** put nonbuffering file and child operations on the same bound view. Carry the lease through the last stream/child, not just until spawn returns. Keep a command identity for recovery separate from any ephemeral process handle. Make bounded capture, timeout, head/tail omission, log collection and one-shot `exec` adapters above that layer. Do not put provider-specific pipes, HTTP or scheduling in core. Today's backend WIT still copies buffers and waits for completion. The view consumes owned writes/commands to avoid another payload clone. This proves ownership, not duplex support, cancellation of a live CLI, backpressure or a viable streaming Sprites transport.

## Repeat offline

With the target installed and dependencies cached, `cargo test --locked -p fleet --test unified_workspaces` builds its own components if `FLEET_TEST_WASM` is unset. To share them across tests:

```sh
rustup target add wasm32-unknown-unknown
cargo build --locked --target wasm32-unknown-unknown --config profile.dev.opt-level=1 \
  -p fleet-wasm-test-worker -p fleet-plugin-sprites -p fleet-plugin-host \
  -p fleet-plugin-agents -p fleet-plugin-tools
export FLEET_TEST_WASM=$PWD/target/wasm32-unknown-unknown/debug
cargo test --locked -p fleet --test unified_workspaces
cargo test --locked -p fleet-wasm --test subagents
cargo test --locked -p fleet-workspaces -p fleet-plugin-sprites
cargo test --locked -p fleet-store --features tool-access --test tool_access
```

[Model fixture](../../../fleet-wasm/tests/worker/src/lib.rs) → WIT resource → grant → shared Rust binding → [recording backend](fake.rs) succeeds for all four operations across two callers. [Signed-out probe](sprites.rs) exercises the same route through the real Sprites component up to credential lookup, plus direct backend rejection checks. No HTTP capability or real secrets. It does not demonstrate successful remote provisioning or deletion.
