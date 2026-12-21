# Named role choices (Josh's sketch)

From this directory, with Python 3.10+ and no packages:

```sh
python3 choices.py --tier deep --location local
python3 choices.py --tier quick --location remote
python3 choices.py --tier quick --broken  # exits 2: deep.config.reasoning must be bool
python3 choices.py --location other       # exits 2: unknown choice
python3 -B -m unittest -v
```

`ROLE` in `choices.py` is a proposed shape, **not** a Fleet API payload. Callers pass ordinary string enum values, never component names or configs. Each slot names a parameter and maps its entire enum to concrete `{name, config}` objects. `validate` checks exact coverage and every branch against its own mock schema before `resolve` looks at the supplied values. It stops at the first error. The slots are independent, so there is no cross-product schema check. Both values are required; quick/local are just CLI defaults.

## Where it would meet Fleet

- `fleet/src/roles.rs`: `RoleRequest` and `RoleDefinition` round-trip fixed selections. `ParameterRequest` requires a target and stores schema metadata in `fleet.schema`. Here the slot references the parameter instead. A real write path would need to validate all alternatives and preserve the mapping on read. `fleet/src/api_types.rs` derives parameter defaults from target paths, which wouldn't supply a choice label.
- `fleet-core/src/runtime.rs` calls `RoleInstance::model()` before model lookup. Today that clones the fixed selection and patches its config. An enum label alone cannot change its name.
- `fleet-workspaces/src/lib.rs` independently reloads the role in `role_workspace`, applies `RoleInstance::extensions()` and reads `RoleWorkspace`. Resolving only at model lookup would miss this path.

No Fleet integration, persistence, provider calls, workspace IDs, config overlays or full JSON Schema validation. Mock schemas only check exact required fields and primitive types.
