# Provider-native sign-in: offline probe

**One optional sign-in per configured provider, not a new credential kind.** A trusted harness
plugin knows how to install its CLI and drive its login. An existing workspace provider supplies a
separate, durable environment for that provider instance. Fleet routes typed prompts and answers.
Only the CLI handles provider tokens. No shell, terminal, command parameters or log stream for the UI.

This is an executable API sketch, **not** a change to the Fleet binary or WIT. It pairs with
[Fleet Web on the scratch branch](https://github.com/halo-org/fleet-web/tree/scratch/native-sign-in-ae49d938).
The registry and Sprites are simulated. The child process, pipes, HTTP, Web proxy, access review
and sign-in controls are real. No real sign-ins, plugins downloaded, or provider calls.

## Try it

Use Node 24.2+ (tested on 26). From Fleet:

```sh
node --test probes/native-sign-in/server.test.mjs
node probes/native-sign-in/server.mjs
```

Or run the tests isolated on Linux with unprivileged user namespaces and iproute2:

```sh
env -i PATH="$(dirname "$(node -p process.execPath)"):/usr/sbin:/usr/bin:/bin" \
  unshare -rn sh -ec 'ip link set lo up; node --test probes/native-sign-in/server.test.mjs'
```

In another terminal in Fleet Web, after `npm ci`:

```sh
HOST=127.0.0.1 PORT=3300 FLEET_API_URL=http://127.0.0.1:13380 npm start
```

Use a fresh browser profile. Loopback only, **no authentication**. Do not expose this fixture,
use real secrets or point a production client at it.

1. Open `http://127.0.0.1:3300/#new-plugin`. Name it `harness`, address `oci://example.invalid/harness`.
   **Check → Install**. The demo hashes the local adapter, not a WASM component.
2. **Add provider** → name it `demo`. Leave **Ask for a code** on. **Review access** → choose
   `sprites` under **Dedicated environment** → **Create**. This grant is not a host process,
   directory, Sprites API key or permission to use agent workspaces.
3. **Sign in** starts the fake CLI. Inspect the link (intentionally `.invalid`, don't visit it).
   Try **Cancel sign-in**, then start again. Type `DEMO-42` and press Enter. A different code
   fails. Try reloading while waiting: the prompt returns but unsent input does not.
4. Add another provider with the switch off. This one has its own home. Simulated browser
   approval completes after three seconds without accepting a code. Stop with Ctrl+C.

Only installation and creation are simulated, not editing, deletion, upgrades, logout, real
agent traffic or refresh after session expiry. The demo runs **only** the checked-in fake CLI
locally with an empty temporary working directory and only HOME in its environment. This is
not isolation from the host. A marker stands for CLI state; a fresh status process checks it
on exit, including after cancellation. Normal shutdown removes the directories. A crash can
leave them behind. All API state lives in memory.

## Proposed contract

Reuse [install, preview and grants](../../fleet/README.md#providers). `GET /providers` gains
optional `environment_host: true` on a loaded workspace provider that can supply **dedicated**
environments. Do not infer that from a plugin name, imports, or just a `workspaces` export.
`POST /provider-previews` can require `environment: true`; an admin chooses one eligible host
and approves `capabilities: {"environment":"sprites"}` on provider PUT. Refuse a missing or
ineligible binding. No VM on preview or status read. Advertise `native_sign_in: true` only
on supporting, configured providers. Existing Connections can coexist unchanged.

Under `/providers/{name}/sign-in`, with `If-Match` of the provider version, `Cache-Control: no-store`:

| Request | Meaning |
| --- | --- |
| `GET` | Current state. Also recovers a lost reply or page reload. |
| `POST` without body | Start one attempt. Reject a simultaneous start. |
| `POST /{id}/code` with `{"code":"DEMO-42"}` | One bounded code, only when asked, delivered as one stdin line, never in argv, a URL or config. |
| `DELETE /{id}` | Request stop. Poll until reconciled; not logout or revocation. |

Responses are `{"status":"idle"}` or `{id,status}`. `pending` optionally carries `url` and
`needs_code` together. Only the expected HTTPS challenge is accepted by this adapter. No raw
stdout, stderr, credentials or plugin errors in responses. The code slot closes before writing;
no automatic mutation retry. `complete`, `failed`, `cancelled` and `expired` drop the prompt.
Timeout is five minutes independent of polling. Web polls once per second on the provider page;
leaving stops reads, not the attempt. One current attempt shared by this demo's clients; the ID
fences late submissions and cancels. A real multi-admin deployment needs authenticated ownership
and authorization of reads too. Treat URLs and codes as sensitive even though neither is a token:
TLS, no request logging, persistence, traces, background link opening or clipboard inspection.

## Why not Connections? What still needs building?

- [Authentication WIT](../../fleet-wasm/wit/authentication.wit) declares API keys or OAuth.
  [Connections](../../fleet/README.md#connections) makes Fleet the OAuth client: PKCE, callback,
  exchange, stored credentials, refresh, revocation. Web's pasted **redirect URL** and Android's
  `SignIns`/`ConnectionCards` finish that exchange. A CLI code belongs to a particular running
  process, not `/credential` or `/callback`. The Sprites provider still uses its **own** existing
  connection; never hand its management key to the harness.
- Keep [setup](../../fleet-wasm/wit/setup.wit) declarative. In production add opt-in discovery
  and a small typed plugin operation (start/status/code/cancel with the same states), not a
  general plugin RPC. Route it from the authenticated Fleet application, not core or agent tools.
  Bind the **approved** harness digest and workspace provider incarnation as well as config version;
  the demo has immutable entries. Fence edits, upgrades, replacements and stale workers. Reapprove
  changes before handing a new plugin a signed-in home. Separate sign-out, destruction and cost
  policy are necessary before shipping. Don't presume a lost response stopped the process.
- Today `workspaces` is a list of providers for [acting tools](../../fleet-wasm/src/wasm_tools.rs).
  [Exec](../../fleet-wasm/wit/workspaces.wit) takes complete stdin and returns on exit;
  [Sprites](../../fleet-plugin-sprites/src/exec.rs) spools output. A worker can hold state, but
  cannot turn that into interactive stdin. Don't mint an agent, borrow its environment, or run
  host setup. Add a provider-scoped runner capability on willing hosts: provision a private VM
  independent of role/agent release, bootstrap a pinned plugin-supplied profile, reuse the CLI's
  home for model calls. Exclude that VM from shared Sprite names and agent access (use a separate
  security boundary if necessary). A supervised helper could expose bounded challenge/status,
  one answer and stop over finite calls. Verify sleep, timeouts, stale processes and cleanup.
- The adapter must match each supported CLI version and verify login independently, not just
  parse arbitrary terminal text. [agy](https://antigravity.google/docs/cli/reference) documents
  `agy login --no-browser` and `agy login --status`. [Claude Code](https://code.claude.com/docs/en/cli-reference)
  documents `claude auth login` and `claude auth status`. Neither was run. Verify whether remote
  login works, URL origins, input alphabet, TTY, callbacks and policy per version. A loopback-only
  flow that needs a browser on the VM is **not** solved by this API.
- Android needs `Registry.kt`/`ProviderRequests.kt` discovery and requests, `Access.kt` and
  `AccessReview.kt` single-host approval, and a separate provider page item alongside
  `ConnectionCards.kt`. Use a lifecycle-bound poll with GET on return, explicit external browser,
  masked ephemeral code, cancel and check-status recovery. No OAuth address prefill. Update
  `PARITY.md` with implementation. Android is read-only in this experiment.
