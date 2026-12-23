# Sprites plugin

Provides a `default` workspace on [Sprites](https://sprites.dev). Each workspace
ID gets its own sprite named `fleet-` followed by the ID in hex.

Build from the repository root with the `wasm32-unknown-unknown` target installed:

```sh
cargo build -p fleet-plugin-sprites --release --target wasm32-unknown-unknown
```

Copy `target/wasm32-unknown-unknown/release/fleet_plugin_sprites.wasm` into Fleet's
config directory as `plugins/sprites.wasm`, then add it to `config.json`:

```json
{
  "plugins": {
    "sprites": {
      "path": "./plugins/sprites.wasm"
    }
  }
}
```

Then create the provider with `PUT /providers/sprites`:

```json
{
  "plugin": "sprites",
  "config": {
    "connections": {
      "github": { "title": "GitHub" }
    }
  },
  "capabilities": {
    "http": ["https://api.sprites.dev"],
    "credentials": true
  }
}
```

This registers `sprites:default` and a `sprites` connection. Sign in with a
Sprites API key before opening a workspace. The optional `connections` object
declares more API key connections by name, each with a `title` and an optional
`description`. Their keys are kept with Fleet's other credentials and can be
passed to workspaces through `env`. The name `sprites` is reserved.
The plugin's [setup](../fleet/README.md#setup) schema describes this config. Its requirements
are `https://api.sprites.dev` and credentials, and an invalid config is rejected.

The optional `api_beta` field selects a beta API version, which every request sends in the
`Sprites-Api-Beta` header. Without it, the plugin uses Sprites 1. For
[Sprites 2](https://docs.fly.io/sprites/sprites-2/overview), create a second provider such as
`PUT /providers/sprites2` with the same plugin:

```json
{
  "plugin": "sprites",
  "config": {
    "api_beta": "2026-12-01"
  },
  "capabilities": {
    "http": ["https://api.sprites.dev"],
    "credentials": true
  }
}
```

Each provider has its own `sprites` connection, so sign this one in with a key from the Sprites 2
organization. A role moves between them by changing its workspace provider, as in `sprites2:default`.
Sprites in one organization are not visible to the other, so a workspace opened on the other
provider starts on a new sprite.

The workspace config accepts these optional fields:

- `sprite` names a sprite shared by every workspace using it. It may contain
  lowercase letters, digits and hyphens.
- `setup` is a script run with `bash -lc` when a workspace opens and it differs
  from the last script that succeeded on the sprite.
- `repos` is a git URL or a list of them. With one URL, each workspace ID gets
  a worktree in `/home/sprite/worktrees/<id>`. With a list, that directory
  holds a worktree of each repository, named after the last segment of its URL
  without `.git`. Names must be distinct. Each worktree is on a new branch
  `fleet/<id>` from the latest default branch, without an upstream. An existing
  branch of that name is reused. Bare clones live in `/home/sprite/repos/`
  under the URL with `%` and `/` percent-encoded, and are fetched before each
  new worktree.
- `env` sets environment variables for setup, repository provisioning and
  commands. Names must be shell variable names. Each value is a string or
  `{ "connection": "<name>" }`, which passes the current key of a connection
  declared in the provider config. Variables set by a command take precedence.
- `cpus`, `memory_gib`, `disk_gib` and `idle_timeout_ms` configure a sprite
  when a workspace creates it. They need a provider with `api_beta`, and are an
  invalid configuration without it. `cpus` is from 1 to 16, `memory_gib` is
  from 1 to 32, `disk_gib` is from 1 to 1024 and `idle_timeout_ms` is from
  10000 to 86400000. Sprites uses its defaults for fields left out. They do not
  change an existing sprite, so a shared `sprite` keeps the settings of the
  workspace that created it.

```json
{
  "sprite": "dev",
  "repos": [
    "https://github.com/halo-org/fleet.git",
    "https://github.com/halo-org/fleet-web.git"
  ]
}
```

For private GitHub repositories, put a token in the `github` connection and let
setup make git read it through the GitHub CLI:

```json
{
  "setup": "gh auth setup-git",
  "repos": "https://github.com/halo-org/fleet.git",
  "env": {
    "GH_TOKEN": { "connection": "github" },
    "GIT_AUTHOR_NAME": "Josh Cooper",
    "GIT_AUTHOR_EMAIL": "josh@cooper.dev",
    "GIT_COMMITTER_NAME": "Josh Cooper",
    "GIT_COMMITTER_EMAIL": "josh@cooper.dev"
  }
}
```

Setup runs before the repositories are cloned, so the clone can use the
credential helper it installs. `gh` and the helper read `GH_TOKEN` when they
run, so the token is not written to the sprite.

Opening a workspace stores its config in `/home/sprite/.fleet/workspaces/<id>`,
and reopening it with the same config does nothing more. The stored `env` keeps
string values as written and connection names rather than keys, so use
connections for secrets. A changed config is provisioned again without removing
anything. Setup holds a lock on the sprite and records the script in
`/home/sprite/.fleet/sprite` once it succeeds. It must be safe to rerun, because
it runs again after a failure or a change. Repository provisioning holds another
lock and resumes after a failed or cancelled open. Provisioning sets
`GIT_TERMINAL_PROMPT=0` so git fails instead of waiting for credentials.

Each command uses the `env` of the workspace config it is called with and reads
connection keys from Fleet when it runs, so a changed key or `env` applies to
later commands without reopening. A changed `env` does not run setup again
unless the script also changed, so setup should configure tools to read
variables when they run rather than copy their values. A referenced connection
missing from the provider config is an invalid configuration. A referenced
connection without a key fails commands and provisioning until a key is added.

Releasing a workspace without `sprite` deletes its sprite, including any
uncommitted or unpushed work. With `sprite`, the shared sprite and its setup
are kept. Release holds the repository lock and removes the workspace's record,
the worktrees in its directory or on its `fleet/<id>` branch, and that branch
from every bare clone. Other branches are kept. A sprite that does not exist is
not created, and a sprite Fleet has not provisioned is not changed. Releasing
again, or releasing a workspace that was never opened, succeeds. A later open
provisions the workspace again.

Relative file paths and command working directories start in
`/home/sprite/worktrees/<id>` with `repos`, and in `/home/sprite` otherwise.
File writes go to a temporary sibling that is then renamed over the destination.
A failed write or rename may leave the temporary file behind. Sprites 2 has no endpoints
to read or rename files, and its write endpoint makes files and directories owned by root, so with
`api_beta` these run `head`, `cat` and `mv` through exec as the sprite's default user. Written
files and created parent directories get that user's ownership and default permissions. A read
stops on the sprite one byte past its limit.

## Commands

[Workspace commands](../fleet/README.md#workspace-commands) require Bash and
Python 3.8 or newer on the Linux sprite. One HTTP exec runs a supervisor that
reads the launch script, command and environment from stdin, not the URL. It
streams tagged output and the final status back in the response. Bounded output
keeps the head and tail on the sprite, counting the omitted bytes instead of
shipping or spooling them. Unbounded output applies backpressure. A requested
deadline runs on the sprite even if Fleet stops reading. On leader exit the supervisor
collects bytes already queued in the pipes, not later output from descendants.
The final records wait for the reader, subject to service and HTTP timeouts.
Losing the stream or a missing final status is an error, not success.

Without a requested deadline, Sprites 1 has no supervisor timer. HTTP still has
60-second first-byte and between-byte timeouts. The supervisor sends heartbeats,
but buffering or a stalled stdin write can still break the transport. Sprites 2
always has an exec limit (below). Do not rely on HTTP exec for indefinite workers.

With `pipe-stdin` set to `false`, the supervisor closes the write end of the
stdin pipe before starting the program. Bash uses this mode. The command needs
only its launch exec and can finish even if the entire response is buffered.

With `pipe-stdin` set to `true`, each write uses another HTTP exec per MiB or
fraction thereof, plus one for explicit EOF. It connects to a private Unix
socket on the sprite and waits for the supervisor to accept the input. Sending
requires a spare concurrent exec slot and incremental forwarding of the launch
response. Neither mode needs a streaming request body, WebSockets or new Fleet
grants. There is no terminal or reattachment. The offline component test runs
these scripts locally. It does not verify live flushing or session limits.

Timeouts and explicit cancellation signal the command's process group. Cancellation
leaves an empty stop directory under `/tmp` so a request still in transit cannot
start the program later. It also supports the old wrapper's cancellation pipe.
Closing the HTTP connection alone is not a cancellation protocol. Processes that
leave the group can survive. Exits caused by signals are reported as codes above 128.

## Limitations

- Only releasing removes sprites, worktrees and branches. Bare clones are kept.
  A workspace that is never released, or whose sprite or ID changed since it
  was opened, must be removed by hand.
- Release does not stop commands still running in the workspace.
- Changing `sprite` for an existing ID opens a new environment, because the
  previous sprite is not consulted.
- Changing `repos` for an existing ID keeps existing worktrees, which still use
  their previous clones. Switching between one URL and a list nests worktrees
  inconsistently. Removing `setup` or `repos` does not undo them.
- A changed setup runs while other workspaces may be using the sprite. Workspaces
  sharing a sprite with different setups run them in turn as they open.
- Retried commands return `unsafe-to-retry` because Sprites exec is not idempotent.
- Provisioning and file helpers still spool output on the sprite. That output and
  Bash background logs are not capped on disk.
- Keys are visible to the plugin, and keys passed through `env` are visible to
  every command in the workspace. HTTP is limited to `api.sprites.dev`.
- Bash's read-only variables such as `UID` cannot be set during provisioning.
- Sprites 1 returns 404 for both a missing file and a missing sprite, so a missing
  file costs an extra request.
- With `api_beta`, reads, writes and renames use exec sessions, of which Sprites 2
  allows 32 per sprite, and time out after a minute. Command input, including the
  command and its environment, is limited to 10 MiB, so a write fails when its
  content is near that size.
- With `api_beta`, Sprites limits each exec to 10 minutes, so even a command without a
  requested deadline times out after at most 9 minutes 50 seconds. This also limits each
  setup and repository step. The 10 seconds left let the wrapper report the timeout with
  the command's output. If Sprites ends a command before the wrapper reports it,
  an `exec_timeout` diagnostic reports a timeout. Output may
  be incomplete. Longer work must run in the background and be polled.
  Background processes do not keep a sprite awake.
- Only API keys are supported.
