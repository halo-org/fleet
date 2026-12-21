# Whose workspace? (offline design probe)

**Keep the one question in provider setup: whose workspace does this code operate on?**
One `workspaces` field, two exclusive answers. No new workspace manager, role, mount,
provider-environment permission or `private` flag. Continue to use the existing workspace
operations after the host selects the destination. This is the setup side of the bound
workspace experiment (`29d559c`), not a runtime implementation on top of it.

| Plugin need in `requirements` | Admin grant in `capabilities` | Who picks the destination? |
| --- | --- | --- |
| `false` or no setup | Omit by default | Nobody |
| `true` (existing role access) | `"workspaces": ["dev", "helpers"]` | The acting agent's current role, within these provider and resolver namespaces |
| `"own"` | `"workspaces": {"own":"dev:default", "review":"a-7-Team-1"}` | Admin selects one concrete backend. Fleet assigns the provider its own home there |

A one-element list still means **role**, never own. Omission grants neither. A plugin needing
both entry points should be configured twice. A new setup ABI could say `none | role | own`;
keep the old wire values rather than migrate every tool. Two independent booleans allow an
invalid combination. A role-shaped `{name,id,config}` invites sharing, setup scripts and secret
references. `private: true` names neither owner nor destination. `dev:default` is familiar,
not a machine ID; even a role naming that same item cannot select this home.

## Install and approve

1. Use the existing plugin flow (check URL, review imports and hash, install pinned code).
   Importing workspace access is not permission. Configure the backend first. For example,
   [Sprites](../../../fleet-plugin-sprites/README.md) could be installed as `dev`, with its
   existing HTTP and credentials grants and its own sign-in. **Today's Sprites is not eligible**:
   it allows named machines. Neither a new name nor a different directory proves isolation.
2. Add a provider `personal` of an installed CLI model plugin. The plugin's schema describes
   normal settings, not authority. In this fixture `remote: true` skips the workspace.
   `POST /provider-previews` with `{"plugin":"model","config":{}}` returns, abbreviated:

   ```json
   {
     "requirements": {"workspaces": "own"},
     "workspace_choices": [
       {"own": "dev:default", "plugin": "machines", "account": "Team", "review": "a-7-Team-1", "reuse": false}
     ]
   }
   ```

   Only the need comes from the guest. Choices come from **Fleet**, not the schema, imports,
   provider list or arbitrary self-reported metadata. Require an explicitly trusted, loaded,
   opted-in isolating implementation, verified account and concrete item. Reject resolvers,
   local directories, aliases without the same isolation guarantees, self and dependency cycles.
   The fixture uses a flat, trusted table with no dependencies. Empty choices mean no eligible
   targets, not permission to fall back to a role. Preview, save and enumeration never open it.
3. Choose one target and confirm trust or explicitly leave it ungranted. The Web form sends
   `PUT /providers/personal` with `If-None-Match: *` (edit with `If-Match`):

   ```json
   {
     "plugin": "model",
     "config": {},
     "capabilities": {"workspaces": {"own": "dev:default", "review": "a-7-Team-1"}}
   }
   ```

   `review` is a non-secret freshness check, **not** the workspace ID or a bearer credential.
   Provider `If-Match` alone covers neither code nor backend. The mock uses code a/b, unique
   backend versions, account and credential epoch. Production must pin the exact consumer and backend components, backend
   incarnation/config, policy, credential generation and verified scope. Recheck on writes,
   upgrades and use. Don't follow the live registry by name. A plugin preview supplies choices
   beside each `proposed`; the same grant goes inside each versioned provider replacement.
   Reject the whole upgrade if it would silently give new code old access. Reject unrecognized
   shapes, mixed grants, or an own grant without an own declaration. Requirements never suffice.

## Lifetime and limits

- On publication, bind one host-generated identity per configured provider. Open lazily on
  authorized model generation, shared across its callers and turns, **not** across providers of
  the same plugin. Never inject into setup, connections, workers, tools or role resolution.
  Files and CLI logins persist; trust both plugins with them. The backend keeps its own keys.
  CLI sign-in is separate. Command execution, network use, cross-call data exposure and ongoing
  charges matter. Do not confuse isolation from roles with isolation between this provider's users.
- `reuse` is Fleet's preview of whether this choice keeps the existing home. Never write it.
  A version or credential change suspends use until reapproved. The listing reports failure;
  the model should see a recoverable configuration error, not a terminal outcome. Reapproval
  keeps the same home on the same backend incarnation, item and verified account, even after
  key rotation. Switching scope, revoking or deleting detaches; recreating a name starts fresh.
  Agent settlement/deletion, dropping a handle and signing out do not purge. Explicit purge
  only after drain and current verification of the original scope; keep failures for retry.
  How admins inventory and purge detached homes is still open. Production
  needs atomic durable ownership and detached records, replay handling, lease draining,
  cleanup and login UX. A separate backend target namespace must be inaccessible through **all**
  ordinary operations, aliases, explicit IDs/names and resolver output, including release.
- [registry.mjs](registry.mjs) is a deterministic response and lifecycle fixture shared with the
  Web scratch demo. JS object identity models a slot; `open` and `purge` only touch memory.
  Not the Rust server, a security boundary, full HTTP semantics, persistence or evidence of VM
  isolation. Run `node --test fleet/tests/workspace_review/*.test.mjs` from the Fleet root.

## Where this would land

Current [setup WIT](../../../fleet-wasm/wit/setup.wit) is a bool. Version setup rather than
silently changing the record for existing exporters. Map old true (tools and skills) to role,
false (including workspace exporters and the agents resolver) to none. No setup still yields no
requirements. Keep schema and config-dependent requirements unprivileged. Adapt `WasmRequirements`,
`ProviderRequirements` and `ProviderCapabilities` in [plugins.rs](../../src/plugins.rs), previews
in `api_types.rs` and `registry.rs`, direct and multi-provider writes in `providers.rs` and
`ProviderStore`. Preserve the existing role path in `capabilities_for`; own must bypass
`AgentWorkspaces`. Update the registry plugin's array-only schema or explicitly deny own writes
there. Keep out of core. No Rust, WIT, plugin or deployed API changes in this probe.
