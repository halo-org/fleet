# One private environment per provider (scratch)

**Bind the destination, not an agent or a list of programs.** Let an admin install a CLI-backed
plugin, choose an existing signed-in Sprites provider, approve a private VM and sign in to the CLI.
The consumer gets the ability to run commands in that VM. This grant does not pass it the Sprites
API key or grant Fleet process, filesystem, registry, agent or role-workspace access. No manually created sprite,
sidecar, mount, proxy or special role. This is a design probe, not a working Claude or agy plugin.

## What runs here

[host.rs](host.rs) models the grant and lifecycle in Rust. The only consumer operation is
`Access::exec(is_retry, command)`. The host chooses the context, opens lazily and executes via
[`fleet_kit::Workspaces`](../../../fleet-kit/src/workspaces.rs). [Tests](main.rs) use a
[recording provider](fake.rs) for successful calls, races and failures. [The offline probe](sprites.rs)
uses a real `WasmRegistry` and the unmodified Sprites component with a credential spy and **no HTTP**.
Direct `exec` with a connection reference asks for `github`. Direct `exec` with the captured
host-built context asks only for `sprites`. The full private path stops at signed-out `open`,
before connection resolution. This probe does not create a VM or run a real CLI.

From the repository root:

```sh
cargo test --locked -p fleet --test provider_environments
# Include the optional real component probe:
rustup target add wasm32-unknown-unknown
cargo build --locked -p fleet-plugin-sprites --target wasm32-unknown-unknown --config profile.dev.opt-level=1
SPRITES_WASM=$PWD/target/wasm32-unknown-unknown/debug/fleet_plugin_sprites.wasm \
  cargo test --locked -p fleet --test provider_environments -- --include-ignored
```

