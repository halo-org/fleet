# One bound workspace, two ways to acquire it

**Unify the operations, not the grants.** A CLI model gets a private home, not a way to pick a machine. A tool gets the acting agent's workspace, not a way to borrow the model's login. Both need the same operations once the host has chosen a destination. Running arbitrary commands is already strong authority over everything in that environment. An allowlist for a CLI is not a substitute for choosing the right environment.

This is an incompatible exploration on top of `3bf1e09`, not a deployable upgrade. It replaces the approach in [the earlier probe](https://github.com/halo-org/fleet/tree/6ad3ab3/fleet/tests/provider_environments). No core or scheduling changes. The Rust ports, WIT, host bridge, agent tools, tool store and workspace plugins are real changes. Private registration now runs through the Fleet binary, including the provider and credential stores. No live credentials, HTTP access to Sprites, CLI login or VM creation.

## Boundary

| Question | Agent tool | Private CLI provider |
| --- | --- | --- |
| Who acts? | Original calling agent, even through a parent reference | Host-authenticated configured provider, not the prompting agent or compiled plugin |
| Who selects the destination? | Host loads roles, parameters and authorized resolver results | Admin selects one trusted concrete publication; host allocates an ID |
| What persists? | Ordinary ID (default: subject's ID), role config and optional view; one invocation can pin a selection | Private ID for this provider in this Fleet store, backend scope and approval. No role config or view |
| Who owns cleanup? | Existing agent release policy for direct roles without explicit IDs; not borrowers, explicit IDs or resolver results | Delete the owning provider, never agent settlement, agent deletion or handle drop |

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

This replaces the parallel test catalog in `29d559c`. One `capabilities.workspaces` choice, no `private` flag. Existing arrays such as `["dev", "parent"]` restrict ordinary role resolution. An object instead grants the configured model provider its own environment on `dev:default`:

```json
{
  "plugin": "cli",
  "capabilities": {
    "workspaces": {
      "provider": "dev",
      "version": "7",
      "sha256": "<reviewed backend component SHA-256>",
      "consumer_sha256": "<reviewed cli component SHA-256>"
    }
  }
}
```

The writer is an **administrator**, including a provider granted registry write. Review both binaries, configuration and account, not just metadata. Use `GET /providers` for the backend version, `GET /plugins` for pinned digests, or hash a local file. A plugin upgrade need not bump its providers' versions. Conversely a provider edit need not change code. Neither is a workspace ID.

* [Admission](../../src/providers/workspaces.rs): require a published, credentialed leaf with no role or backend grant and no parked homes. No self, chains or cycles. Check concrete metadata without authority, reject resolver collisions, and require `fleet.private-connection` naming an API key. This is a promise by reviewed code: the key determines the resource namespace, independent of other settings, and every remote operation uses that connection. The private instance gets only the backend's allowed HTTP origins and that key, never a workspace import grant, workers or process access. It cannot recurse even if its component also exports models. The grant is unavailable in sandbox mode.
* [Persistence](../../src/provider_store.rs): `PUT /providers` and plugin replacements atomically store a random 128-bit ID and account check per owner/backend pair **with** the provider. No second database, externally supplied ID, new agent, or detached records. Provision only on generation's first open. No-op writes do not reapprove. Preserve the provider's identity on config edits and explicitly reviewed code upgrades; changing its plugin name requires deletion first. Grant removal or selecting another backend parks the old home. Return to it by reapproving that backend. `workspace_backends` lists retained names, not IDs, keys or key verifiers. Retained VMs can still cost money and hold credentials.
* [Publication](../../src/providers.rs): check the existing consumer credential scope's publication identity, backend version and both byte digests under the provider write lock. Reserve the existing workspace lock before releasing the write lock. Already admitted bindings stay on their snapshot, not a replacement; retiring the backend can make later credential reads fail. No lock on the registry or provider writer during provisioning, commands or remote release. `loaded` means published, not that a stale grant can open. After editing the backend or upgrading code, reapprove the reviewed versions via consumer PUT. Publish a backend upgrade before changing a grant to it in the same plugin family. Existing grants do not authorize new bytes. This does not limit the privileges of the normal backend instance; upgrading it already entrusts that code with backend credentials.
* [Account](../../src/authentication.rs): `dev:sprites` identifies a connection, **not** a verified organization. Pin the exact high-entropy API key current at approval with a per-home salted digest in the owner-only database. No copy of the key. Check on every credential fetch including release, not only at open. Sign-out or a different key blocks access; restoring the exact key recovers it. Use another backend provider for another account, and a different consumer provider for a different CLI identity. No OAuth refresh, human password, hot key migration or detection of server-side reassignment of the same key. An organization identity verified by the backend would be needed for safe rotation. Fleet cannot recognize an account change inside the CLI or revoke a key already returned to an in-flight request.
* **DELETE is destructive, not eviction.** Reject backend removal, plugin substitution or loss of the required connection while referenced. Owner DELETE checks the owner version and reserves every home against active borrows. It checks each currently published backend's plugin name, leaf policy, private metadata, connection and exact key **before** retiring anything (409 on conflict). Release uses the current trusted implementation, not the consumer's permission to reopen a VM. This lets a parked home be deleted after an edit or upgrade without briefly restoring access. It relies on the backend preserving identity across versions. Upgrade only to trusted compatible code.
* Fleet durably marks deletion pending, unpublishes the owner and calls idempotent release for each home without opening. Only then remove credentials and the record. After a remote failure (502) or crash retry DELETE with the original version. Pending owners cannot reload or reopen, but other providers can upgrade and the administrator can repair a backend. There is no automatic sweeper, unsafe forget or force-adopt path. Lost keys or deleted external accounts can block cleanup indefinitely. Keep a backup and delete owners before decommissioning backends. No rollback of remote operations or guarantee a previously dispatched create cannot finish late.
* Scratch constraints: admission waits for other provider edits, including their guest description calls. The metadata probes on grant and delete use that same serialization. No external client was migrated or checked against the object form of `workspaces`. Do not downgrade with homes in storage: older versions do not understand their records.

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
cargo test --locked -p fleet --bin fleet private_workspaces
cargo test --locked -p fleet-wasm --test subagents
cargo test --locked -p fleet-workspaces -p fleet-plugin-sprites
cargo test --locked -p fleet-store --features tool-access --test tool_access
```

[Model fixture](../../../fleet-wasm/tests/worker/src/lib.rs) → WIT resource → grant → shared Rust binding → [recording backend](fake.rs) succeeds for all four operations across two callers. [Signed-out probe](sprites.rs) exercises the same route through the real Sprites component up to credential lookup, plus direct backend rejection checks. No HTTP capability or real secrets. It does not demonstrate successful remote provisioning or deletion.

[Product tests](../../src/sandbox/tests/private_workspaces.rs) use the actual nonsandbox open path, in-process authenticated handlers, redb, local WASM, a prefilled plugin cache and synthetic keys only. The fixture checks private actor/target and denied nested workspace and unrelated credential access. It does not emulate a disk or a CLI login. Persistence evidence is the same protected allocation after restart and reapproval. An upgrade changes real component bytes without changing the backend provider version. Failed deletion and retry span restarts.
