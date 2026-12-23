# Registry plugin

Provides `list_plugins`, `list_providers`, `preview_plugin`, `preview_provider`,
`install_plugin`, `remove_plugin`, `write_provider` and `remove_provider` through
Fleet's registry interface. The plugin needs registry access. It does not need
process, filesystem or HTTP access. It declares two
[toolkits](../fleet/README.md#toolkits), each aliasing its tools by their names:
`default` has every tool, and `read` has the tools that work with read access.

- `list_plugins` and `list_providers` return the JSON of `GET /plugins` and
  `GET /providers`. Provider configs leave out write-only properties.
- `preview_plugin` downloads the component at a `url` and returns its SHA-256,
  imports and schema without installing it. With a plugin `name`, it also
  returns what each of that plugin's providers would require under the component.
- `preview_provider` returns what a `config` of a `plugin` requires. With the
  `name` of a provider of the same plugin, write-only properties the config omits
  are taken from that provider.
- `install_plugin` installs a plugin from a `url` pinned to the `sha256` from
  `preview_plugin` when no `version` is given, and upgrades it when the version
  matches. `providers` replaces the `config` or `capabilities` of some of the
  plugin's providers, by name, and keeps what a replacement omits. Each
  replacement has its provider's `version` from `list_providers`. If a provider
  changed since then, or the component or any provider fails to load, nothing
  changes.
- `remove_plugin` removes an installed plugin that no provider uses when the
  required `version` matches.
- `write_provider` creates a provider of a `plugin` with a `config` and
  `capabilities` when no `version` is given, and replaces it when the version
  matches. When the plugin stays the same, write-only properties the config omits
  keep their stored values, and `null` removes one. A provider that fails to load
  changes nothing.
- `remove_provider` deletes a provider and its saved credentials when the
  required `version` matches. It releases a [provider workspace](../fleet/README.md#provider-workspaces)
  first. A release failure leaves the provider unavailable until recovery.
  Registry write access includes granting these environments and deleting them.

Results are compact JSON or a short confirmation. Versions are decimal strings
from the listings. Requests Fleet rejects, such as a provider that fails to
load, a plugin still in use or a changed version, change nothing and are
reported to the model with Fleet's message. Missing access fails the tool call
so that Fleet stalls the agent, and other failures fail it so that Fleet retries it. Fleet keeps
at most 128 KiB of a tool's output, so a listing larger than that loses its
middle.

Writing what is already stored succeeds without changing anything, so a retried
`install_plugin` or `write_provider` succeeds again after its first attempt
succeeded. If the plugin or provider was changed in between, a retry with a
`version` reports the change, and one without a version reports that it already
exists. If it was deleted in between, a retry without a version creates it
again, since Fleet keeps no record of the earlier attempt. A retried
`remove_plugin` or `remove_provider` that finds nothing to remove reports that
an earlier attempt may already have removed it.

## Build

From the repository root, with `wasm32-unknown-unknown` installed:

```sh
cargo build -p fleet-plugin-registry --release --target wasm32-unknown-unknown
```

## Configure

Copy `target/wasm32-unknown-unknown/release/fleet_plugin_registry.wasm` into
Fleet's config directory as `plugins/registry.wasm` and add it to `config.json`:

```json
{
  "plugins": {
    "registry": {
      "path": "./plugins/registry.wasm"
    }
  }
}
```

Then create the provider with `PUT /providers/registry`:

```json
{
  "plugin": "registry",
  "capabilities": {
    "registry": true
  }
}
```

The plugin has no config. Its [setup](../fleet/README.md#setup) schema describes
an empty object, and its requirements are `"registry": true`. For an agent that
only reads, grant `"registry": "read"` instead and give its role only
`list_plugins`, `list_providers` and `preview_provider`, or the toolkit
`registry:read` that has them. The other tools then fail.

Write access lets an agent grant any capability to any provider, including
running programs on the host, and install any component. It amounts to full
control of Fleet, so give the write tools only to agents trusted with that.
