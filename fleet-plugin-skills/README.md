# Skills plugin

Provides `skill`, `list_skills`, `copy_skill`, `save_skill`, `write_skill_file`,
`edit_skill_file`, `delete_skill_file` and `delete_skill` through Fleet's
[skills](../fleet/README.md#skills) interface. The plugin needs skill, blob and workspace
access. It does not need process, filesystem or HTTP access. Its
[toolkit](../fleet/README.md#toolkits) `default` has every tool, each aliased by its name.

Nothing is added to an agent's context. Skills reach a model only as the results of these
tools, and tool descriptions name no skills. A role's system prompt says which skills to
use when.

- `skill` returns the instructions of a skill's `SKILL.md` without its frontmatter, then
  lists the skill's other files and says to call it again with a `path` to read one. With
  a `path`, it returns that file: UTF-8 text as text, PNG, JPEG, GIF and WebP images as
  images, and an error suggesting `copy_skill` for other files. `SKILL.md` is returned
  without its frontmatter either way, so descriptions never reach the model through it.
- `list_skills` returns the name, version and description of each skill the tool may use.
  It is the only tool whose results show descriptions, though a copy of `SKILL.md` keeps
  its frontmatter.
- `copy_skill` copies a skill's files into the agent's workspace, under `directory` and
  a directory named after the skill, and returns that directory. Copying again, including
  a retry, overwrites the files and leaves others in place.
- `save_skill` saves files from a workspace `directory` to a skill. `paths` lists each file
  to save, relative to the directory, since workspaces cannot list directories. Listing
  `SKILL.md` creates the skill if it does not exist, and it is saved first. Files that are
  not listed are kept. Each file is read and written in turn, so a failure leaves earlier
  files saved, and an error shown to the model says which.
- `write_skill_file` creates or replaces a text file. Writing `SKILL.md` creates the skill
  if it does not exist.
- `edit_skill_file` applies exact replacements to a text file, where each `old` text must
  match exactly once.
- `delete_skill_file` deletes a file other than `SKILL.md`.
- `delete_skill` deletes a skill and its files when the required `version` matches.

`write_skill_file`, `edit_skill_file` and `delete_skill_file` take an optional `version`
from `list_skills` that must match the skill's current version. Without one,
`write_skill_file` and `delete_skill_file` apply whatever the version, as `save_skill` always
does, and `edit_skill_file` fails if the skill changes between reading and writing the file.
A version covers every file of a skill, so writes do not report one: another change could
have followed. Writes and deletes are keyed by the tool call ID and path, so retries do not
repeat a completed change, and a retried `save_skill` reports a file that changed since an
earlier attempt saved it. Rules a file breaks are reported to the model with Fleet's message.

`copy_skill` and `save_skill` open the agent's workspace. The other tools do not, so
skills work for agents without a workspace.

## Build

From the repository root, with `wasm32-unknown-unknown` installed:

```sh
cargo build -p fleet-plugin-skills --release --target wasm32-unknown-unknown
```

## Configure

Copy `target/wasm32-unknown-unknown/release/fleet_plugin_skills.wasm` into Fleet's
config directory as `plugins/skills.wasm` and add it to `config.json`:

```json
{
  "plugins": {
    "skills": {
      "path": "./plugins/skills.wasm"
    }
  }
}
```

Then create the provider with `PUT /providers/skills`:

```json
{
  "plugin": "skills",
  "config": {
    "skills": ["pdf", "team-*"]
  },
  "capabilities": {
    "blobs": true,
    "skills": true,
    "workspaces": ["host"]
  }
}
```

Provider and tool config accept `skills`, a list of the skills a tool may use. A trailing
`*` matches a prefix. Tool config overrides provider config, and no list allows every
skill. Each tool checks its own list, so a role can load any skill but write only some:

```json
{
  "tools": {
    "skill": { "name": "skills:skill" },
    "write_skill_file": {
      "name": "skills:write_skill_file",
      "config": { "skills": ["team-*"] }
    }
  }
}
```

A skill missing from a tool's list behaves exactly like one that does not exist, and no
error lists skill names. A role can allow a skill its system prompt does not mention, and
an agent that learns its name can load it.

The provider's list is a default, not a limit: tool config replaces it. Whoever can write a
role, or set a role parameter that targets the tool's config, chooses which skills its tools
may use.

`directory` sets the workspace directory `copy_skill` copies skills into, and defaults to
`.agents/skills`. Tool config overrides provider config here too. Writes and deletes also
need `"skills": true` rather than `"skills": "read"`.

The plugin's [setup](../fleet/README.md#setup) schema describes `skills` and `directory`.
Its requirements are blobs, workspaces and `"skills": true`, and an invalid config is
rejected.

Agents follow the instructions of skills they load. An agent that can write a skill can
change what every agent loading it does, so limit writes to skills its authors are trusted
with.
