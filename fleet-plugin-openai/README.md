# OpenAI plugin

Provides models through the OpenAI Responses API, using `fleet-models`. The plugin
supplies WASI HTTP, host credentials and blob access. It declares a `chatgpt`
connection for signing in with ChatGPT.

Build from the repository root with the `wasm32-unknown-unknown` target installed:

```sh
cargo build -p fleet-plugin-openai --release --target wasm32-unknown-unknown
```

Copy `target/wasm32-unknown-unknown/release/fleet_plugin_openai.wasm` into Fleet's
config directory as `plugins/openai.wasm`, then add it to `config.json`:

```json
{
  "plugins": {
    "openai": {
      "path": "./plugins/openai.wasm"
    }
  }
}
```

Then create the provider with `PUT /providers/openai`:

```json
{
  "plugin": "openai",
  "config": {
    "base_url": "https://api.openai.com/v1",
    "provider_id": "openai",
    "models": [
      {
        "name": "gpt-6.1-sol",
        "context_window": 1050000,
        "compaction_threshold": 400000
      }
    ]
  },
  "capabilities": {
    "http": ["https://api.openai.com"],
    "credentials": true,
    "blobs": true
  }
}
```

Sign in through Fleet's `openai:chatgpt` connection. The host handles OAuth and
token renewal. Keep the provider name unchanged when replacing an existing
plugin so it retains access to its saved credentials.

The model list, context windows and compaction thresholds come from configuration.
Add models to this list as needed. Each model also accepts an `extensions` object.
Keep `provider_id` stable for compatible saved state, and use a distinct value for
endpoints or accounts whose state cannot be shared. The base URL must match an
approved HTTP origin. It receives the connection's bearer credentials.
The plugin's [setup](../fleet/README.md#setup) schema describes this config. Its requirements
are the origin of `base_url`, credentials and blobs, and an invalid config is
rejected with the error a model call would report.

A role selects a model and its runtime options:

```json
{
  "model": {
    "name": "openai:gpt-6.1-sol",
    "config": {
      "effort": "xhigh",
      "tools": [{ "type": "web_search" }]
    }
  }
}
```

Model config supports `effort`, `speed` and provider `tools`. Missing or null
values leave the corresponding option unset. Availability depends on the selected
model and account. Ordinary Fleet tools can be used alongside provider tools.

Fleet tools are offered as functions. A role's tool is named by its alias, and a
toolkit's tool by the toolkit's alias, `__` and the tool's alias, such as
`linear__create_issue`. Function names may contain only ASCII letters, digits, `_`
and `-`, and at most 64 characters. Other characters become `_`. A longer name
keeps its first 55 characters, followed by `_` and a hash of the tool. An empty
name becomes `_` and the hash. Names that already follow these rules are
unchanged. A request whose tools would share a function name fails without
retrying and stalls the agent. Change the role's aliases or remove one of the
toolkits involved, then resume the agent.

A request answered with HTTP 429 or 503 and a `Retry-After` header naming a later
time stalls the agent until then. Fleet resumes it when the time passes, and it can
be resumed earlier. Other failures, including limits without `Retry-After`, are
retried with backoff.

Responses are not stored by the API. Reasoning and compaction state are retained
in Fleet's history. Compaction, continuation recovery, provider tools and image
encoding are handled by `fleet-models`. Images are read through the host's blob
capability. Filesystem and process access are not required.