No production code, WIT, persistence, API or install UI changes. The host models a single eligible
backend at a time. JSON snapshots simulate restart, not atomic commits or crash recovery. It trusts
the host to supply an immutable backend snapshot and the correct provider identity. Never pass a
clone of the live mutable registry: [each operation looks up its provider again](../../../fleet-wasm/src/wasm_registry.rs#L720).
Use a fresh registry containing just the checked `WasmProvider` from the same publication.

## Proposed install and authority boundary

1. Use Fleet's [plugin preview, pinned install and provider preview](../../README.md#setup).
   A new consumer import `provider-environment` can signal the choice in the UI via existing
   plugin imports. For config-dependent [setup](../../../fleet-wasm/wit/setup.wit), propose
   `environment: true` in requirements, **not** a backend name. Adding that field to the current
   required-access record means rebuilding setup exporters; use an optional separate export or
   version it if that is unacceptable. Requirements are advisory, not grants. No provisioning
   in schema, preview, provider validation, connection enumeration or failed writes.
2. Select a loaded, trusted, private-capable **concrete** provider, not a resolver, role, `host`
   or arbitrary plugin advertising a suggestive name. Today there is no isolation guarantee in
   `Workspaces::get`. Add an explicit backend opt-in and review the implementing component.
   Show the target and cost, persistence, network, arbitrary command and login implications.
   The UI submits the selected provider version along with the grant. Example proposed
   `PUT /providers/personal` with `If-None-Match: *` (only the new grant shown):

   ```json
   {
     "plugin": "claude",
     "config": {},
     "capabilities": {
       "environment": { "provider": "dev", "version": "7" }
     }
   }
   ```

   `dev` is the existing Sprites **instance**, not necessarily named `sprites`. Nothing inside
   `config` conveys authority. Reject workspace IDs, config, sprite names, repos, setup scripts,
   env and connection references in this grant. An absent grant denies the import. In Fleet,
   [ProviderCapabilities and capabilities_for](../../src/plugins.rs#L612) are the natural seam,
   with validation in both direct writes and plugin upgrades. Registry writers already have admin
   power; do not give a consumer registry write to arrange this. Deny external bindings in sandbox.
3. Give the running provider one implicit slot. No guest-supplied provider, agent, workspace
   binding, ID, config, create, delete or enumerate operation. Reuse `workspace-command`, output
   and errors; command env is literal strings. Restrict injection to approved runtime entry points
   (e.g. generation and a private worker), not every `WasmState`. In particular,
   [`connections`](../../../fleet-wasm/src/wasm_registry.rs#L370) runs with provider capabilities
   *before* publication. A worker used there must not bypass the activation check. A worker
   can be restarted without losing the slot. No new core scheduling concept is needed.
4. Sprites retains its own [credentials and HTTP grant](../../../fleet-plugin-sprites/README.md).
   Sign-in for the consumer is independent. Fleet already supports API key and OAuth/PKCE
   [connections](../../../fleet-wasm/wit/authentication.wit) scoped by provider name. Grant
   `credentials` separately only if used. Interactive CLI login and logout inside the VM are not
   implemented by declaring a Fleet connection. If login lives on disk, every provider call with
   this grant can read it and signing out of Fleet does not erase it. Do not forward agent prompts
   as shell scripts. VM networking, including access back to Fleet, and ambient privileges of
   in-VM tools or control sockets are separate, untested boundaries. Audit them before shipping.

## What must be isolated

* Existing [`workspaces`](../../src/plugins.rs#L628) is a list of provider namespaces. It builds
  an `AgentWorkspaces` for the [acting tool call](../../../fleet-wasm/src/wasm_tools.rs#L258), not
  for model/worker use. Its [binding](../../../fleet-wasm/wit/workspace-access.wit) is guest data.
  [The check](../../../fleet-workspaces/src/lib.rs#L39) checks the acting agent and directory, not
  provenance of the ID or config. Don't reuse it, create a fake agent or grant the consumer even
  one workspace namespace. No access to the user's project is implied by a model's environment.
* [Sprites](../../../fleet-plugin-sprites/src/workspaces.rs#L324) with `{}` selects
  `fleet-<32 hex digits>`. Passing through `sprite` could select a shared VM. An `env` connection
  could inject another key. `setup` can run arbitrary code with those keys. Never merge workspace
  config from the consumer, role or plugin. The scratch adapter supplies `agent_id: 0` only to
  satisfy the existing required field ignored by Sprites. It is **not** a reserved identity.
* The reverse direction matters. Another caller can select the same ID or explicitly name the
  sprite, even through a different provider using the same organization. This probe reserves a
  32-bit ID prefix and tests a corresponding agent-side check for both paths. It is not wired
  into current agents. This would collide with legacy IDs/names, require guarding **every**
  dispatch including resolver results, forged bindings, direct file/exec/cancel and agent release
  across all aliases, and cannot protect against other API-key holders. Randomness alone isn't ACL.
* **For shipping**, use a disjoint provider-owned name space in the backend (e.g. `fleet-p-<id>`).
  Supply a host-authenticated purpose on backend calls, not a flag in guest-controlled JSON. For
  example replace the required acting agent in a versioned backend context with `agent(id)` or
  `provider`; keep the agent-facing binding separate and always dispatch it as `agent`. Reject
  the reserved names in all normal Sprites entry points, including old aliases during rollout.
  Check for preexisting conflicts before adoption: [create](../../../fleet-plugin-sprites/src/sprites.rs#L69)
  accepts an existing sprite. Don't just pass a generated `sprite` option: [release](../../../fleet-plugin-sprites/src/workspaces.rs#L224)
  would keep it as shared. Old components with the same account and unrestricted API clients
  remain trusted. The current host backend is not eligible: `cwd` and a different ID are not a sandbox.

## Identity and lifetime

* Unit of authority: **one configured consumer provider in one Fleet store**. One login and mutable
  home across that provider's agents, models, turns and workers. Not per compiled plugin, agent,
  connection, user or command. Use separate consumer providers for separate accounts. If untrusted
  tenants share one provider this is the wrong isolation unit. Serializing CLI state is up to the
  adapter. No automatic releases on agent settle, deletion, subagent close or worker retirement.
* Allocate a random ID on approval; store it privately alongside the exact target and owner, never
  in a returned grant. Persist before first open. Reuse across restart, edits and same-plugin reload
  with the same binding, not across provider names. Revoke old instance handles on replacement.
  This treats upgrades of the same plugin as trusted with prior login state; flag that at approval.
  Changed plugin, removed grant, different backend scope/name or delete/recreate detaches the old ID.
  Never derive identity solely from a name or a changing edit version. Preserve version preconditions.
  `Host::put` models actual instance registration after a write; Fleet skips it for no-op PUTs.
* Persist binding changes in the same [provider-store transaction](../../src/provider_store.rs) as
  puts, deletes and multi-provider plugin upgrades. Activate only at [registration](../../src/providers.rs#L832).
  Load records independent of startup ordering and resolve checked targets when used. Guard against
  self/cyclic dependencies. Dropping a provider or failed load is not deletion. The probe revokes
  with a generation token and uses a coarse read lock through open + exec. Mutations report busy.
  Real Fleet should stop admission and drain per binding, not hold the registry write lock over I/O.
  Dropping a future does not stop remote processes. No transport, cancellation or replay policy added.
* Separate what was approved (target name and edit version) from where the VM lives. The probe
  assumes a host-supplied `private_scope` for an eligible backend, stable across benign edits,
  different after delete/recreate or account changes. Without it, deny the grant. Missing target,
  stale version or scope mismatch blocks use. Explicit approval of a new version in the same scope
  preserves the VM and login; cleanup also accepts an explicitly confirmed current version in the
  original scope. Neither can silently follow a reused name.
* **Scope is a fixture, not something Fleet can verify today.** A provider version alone strands
  logins on harmless edits and misses plugin-only upgrades and changes of Sprites organization via
  key rotation. Persist a backend incarnation, verify component trust and account identity for both
  use and cleanup, or suspend on changes until verified. Pin credentials to the verified scope for
  the operation. An opaque connection name or mutable registry snapshot alone cannot do this.
* Match [Fleet DELETE](../../README.md#writing-providers): revoke, stop workers and detach, leaving
  external resources intact. Warn about residual login and cost. Provide a separate explicit admin
  purge for detached IDs using their recorded scope, name and ID. Release without opening; retain failed
  cleanup records for retry or manual remediation if the old backend is gone. Prefer purging before
  deleting the backend. Do not reuse [agent cleanup](../../src/fleet.rs#L557), which resolves the
  current role. The detached record retains the previous owner. Surface cleanup status to admins.

## Why not command capabilities?

[Process grants](../../../fleet-wasm/src/wasm_process.rs) match exact programs, args, cwd,
inheritance and env names **on the Fleet host**. They don't supply a persistent VM or identity.
Letting a provider choose a workspace and requesting permission for `claude` or `agy` instead
still leaves the target, secret injection and cleanup problems. A CLI that can execute code,
accept scripts on stdin or load mutable plugins is not confined by checking its executable name.
A fixed launcher with a constrained protocol can be a further restriction *inside* a bound slot,
not a substitute for one. If there is a real second environment later, generalize the single grant
into admin bindings for declared slot names, not dynamic guest-selected machines.
