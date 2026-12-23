# Host plugin

Provides a `default` workspace on the machine running Fleet. Commands run with
the host's permissions and environment. The working directory is not a sandbox.

Build from the repository root with the `wasm32-unknown-unknown` target installed:

```sh
cargo build -p fleet-plugin-host --release --target wasm32-unknown-unknown
```

Copy `target/wasm32-unknown-unknown/release/fleet_plugin_host.wasm` into Fleet's
config directory as `plugins/host.wasm`, then add it to `config.json`:

```json
{
  "plugins": {
    "host": {
      "path": "./plugins/host.wasm"
    }
  }
}
```

Then create the provider with `PUT /providers/host`:

```json
{
  "plugin": "host",
  "capabilities": {
    "process": true,
    "filesystem": [
      {
        "host_path": "/",
        "guest_path": "/",
        "read_only": false
      },
      {
        "host_path": "/home/user/.local/share/fleet/plugins/host",
        "guest_path": "/state",
        "read_only": false
      }
    ]
  }
}
```

This grants access to the host filesystem with the server's permissions.
Create the state directory before starting Fleet. Filesystem mounts must use
the same host and guest paths so file operations and commands agree.
Use forward slashes in configuration, including Windows paths such as `C:/project`.
Each provider needs its own persistent directory mounted at `/state`.
Clocks and randomness are supplied by the host. HTTP and credentials are not needed.
The plugin's [setup](../fleet/README.md#setup) schema describes no provider config. Its
requirements are `"process": true` and a writable `/state` mount. The mounts for
workspace directories are yours to choose.

This registers `host:default`. The workspace config must supply `cwd` as an
absolute path covered by a workspace mount. Set it in the role's
`workspace.config` when using the basic tools plugin.
There is no provider-wide default directory. Opening a workspace binds its ID to
that directory. Reopening is safe, but changing the directory for an existing ID
is rejected. Different IDs may share a directory. Releasing a workspace removes
only its binding, so the ID can be opened on another directory. The directory
and its files are kept.

Relative file paths and command working directories start in the workspace directory.
Absolute paths and `..` are supported within the granted filesystem mounts.
WASI resolves file paths and rejects symlinks with absolute targets.
Commands run with the host process's permissions. The plugin runs whatever
commands agents request, so it needs `"process": true` rather than a list of commands.
File writes replace the destination atomically. Commands use the child-only host
spawn. A requested timeout runs even while the caller is idle. The host adds no
execution deadline. Without an output limit, output can back up if not drained.
With a limit the host drains both pipes, keeping the start and end of each and
counting skipped bytes. See [workspace commands](../fleet/README.md#workspace-commands).
Retried commands return `UnsafeToRetry` because an earlier attempt may have taken
effect. Drop and timeouts target only the direct child. Descendants can outlive
it and hold pipes open. There is no persistent host process lookup by command ID.
