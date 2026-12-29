# OpenAI plugin

Use your ChatGPT plan, Codex allowance or OpenAI API key. Install the plugin
once and create a separate provider for each service or account. They share
the Responses implementation in `fleet-models`, not credentials.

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

## ChatGPT

For [Sign in with ChatGPT plan usage](https://developers.openai.com/siwc/token-sharing-open-source/),
create a provider with `PUT /providers/chatgpt`. Use a model available to your
account and set its limits. For example:

```json
{
  "plugin": "openai",
  "config": {
    "service": "chatgpt",
    "provider_id": "personal",
    "models": [
      {
        "name": "gpt-6.3-astra",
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

Choose **Continue with ChatGPT** on `chatgpt:chatgpt-plan` in Fleet connections.
Authorize identity (`openid profile email`), renewal (`offline_access`) and
plan usage (`resource.invoke chatgpt.tokens.use.direct`). Select
`chatgpt:gpt-6.3-astra` in a role. Eligible requests use your plan, not API
billing. Manage access and limits in [ChatGPT settings](https://chatgpt.com/settings/usage).
This preview is for open-source, locally hosted or self-hosted use.

Fleet handles PKCE, dynamic registration, ID token verification and renewal.
It sends its stable host ID on each sign-in and the Fleet name hint only at
registration. The issued client ID stays with that user and workspace, even
after sign-out. Use separate providers and `provider_id` values for different
accounts or workspaces. Fleet can listen on an available loopback port, or a
client can pass `http://127.0.0.1:<port>/auth/callback` with its chosen port
and submit the full [callback URL](../fleet/README.md#clients). Do not pass port 0.

The plugin only needs the API origin, credentials and blobs. Fleet contacts
`auth.openai.com` itself. There is no API key, client secret, custom `base_url`
or billing fallback. Fleet checks `chatgpt.tokens.use.direct` before releasing
the access token. **Host limitations:** if the exchange omits `scope`, Fleet
assumes the requested scopes were granted. It does not send a retained
`id_token_hint` on reauthorization, offer a separate reconsent flow, or recognize
all provider-specific refresh errors as sign-out. Revocation on sign-out is
best effort. If needed, disconnect the app in ChatGPT settings.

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
it with `chatgpt:`, `codex:` or `api:` in model provenance so switching services
won't replay incompatible encrypted reasoning or checkpoints. Fleet can rebuild context from
available history and compact it again if it fits the new model.

**Upgrading:** existing `api` and `codex` providers need no config changes.
For older token-sharing configs without `service`, keep the provider name to
preserve role references. For ChatGPT, set `service` to `chatgpt`, remove
`base_url` and grant `https://api.openai.com`. The new `chatgpt-plan` connection
does not reuse the old `chatgpt` credentials or client registration. For Codex, set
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

On `chatgpt`, use a fixed effort or leave it unset. Omit `speed`: the plugin
rejects service tier overrides locally rather than silently ignoring them.
`web_search` depends on model and workspace policy. No other hosted tools are
offered on this service. See [preview limitations](https://developers.openai.com/siwc/token-sharing-open-source/preview-limitations).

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

If OpenAI declines generation with `cyber_policy`, Fleet ends the turn as `refused`
instead of retrying the same request. It does not commit a model response or run
any tool calls from that generation. A refusal in an otherwise successful text
response is still a regular reply.

If a ChatGPT plan's usage limit gives a later reset time, it stalls the agent until
then. Otherwise, a request answered with HTTP 429 or 503 and a `Retry-After` header
naming a later time stalls it until then. Fleet resumes the agent when the time
passes, and it can be resumed earlier. Billing errors, spend limits, a ChatGPT
workspace without credits and a plan that does not include the model stall the agent
until it is resumed. Fix the account first. Unclassified failures, including
limits without a time, are retried with backoff.

ChatGPT plan admission and stream errors do not switch services. An explicit
`subscription_sharing_usage_limit_exceeded` stalls the agent until the supplied
retry time or manual resume. Check the app's limit in ChatGPT settings. A plan
eligibility, permission, route or capability rejection needs a change before
resuming. Temporary usage checks follow the usual backoff.

## Persistent reasoning

For GPT-6.3 Astra on the OpenAI API service, select persistent reasoning instead
of a fixed effort:

```json
{
  "model": {
    "name": "openai:gpt-6.3-astra",
    "config": { "effort": "persistent" }
  }
}
```

OpenAI gives the model a 24-hour window, not a minimum runtime. Waiting for
Fleet tools counts against the deadline. Fleet adds OpenAI's hosted clock and
replays timing items in order. Returning tool results, steering the agent and
compacting context do not request more time. A new user turn after a final
answer starts another window. Fleet does not automatically renew deadlines.

An explicit `reasoning_deadline_exceeded` stalls the agent without ending the
turn. To continue, switch to a fixed effort or another model and resume. Fleet
omits the timing items and rebuilds incompatible checkpoints from available
history. Resuming alone does not request an extension. Other rejections, including
unclassified HTTP 400 errors, follow the usual retry policy.

Fleet rejects `persistent` on the ChatGPT and Codex services before sending a
request. Remove `effort` or choose a fixed effort, then resume any stalled agents.

## History and compaction

All three services stream over HTTP with `store: false`. Fleet sends a nonempty role
prompt as a developer message before the conversation.

On the API service, Fleet marks the end of this message as a prompt cache
breakpoint for GPT-5.6 and later. Agents with the same model, tools, role prompt,
reasoning effort and service tier can share this prefix. Automatic caching stays
enabled for the conversation. `/responses/compact` receives the same input,
tools, reasoning settings and service tier as generation. Fleet replays the
returned window intact and adds the developer message after it if missing.
If the window still contains an old role prompt, Fleet rebuilds from available
history instead of sending conflicting instructions. Early context may be lost
if the full history no longer fits.

ChatGPT uses `POST https://api.openai.com/v1/responses` for generation and
explicit compaction. Fleet sets only `Authorization: Bearer <access_token>`,
`Content-Type: application/json`, `Accept: text/event-stream` and `session-id`.
The session ID is the Fleet agent ID and stays the same on retries. In tests
with ChatGPT plan usage on `gpt-6.3-astra`, prompt cache hits required
`session-id`. Adding `prompt_cache_key` did not improve reuse, so Fleet omits
it along with cache breakpoints and retention overrides. Fleet sends history
and requests encrypted reasoning for replay without a stored response ID or
`max_output_tokens`.

Codex uses the agent ID for both `session-id` and `prompt_cache_key`.

On ChatGPT and Codex, Fleet appends any compaction instructions and a
`compaction_trigger` to the same input. It requires one encrypted checkpoint
and a completed stream with token usage. There is no fallback to automatic
compaction. The developer message goes immediately after the checkpoint on
replay.

A background call can finish after a checkpoint replaced its call or detach.
If the request no longer has
an unanswered function call for that result, the plugin sends its content in
place as a user message labeled as a tool result. The checkpoint does not give
the plugin the task handles to name it.

## Attachments

Explicit attachments carry `fleet://blob/<decimal>` references. Bare references do not load
bytes. When resolving media for direct input, a deleted attachment becomes a note and
other blob failures propagate. The plugin uses blob access and the configured HTTP
origin, not process or filesystem access.

ChatGPT accepts images but receives audio and video by reference only, even
on Astra. Standalone audio is inline for `gpt-6.3-astra` and its suffixed
variants on the API and Codex services.
When a tool returns supported audio or video, the media follows the function output in a
user message.

On the API service, Astra uses client-side `video_read` from the first request so attaching
an MP4 does not change the tool list. The plugin sends a stable video reference and handles
metadata and interval requests internally. Only explicitly attached recordings can be
inspected. The original MP4 is not uploaded. The host supplies timestamped JPEGs and WAV
clips through the [media capability](../fleet/README.md#plugin-access).

Codex does not accept `video_read`. All Codex models receive video by reference only.
Non-Astra models on all services receive both audio and video by reference. The text
block gives the file name, blob URI, media type and a note about unsupported direct
input. Fleet does not load or sample these recordings. The original attachment remains
in history for tools and model switches.

Compatible history keeps the original calls, metadata and a digest of each successful
read, not inline samples. Stateless requests resend the observations. Cached extractions
avoid decoding again and unchanged observations preserve the prompt prefix. If a read
cannot be reproduced exactly the model gets a note instead. Compaction can remove
observations but keeps access to the original recording. Switching models reinterprets
attachments without rewriting the stored history.

Generation and compaction include the newest images and audio that fit within 1,500 parts and
40 MiB before base64 encoding. Each occurrence counts. Individual audio data URLs must also
fit in 50 MiB after encoding. Fleet does not decode tracks to check provider duration or
codec limits. A separate 40 MiB budget applies to encoded video observations before base64,
including replay. Native reads replay newest first, reserving 16 MiB for new observations.
A generation can perform up to 32 rounds of native video reads. Omitted attachments retain
their references. Original messages and blobs are unchanged. Omitting older media can reduce
prompt cache reuse from that point in the conversation.
