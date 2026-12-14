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

Async tools are marked as async functions. When a call that is not async continues
in the background, the output it gave then becomes the function's output, and its
later result follows as a user message. A message from one of the agent's tool
calls is also a user message. Fleet
[names the call's tasks](../fleet/README.md#message-origins) in both.

If a ChatGPT plan's usage limit gives a later reset time, it stalls the agent until
then. Otherwise, a request answered with HTTP 429 or 503 and a `Retry-After` header
naming a later time stalls it until then. Fleet resumes the agent when the time
passes, and it can be resumed earlier. Billing errors, spend limits, a ChatGPT
workspace without credits and a plan that does not include the model stall the agent
until it is resumed. Fix the account first. Other failures, including limits without
a time, are retried with backoff.

The plugin uses the public Responses API with `store: false`. It sends the same
`session-id` for each request from an agent, using the agent's ID. The role's
system prompt comes first, or just after the last checkpoint, so it can be
cached with the history. Cache reuse depends on the model and how much of the
prompt is unchanged.

When Fleet requests compaction, the plugin appends any compaction instructions
and a `compaction_trigger` to the same input. It waits for the completed
response and its token usage. If the subscription rejects the trigger as an
unsupported capability, the plugin requests automatic compaction instead. It
stops at the first complete encrypted checkpoint, before generation continues.
Automatic compaction requires at least 1,024 input tokens. Usage is unavailable
on this path and recorded as zero. Fleet retains the checkpoint in its history
and sends it in place of the compacted input. A background call can finish after
its call or detach was replaced by a checkpoint. If the request no longer has
an unanswered function call for that result, the plugin sends its content in
place as a user message labeled as a tool result. The checkpoint does not give
the plugin the task handles to name it.

Explicit images carry `fleet://blob/<decimal>` references and a Markdown hint.
A reference in text alone never loads pixels. A deleted image becomes a note
in the request. Other blob failures still propagate.

Images are read through the host's blob capability. Filesystem and process
access are not required. Generation and compaction include the newest images
that fit within 1,500 images and 40 MiB of image data before base64 encoding.
Each occurrence counts. The plugin replaces older images with a note in the
request, keeping their text references. The original messages and blobs are
unchanged. Replacing an older image can limit prompt cache reuse from that
point in the conversation.
