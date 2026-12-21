# Basic tools plugin

Provides `bash`, `read`, `write` and `edit` through Fleet's workspace interface.
The plugin needs blob access to return and write attachments. It does not need process, filesystem
or HTTP access. Its [toolkit](../fleet/README.md#toolkits) `default` has every tool,
each aliased by its name.

- `bash` runs a command in a new Bash process and returns its combined stdout and
  stderr. The tool drains workspace output through exit, keeping the start and end
  around a note of the omitted bytes. Streaming does not produce tool previews.
- `read` reads a UTF-8 file within the configured size limit. PNG, JPEG, GIF and
  WebP images up to 10 MiB and MP3, WAV, M4A and MP4 files up to 40 MiB are detected
  by their contents and returned as attachments, subject to workspace limits.
  Each is stored as a blob for the agent. Rereading the same file reuses it.
  A `path` starting with `fleet://` must be a blob URI such as `fleet://blob/123`.
  This reads the blob without opening the workspace. Media returns the original
  attachment, not a copy. Other blobs must be UTF-8 within the text read limit.
  If a model only sees a reference, use `write` with `blob` to copy the file into
  the workspace for processing.
- `write` creates or replaces a file with UTF-8 `content` or the bytes of a readable
  `blob` URI such as `fleet://blob/123`, creating parent directories as needed.
  Bare IDs are not accepted.
- `edit` applies sequential exact replacements. Each match must be unique, including
  overlapping matches. All edits are prepared before writing. The write checks the
  original contents to detect intervening changes.

Relative paths start in the workspace directory. Absolute paths and `..` are
passed to the workspace provider, which controls access. Exit codes, timeouts
and file errors are returned to the model as tool output. Missing or invalid
workspaces also return tool errors, including a parent workspace used by a root
agent. Other workspace setup failures remain retryable.
Retried Bash calls pass the retry flag to the workspace. File mutations refuse
retries because the original write may have succeeded.

## Background commands

By default `bash` waits for the command to finish. Set `background_after_ms` to
wait at most that long before continuing as a [background task](../fleet/README.md#detached-tool-calls).
Zero backgrounds immediately. `timeout_ms` still limits the whole execution.

```json
{
  "command": "cargo test --workspace",
  "background_after_ms": 10000
}
```

When the command goes into the background, the model gets a generated task
name, the path to the full combined output and the workspace PID (or a PID file
path if the PID isn't available yet). The model can use that name with the
[tasks plugin](../fleet-plugin-tasks)'s `wait` and `cancel`. The result arrives
automatically when the command ends, with the usual output limit and the log path.

Calls with `background_after_ms` log from the start in a private directory under
`/tmp` in the workspace environment. They need a writable `/tmp` and standard
Unix utilities. A second workspace command collects the start and end of the log
and removes the files for commands that finished in the foreground. Background
logs are not size limited or removed by the plugin. Interrupted calls can also
leave files behind. With output redirected to a file, the command finishes when
its shell exits. The result does not wait for later output from processes the
shell leaves running.

Before dispatch, Bash checkpoints the workspace it opened. On cancellation it asks
that provider to stop the original command, even if the role now selects another
workspace. The PID is informational and is never used for cancellation. The
provider determines which descendants stop. Cancellation cannot undo effects.
Commands started with an older plugin have no saved workspace to cancel against.

## Build

From the repository root, with `wasm32-unknown-unknown` installed:

```sh
cargo build -p fleet-plugin-tools --release --target wasm32-unknown-unknown
```

## Configure

Copy `target/wasm32-unknown-unknown/release/fleet_plugin_tools.wasm` into Fleet's
config directory as `plugins/tools.wasm`. With a `host` workspace provider, add it to
`config.json`:

```json
{
  "plugins": {
    "tools": {
      "path": "./plugins/tools.wasm"
    }
  }
}
```

Then create the provider with `PUT /providers/tools`:

```json
{
  "plugin": "tools",
  "capabilities": {
    "blobs": true,
    "workspaces": ["host"]
  }
}
```

The capability lists the workspace providers and resolvers that tool calls may use
to open the acting agent's workspace through `fleet:providers/workspace-access`.
Fleet looks them up by name when a tool call uses them, so they can be created in
any order. A tool call fails with a not-found error while a listed provider is missing.
These can be any workspace providers, including remote ones.

Select the workspace in the role:

```json
{
  "tools": {
    "bash": { "name": "tools:bash" },
    "read": { "name": "tools:read" },
    "write": { "name": "tools:write" },
    "edit": { "name": "tools:edit" }
  },
  "workspace": {
    "name": "host:default",
    "config": { "cwd": "/home/user/project" }
  }
}
```

The agent ID identifies its workspace environment by default. An optional `id`
as a decimal string selects an existing environment, allowing agents to share
it. Reuse both its name and config. Fleet releases only environments selected
without an `id`. See [Workspaces](../fleet/README.md#workspaces). Role parameters can target fields under the
workspace with `"type": "workspace"`.

Workspace selection and config come only from the `fleet.workspace` entry in
the role's extensions, which Fleet role definitions spell `workspace`. Provider config
and per-tool config accept `shell`, `timeout_ms`, `output_limit` and
`read_limit`. Non-null tool settings override provider settings. An absent or
null role workspace leaves the tools without a workspace.

Defaults are `bash`, 3600000 milliseconds, 65536 bytes of output and a
65536-byte read limit. Bash input may select a shorter timeout and a
working directory. `read_limit` also limits the file size for editing. It does not
apply to media.

The plugin's [setup](../fleet/README.md#setup) schema describes the provider settings and their
defaults. Its requirements are blobs and workspace access, leaving the choice of
workspace providers to you, and an invalid config is rejected.
