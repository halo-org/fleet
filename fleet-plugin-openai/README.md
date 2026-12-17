# OpenAI plugin

Provides Codex models with a ChatGPT subscription and OpenAI models with an API
key. Install the plugin once and create a separate provider for each service or
account. They share the Responses implementation in `fleet-models`, not credentials.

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

## Codex

Create a provider with `PUT /providers/codex`:

```json
{
  "plugin": "openai",
  "config": {
    "service": "codex",
    "provider_id": "work",
    "models": [
      {
        "name": "gpt-6.1-sol",
        "context_window": 1050000,
        "compaction_threshold": 400000
      }
    ]
  },
  "capabilities": {
    "http": ["https://chatgpt.com"],
    "credentials": true,
    "blobs": true
  }
}
```

Use **Sign in with ChatGPT** on `codex:codex` in Fleet connections. This uses
Codex OAuth and the fixed Codex backend on `chatgpt.com`. Fleet handles PKCE,
token exchange and renewal. No Codex CLI or server-side login is needed.

A Fleet app should pass the registered `redirect_uri` from `GET /connections` when
starting authorization. It can listen at `http://127.0.0.1:1455/auth/callback`
on the browser's machine or ask for the final URL from the address bar if the
browser cannot connect. Submit the full URL to Fleet's
[callback endpoint](../fleet/README.md#clients). With an explicit redirect URI,
Fleet does not bind a port on the server. Otherwise Fleet listens on port 1455,
so only one server-side Codex sign-in can be pending on the same host.

A Codex connection stays bound to the first user who signed in, even after
sign-out. To switch users, create a separate provider or delete and recreate
the provider. Choose a different `provider_id` for the new account.

## OpenAI API

Create a provider with `PUT /providers/openai`:

```json
{
  "plugin": "openai",
  "config": {
    "service": "api",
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

Set an API key on `openai:api` in Fleet connections. The API service defaults
to `https://api.openai.com/v1`. Only this service accepts a `base_url` override.
The URL must match an approved HTTP origin and receives the API key.

## Configuration and upgrades

The plugin's [setup](../fleet/README.md#setup) schema describes the provider
config and previews the required HTTP origin, credentials and blob access. Set
the model names and limits for the account. Each model also accepts an
`extensions` object. Keep `provider_id` stable for compatible saved state and
change it for endpoints or accounts whose state cannot be shared. Fleet prefixes
it with `codex:` or `api:` in model provenance so switching services won't replay
incompatible encrypted reasoning or checkpoints. Fleet can rebuild context from
available history and compact it again if it fits the new model.

**Upgrading from token sharing:** existing configs without `service` must be
updated. Keep the provider name to preserve role references. For Codex, set
`service` to `codex`, remove `base_url` and change the HTTP grant to
`https://chatgpt.com`. For an API key, set `service` to `api`. Include each
changed config and grant in an [installed plugin upgrade](../fleet/README.md#upgrading-plugins)
or replace the provider after updating a bundled plugin. The old `chatgpt`
connection is removed with its saved credentials. Sign in again or supply a key.
Old events are unchanged. The new provenance means Fleet omits old encrypted
reasoning, rebuilds incompatible checkpoints from history and groups new usage
separately in `GET /usage`.

## Roles

A role selects a model and its runtime options:

```json
{
  "model": {
    "name": "codex:gpt-6.1-sol",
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

## History and compaction

Both services stream over HTTP with `store: false`. The API service uses
`/responses/compact` and replays the returned window. Codex uses the agent ID
for session affinity and prompt caching. Its system prompt comes first or just
after the last checkpoint. For remote compaction V2, Fleet appends any compaction
instructions and a `compaction_trigger` to the same input and waits for the
completed response, encrypted checkpoint and token usage.

A background call can finish after a checkpoint replaced its call or detach.
If the request no longer has
an unanswered function call for that result, the plugin sends its content in
place as a user message labeled as a tool result. The checkpoint does not give
the plugin the task handles to name it.

## Attachments

Explicit attachments carry `fleet://blob/<decimal>` references. Bare references do not load
bytes. A deleted attachment becomes a note. Other blob failures propagate. The plugin uses
blob access and the configured HTTP origin, not process or filesystem access.

For `gpt-6.3-astra` and its suffixed variants, audio is inline and video uses hosted
`video_read`. Other models receive audio and video by reference, without uploading them.
Audio and video in a tool result follow its function output in a user message.

Video sends the entire MP4 to the service's `/files` endpoint with purpose `user_data` and
one-hour expiry. Fleet caches up to 128 file IDs per provider, even when the model does not
read the video. It checks the source blob and remote copy before reuse. Expired copies are
uploaded again. After cache eviction or restart, Fleet can still reuse a retained read's ID.
Deleting a Fleet blob does not revoke a copy already sent. Hosted calls and metadata replay
only with the same model and provider. Fleet does not store returned frame or audio samples
in history. A later request can ask for the video again.

The service must accept hosted reads alongside any other tools offered by the role. This
combination is unverified. Fleet does not disable function tools or change parallel calling.
Codex tries multipart uploads at `/backend-api/codex/files` on its own origin. This endpoint
is unconfirmed. If it returns 404, 405, 415 or 501, the model gets a reference and a note
instead. Other upload failures and rejected Responses requests remain provider errors.

Generation and compaction include the newest images and audio that fit within 1,500 parts and
40 MiB before base64 encoding. Each occurrence counts. Individual audio data URLs must also
fit in 50 MiB after encoding. Fleet does not decode tracks to check provider duration or
codec limits. A separate 40 MiB budget applies to distinct videos. Omitted attachments retain
their references. Original messages and blobs are unchanged. Omitting older media can reduce
prompt cache reuse from that point in the conversation.
