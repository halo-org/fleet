# Fleet configuration

Fleet reads `config.json` from its platform config directory.
On Linux this is `$XDG_CONFIG_HOME/fleet`, or `~/.config/fleet`.
On macOS it is `~/Library/Application Support/fleet`.
On Windows it is `%APPDATA%\fleet`.

Set `FLEET_DIR` to an absolute path to keep everything in one place instead. Fleet then uses its
`config`, `data` and `cache` subdirectories, so `config.json` is at `$FLEET_DIR/config/config.json`.

`FLEET_ADMIN_TOKEN` is required to start the server. It must be at least 32 characters from
`A-Za-z0-9-._~+/=`. Clients send it as a bearer token or sign in through `POST /session`.

```json
{
  "listen": "127.0.0.1:1337",
  "plugins": {
    "models": {
      "path": "./plugins/models.wasm"
    }
  }
}
```

`plugins` lists the bundled plugins by their [names](#names-and-titles). Local component
paths are relative to the config directory.
A path can name a component or a core module with an embedded component type, such
as a `wit-bindgen` plugin built by cargo for `wasm32-unknown-unknown`.
Fleet compiles each plugin once at startup and shares it between the providers
using it. A plugin that cannot be read or compiled is reported, and its providers
fail to load. Restart Fleet after changing bundled plugins. Plugins can also be
[installed](#installing-plugins) while Fleet runs.

`release_settled_workspaces_after_ms` releases a root agent's workspace once the
agent has been settled this many milliseconds, as described in
[Workspaces](#workspaces).

`tool_access_budget_bytes` limits [call state](#call-state) and [tool access](#tool-access)
receipts within each driving call. It defaults to 67108864, which is 64 MiB.

`public_url` is the URL at which browsers reach Fleet's HTTP API, such as
`https://fleet.example.com`, or `https://fleet.example.com/api` when a front end
serves the API below a path. It uses `http` or `https` with a host and no query,
fragment or credentials, and a trailing `/` is ignored. It defaults to
`http://127.0.0.1:` and the `listen` port, which works when the browser runs on
the same machine. When `listen` uses port 0 there is no default, and automatic
sign-in fails until `public_url` is set. Fleet still serves its routes at its own
paths, such as `/oauth/callback`; the URL only determines how they appear to
browsers and authorization servers.

`oauth_client_metadata_url` names a shared client metadata document for a
`public_url` on 127.0.0.1, as described in [Clients](#clients). It uses `https`
with a path and no query, fragment or credentials.

## Names and titles

Fleet checks names, titles and descriptions when the API, the roles plugin, the skills
plugin or the registry plugin writes them, and when it reads `config.json` or the sandbox's
seed files. Stored roles, skills, providers, plugins and agents are not checked when read,
so those written under earlier rules still load and run, but they must follow these rules to
be written again. A plugin's connections are checked each time a provider of it loads.

- Plugin, provider, role, role parameter, skill, connection and sign-in method names
  have 1 to 64 ASCII letters, digits, `-` or `_`.
- A role's tool and toolkit aliases follow the same rule and may not contain `__`.
- A role names its model, tools, toolkits and workspace by a provider name, `:` and
  the provider's item, such as `work:example`. The item has 1 to 256 characters
  without whitespace or control characters, and may contain `:`.
- Titles of roles, role parameters and agents are one line of 1 to 100 characters
  without control characters, line or paragraph separators, or leading or trailing
  whitespace. Titles the agents plugin gives subagents are not checked.
- Descriptions of roles and role parameters have at most 2000 characters without
  control characters other than newlines.

## Providers

A plugin is a WebAssembly component. A provider is a named instance of a plugin with
its own configuration and capabilities, so providers of one plugin have their own
config and approvals. Plugins are bundled in `config.json` or installed through the
API. Fleet stores providers in `providers/providers.db` in its data directory, which
only its owner can access on Unix, and they are managed through the API. To create one:

```sh
curl -X PUT http://127.0.0.1:1337/providers/work \
  -H "Authorization: Bearer $FLEET_ADMIN_TOKEN" \
  -H "Content-Type: application/json" \
  -H "If-None-Match: *" \
  -d '{
    "plugin": "models",
    "config": {},
    "capabilities": {
      "http": ["https://api.example.com"],
      "credentials": true
    }
  }'
```

### Plugins

`GET /plugins` lists the bundled and installed plugins. Bundled plugins come from
`plugins` in `config.json` and change when Fleet restarts. Installed plugins are
installed, upgraded and removed while Fleet runs, as described in
[Installing plugins](#installing-plugins). Installed plugins cannot take the name of a
bundled plugin, and bundled plugins cannot be written or deleted through the API.

The list has each plugin's `name`, its `source` of `bundled` or `installed`, its
`status` of `loaded` or `failed` with an `error`, and its `schema` when it has one, as
described in [Setup](#setup). Remote and installed plugins have their `url`, and their
`sha256` when it is pinned. Installed plugins also have their `version`. A loaded
plugin lists in `imports` the interfaces its component imports that contain functions,
named as the component names them, such as `fleet:providers/process@0.0.0` or
`wasi:http/client@0.3.0`, in order. Interfaces imported only for their types are left
out. Imports show what a component can ask for, not what it is granted.

### Provider records

A provider references a plugin by name, passes it an arbitrary JSON `config` object
and approves the [capabilities](#capabilities) it may use. Both default to empty.
The provider name is its namespace and credential scope. A model named `example` from the `work`
provider is addressed as `work:example`.

`GET /providers` lists each provider's `name`, `plugin`, `config`, `capabilities`,
`version` and [`status`](#status). Configs can contain secrets, so `config` leaves out
the top-level properties the plugin's [schema](#setup) marks write-only, and is omitted
when the plugin has no schema.

`GET /providers/{name}/tools` returns a provider's tools and toolkits as its plugin
lists them, each sorted by name and named relative to the provider:

```json
{
  "tools": [
    { "name": "create_issue", "title": "Create issue", "description": "Creates an issue." }
  ],
  "toolkits": [{ "name": "default", "tools": { "create_issue": "create_issue" } }]
}
```

A tool has a `title` when its `fleet.title` extension is a string, and a `description`
when it has one. Schemas and other extensions are left out. A toolkit maps each alias
to one of the listed tools. The provider's list is reused as when a role's tools are
loaded, as described in [Toolkits](#toolkits). A provider without tools has empty
lists, and an unknown provider returns `provider_not_found`. A provider that failed to
load returns `provider_failed` with status 502 and its `error` from `GET /providers`.
So does a listing that fails without an earlier list, with the error and its causes,
which can include the plugin's own text.

### Setup

`POST /provider-previews` returns the access a config requires without changing
anything, so it can fill in the `capabilities` of a new or changed provider. Its body
has a `plugin`, a `config` that defaults to empty as in `PUT /providers/{name}`, and an
optional `name`:

```json
{
  "plugin": "openai",
  "config": {
    "service": "api",
    "provider_id": "openai",
    "models": []
  }
}
```

```json
{
  "requirements": {
    "blobs": true,
    "databases": false,
    "http": ["https://api.openai.com"],
    "websockets": [],
    "filesystem": [],
    "process": false,
    "workers": false,
    "credentials": true,
    "workspace": false,
    "workspaces": false,
    "roles": false,
    "skills": false,
    "agents": false,
    "agent_tasks": false,
    "tool_calls": false,
    "tool_access": false,
    "registry": false
  }
}
```

`requirements` has the shape of `capabilities`, except that `filesystem` mounts have
only a `guest_path` and `read_only`, and `workspace` and `workspaces` are booleans.
The administrator chooses the host paths, the [provider workspace](#provider-workspaces)
for models and workers and the workspace providers available to tools. With the `name` of a stored
provider of the same plugin, write-only properties the config omits are first taken
from that provider, as when replacing it. The secrets of a provider of another plugin
are never used. A config the plugin rejects, an unknown plugin and a plugin that could
not be loaded return `invalid_request`.

Plugins describe their providers by exporting `fleet:providers/setup@0.0.0`. `schema`
returns a JSON Schema of the provider config, and `requirements` returns the access a
config needs, or fails with a message if the config is invalid. Fleet calls them on a
separate instance with nothing granted, never on a running provider: `schema` once
with an empty config when the plugin loads, and `requirements` with the config being
written or previewed. Each call has ten seconds of wall-clock time, including time the
component spends waiting on the host. `requirements` is omitted from a preview when the
plugin does not export setup. Fleet checks requirements with the
rules for capabilities and reports invalid ones as an error naming the plugin.

Requirements are a proposal. Fleet never applies or stores them or compares them with
a provider's capabilities, which whoever writes the provider still chooses. As with
role parameters, schemas guide the form, and Fleet does not validate configs against
them. A top-level property marked `"writeOnly": true` is a secret that
`GET /providers` withholds.

Listings withhold the properties the plugin's current schema marks write-only, so a
stored value is listed once the schema no longer marks it, as after an upgrade. The
stored config, secrets included, is passed to the provider's own plugin whenever Fleet
loads the provider or asks for its requirements.
That includes a new component of the same plugin name, in a
[plugin preview](#installing-plugins) with a `name` or an [upgrade](#upgrading-plugins).
Text a plugin returns, such as requirements, error messages and the load errors in
`GET /providers`, is the plugin's own and may reflect its config.

### Writing providers

`PUT /providers/{name}` creates a provider with `If-None-Match: *` or replaces one
with `If-Match` and the quoted version. Fleet asks the plugin for the
[requirements](#setup) of the config, loads the provider and asks it for its
connections before changing anything, so a provider that cannot be loaded is
rejected with `invalid_request` and the stored and running providers stay as they
were. `DELETE /providers/{name}` requires `If-Match`. A changed or missing provider
returns `precondition_failed`. Versions are unique within the store, so a recreated
provider does not match an earlier version.

When a provider is replaced with the same plugin and that plugin has a schema, each
write-only top-level property that the `config` omits keeps its stored value, so a
config read from `GET /providers` can be edited and written back. A write-only
property given as `null` is removed. Nested properties are not merged. A provider
replaced with another plugin keeps nothing of its old config. Writing the stored
provider again, after this merge, succeeds without changing its version if the plugin
still accepts its config.

Changes apply from the next call, and calls already running finish on the
provider they started with. Replacing or deleting a provider stops its workers,
so running calls that still need them fail, and ends its access to credentials.
Pending sign-ins are cancelled. Connections whose names remain keep their saved
credentials. When a provider loads, at startup or through the API, the saved
credentials of connections it no longer has are deleted. Deleting a provider
deletes the saved credentials and client registrations of all its connections.
Anything a provider created outside Fleet, such as a VM, is left in place.

### Installing plugins

Plugins can be installed while Fleet runs from an HTTP or HTTPS URL or an OCI
reference, as for [remote plugins](#remote-plugins). Preview the component, install it
with the SHA-256 the preview returns, then create its providers. Fleet stores
installed plugins with the providers, each pinned to the SHA-256 of its component,
and caches components by digest. A plugin keeps its pinned component until it is
upgraded. Fleet never follows a URL or tag on its own.

`POST /plugin-previews` downloads a component, caches it if it compiles and describes
it without changing anything else. Its body has a `url` and an optional `name` of a
plugin whose providers to describe:

```json
{
  "url": "oci://ghcr.io/owner/name@sha256:<manifest-digest>",
  "name": "custom"
}
```

```json
{
  "sha256": "<component-sha256>",
  "imports": ["fleet:providers/configuration@0.0.0", "fleet:providers/roles@0.0.0"],
  "schema": {
    "type": "object",
    "properties": {
      "write": { "type": "array", "items": { "type": "string" } }
    }
  },
  "providers": [
    {
      "name": "work",
      "current": {
        "blobs": false,
        "databases": false,
        "http": [],
        "websockets": [],
        "filesystem": [],
        "process": false,
        "workers": false,
        "credentials": false,
        "workspace": false,
        "workspaces": false,
        "roles": "read",
        "skills": false,
        "agents": false,
        "agent_tasks": false,
        "tool_calls": false,
        "tool_access": false,
        "registry": false
      },
      "proposed": {
        "blobs": true,
        "databases": false,
        "http": [],
        "websockets": [],
        "filesystem": [],
        "process": false,
        "workers": false,
        "credentials": false,
        "workspace": false,
        "workspaces": false,
        "roles": "read",
        "skills": false,
        "agents": false,
        "agent_tasks": false,
        "tool_calls": false,
        "tool_access": false,
        "registry": false
      }
    }
  ]
}
```

`imports` and `schema` are as in `GET /plugins`, and `providers` is present only
with a `name`. It lists each stored provider of that plugin with the
[requirements](#setup) of its config under the plugin as it is, as `current`, and
under the previewed component, as `proposed`. `current` is omitted when it is not
available, and `proposed` when the component does not export setup. When the
component rejects the config, `error` has its message instead of `proposed`. A
component that cannot be downloaded or compiled returns `invalid_request`.

`PUT /plugins/{name}` installs a plugin with `If-None-Match: *` and a body with its
`url` and `sha256`. `sha256` is the SHA-256 of the component a preview returned, which
differs from an OCI manifest digest. Fleet takes the component with that SHA-256 from
the cache, so a write after a preview installs the previewed component. Otherwise it
downloads the component from `url` and rejects it if its SHA-256 differs, as when a
tag has moved since the preview. Fleet downloads again whenever the cache lacks the
component, such as at startup, so prefer OCI references by digest, which always name
the same component.

`DELETE /plugins/{name}` requires `If-Match`. It removes an installed plugin only
when no stored provider uses it, and otherwise returns `invalid_request` listing the
providers. The component stays in the cache.

As with `fleet lock`, Fleet downloads components on behalf of whoever holds the
admin token or [registry](#plugin-access) write access, so use HTTPS unless the network
is trusted. Installing a plugin grants
nothing, and a component's unapproved imports give it no access beyond binding
[task handles](#tool-calls).

### Upgrading plugins

`PUT /plugins/{name}` with `If-Match` and the quoted version of an installed plugin
upgrades it, and can change its providers at the same time:

```sh
curl -X PUT http://127.0.0.1:1337/plugins/custom \
  -H "Authorization: Bearer $FLEET_ADMIN_TOKEN" \
  -H "Content-Type: application/json" \
  -H 'If-Match: "12"' \
  -d '{
    "url": "oci://ghcr.io/owner/name@sha256:<manifest-digest>",
    "sha256": "<component-sha256>",
    "providers": {
      "work": {
        "version": "7",
        "capabilities": { "http": ["https://api.example.com"] }
      }
    }
  }'
```

Every stored provider of the plugin is loaded from the new component as if it
were written with `PUT /providers/{name}`: Fleet checks its requirements and asks it
for its connections. `providers` optionally replaces the `config` or `capabilities`
of some of the plugin's providers. A replacement that omits `config` keeps the
stored config as it is, and one that omits `capabilities` keeps the stored grants.
A `config` it gives follows the rules of `PUT /providers/{name}`, judging write-only
properties by the new component's schema. Each replacement has the `version` of its
provider from `GET /providers`. If any of them differs, the write returns
`precondition_failed` naming the provider and nothing changes. Grants change only as
`providers` says.

If the component or any provider fails, or `providers` names a provider of another
plugin or none, the write returns `invalid_request` naming what failed and nothing
changes. Otherwise the plugin and changed providers are stored together with new
versions, and the providers are swapped as when they are replaced. The store is the
source of truth: if Fleet stops while swapping an upgrade in, it loads the stored
plugin and providers when it starts again.

Installing a plugin works the same way for stored providers that already name it,
such as those of a removed bundled plugin: they are loaded from the new component,
and `providers` can replace them, for example to fix a config the component rejects.
Writing the installed plugin again without changes, as when retrying
a write that succeeded, succeeds whatever the versions and keeps them, and loads the
plugin and its providers again if any of them failed to load.

### Status

Fleet loads every plugin and stored provider at startup and starts even if some
cannot be loaded. Those that cannot be loaded have the `status` `failed` in
`GET /plugins` and `GET /providers`, with an `error` explaining why. Others have the
status `loaded`. Calls to a failed provider fail as if it did not exist.

A stored provider or installed plugin whose record this version of Fleet cannot read,
for example because it names a capability that was removed, is reported without its
contents and listed as failed with only its `name`, `version`, `status`, `error` and,
for a plugin, `source`. It can be replaced or deleted with its version like any other.
Providers naming such a plugin fail naming it, unless a bundled plugin of the same name
shadows it. A provider whose record cannot be read uses no plugin as far as Fleet can
tell, so it is left as it is when a plugin is upgraded and does not prevent removing
one.

Fleet loads installed plugins from the cache, downloads those missing from
their URLs, and verifies each against its SHA-256. A plugin that cannot be downloaded,
does not match or does not compile is listed as failed with the reason, and its
providers fail naming it. If `config.json` bundles a plugin with the name of an
installed one, the bundled plugin is used and the installed one is listed as failed
because it is shadowed. It can still be deleted. A provider that does not describe its
connections within ten seconds of wall-clock time is not loaded.

### Plugin access

Approve `"registry": true` in a provider's `capabilities` and have its component import
`fleet:providers/registry@0.0.0`. Tool calls can then list, preview, install, upgrade and
remove plugins, and list, preview, create, replace and delete providers. Use
`"registry": "read"` to allow listing plugins and providers and previewing providers. Previewing
a plugin needs write access, since it makes Fleet download a URL. Model calls and metadata
lookups receive no registry access.

Each function is the API's, with its JSON shapes, versions, validation and error messages, and
writes are serialized with the API's. Listed configs withhold write-only properties as
`GET /providers` does, and as there, requirements and error messages are a plugin's own
text and may reflect its config. In the sandbox the capability is allowed,
and the sandbox's limits on plugins and capabilities still apply. A tool call that replaces or
deletes its own provider finishes on the old provider and returns its result. Calls in flight
keep the registry access they started with. The capability applies no further policy.
[`fleet-plugin-registry`](../fleet-plugin-registry) provides tools on this interface.

Write access lets a provider grant any capability to any provider, including running programs
on the host, and install any component. It is equivalent to full control of Fleet. Give it only
to plugins and agents trusted with that.

### Capabilities

Capabilities are approved per provider and default to no access. A component may
import every interface Fleet provides, so one plugin can serve providers with
different approvals. Without approval, Fleet interfaces deny every call except
binding [task handles](#tool-calls), no directories are visible and HTTP requests
are denied. A component with imports Fleet cannot satisfy fails to load. HTTP lists the
origins that outgoing requests may use, each `http` or `https`, a host and an
optional port from 1 to 65535 without leading zeros, as in `http://127.0.0.1:8080`.
A host is a domain name, an IPv4 address or an IPv6 address in brackets. A domain
name has labels of ASCII letters, digits, hyphens and underscores, ends in a label
starting with a letter and has no trailing dot.
A host starting with `*.`, as in `https://*.example.com`, covers subdomains at
any depth but not the domain itself. Hosts are compared as text, ignoring case.
Requests to other origins, with userinfo or with hosts that are not domain names
or IP addresses are denied.

Approve `"websockets": ["wss://api.example.com"]` separately for
[`fleet:providers/websockets`](../fleet-wasm/wit/websockets.wit). Only `wss` is
allowed, with the same host and port rules as HTTPS. Neither grant implies the
other. Use exact origins for secrets. Like HTTP, this checks names, not resolved
addresses. A provider with credentials access can send keys to any approved origin.
Keep secrets out of URLs. The host accepts `Authorization`, `API-Version` and
`<vendor>-API-Version` headers (alphanumeric vendor), at most once each. This
initial allowlist excludes routing and handshake overrides. The host handles TLS,
upgrade and framing, not subprotocols, redirects, reconnects, listeners or raw sockets.

Each Wasm store can have 16 connections including pending upgrades. A separate
call such as cancellation gets its own store. Connect has a 30-second limit.
Messages are limited to 1 MiB each. Read while writing to avoid backpressure
and to drive ping and close replies. Drop disconnects without waiting for a
handshake. It does not cancel remote work. A failed send may have arrived.

When upgrading Fleet, rebuild and deploy plugins exporting `setup` with the new
`required-access` record, including installed components and pinned hashes. Old
provider records default to no WebSocket access. Review new requirements before
updating their grants. Older servers cannot read records with the new field.

Credentials enables access to that provider's saved credentials.
Filesystem access uses a `filesystem` array of mounts, whose host paths are
relative to the config directory:

```json
{
  "host_path": "./files",
  "guest_path": "/files",
  "read_only": true
}
```

Approve `"workers": true` in a provider's capabilities to let it retain private WASM
workers between calls. The component must import `fleet:providers/workers@0.0.0`
and export `fleet:providers/worker@0.0.0` alongside its normal provider interfaces.
Workers belong to a provider, not to the compiled plugin or another
namespace. Other plugins continue to use its normal interfaces.

A worker with a [provider workspace](#provider-workspaces) is available only
from model generation and compaction. Other exports, including model lookup,
cannot use it as a path to the environment.

Workers receive their provider's static capabilities, but no blob access or
ability to start nested workers. They have no automatic idle timeout; plugins may
retire idle workers themselves. Fleet stops worker admission during shutdown and
allows five seconds for cleanup before dropping their instances. Worker state does
not survive a restart. See `fleet-wasm/wit/workers.wit` for the connection contract
and resource limits. Ordinary calls yield about every 10 milliseconds while they
compute, so a call can be dropped and other calls make progress even if a plugin never
awaits. They run without fuel instrumentation; worker execution uses a separately
compiled variant that yields on fuel for bounded shutdown.

Approve `"process": true` to let a provider run any program on the host, outside
the WASI sandbox. A list of commands instead allows only those commands:

```json
{
  "process": [
    {
      "program": "npx",
      "args": ["-y", "@example/mcp-server@1.2.3"],
      "env": ["EXAMPLE_API_KEY"],
      "inherit_env": true,
      "cwd": "/srv/example"
    }
  ]
}
```

A request runs only if an entry has the same program, the same arguments in the
same order and the same working directory. Matching is exact: strings are compared
without resolving paths, and an entry without `cwd` matches only requests without
one. `args` defaults to none. The provider may set or remove only the environment
variables named in `env`, with any values. Each name in `env` must start with an
ASCII letter or underscore and contain only ASCII letters, digits or underscores.
The provider may inherit Fleet's environment only if `inherit_env` is true, which
defaults to false. An empty list allows nothing.

A command list pins what may be launched, but the program still runs with Fleet's
host permissions. A bare program name is found through the environment. Listing
variables that affect program loading or lookup, such as `PATH` or `LD_PRELOAD`,
in `env`, or allowing an interpreter or package runner with arguments that fetch
unpinned code, undoes the pin.

Providers with process access can use `process.spawn-group` for SDKs or helpers
that launch descendants. On Linux and macOS, resource drop and forced worker
shutdown terminate processes remaining in that group. Observing the leader's
exit also terminates remaining group members before reaping it. Other platforms return
an error rather than falling back to child-only cleanup. Descendants must not
daemonize or leave the group. Existing `process.spawn` remains child-only.

## Connections

Plugins declare connections to external services, each with sign-in methods that
take an API key or use OAuth authorization with PKCE. `GET /connections` lists
them without credentials. Providers approved for credentials read their own.

### OAuth servers

An OAuth method either declares its authorization server's endpoints or names a
protected resource, whose authorization server Fleet discovers when a sign-in
starts. The resource's methods report their `resource`, and its authorization
attempts report the discovered `issuer`.

Fleet reads the resource's metadata (RFC 9728) and then the server's metadata
(RFC 8414 or OpenID Connect discovery). The resource metadata must name the
resource exactly and list a server, the server metadata must name that issuer
exactly, and the server must support PKCE with S256. Fleet keeps the discovered
token and revocation endpoints with the credential, so renewal and sign-out do
not repeat discovery, and a new sign-in discovers the server again. Until a
sign-in obtains tokens, the current credential and the client it renews with stay
as they were.

Authorization, token and refresh requests for a resource include the resource.
Without declared scopes, Fleet requests the scopes the resource advertises.

The callback of a resource's sign-in, including an error response, must name the
discovered issuer in `iss` (RFC 9207), whether or not the server advertises
support. Otherwise the attempt fails. A resource can name an issuer whose metadata
gives another server's authorization endpoint, and only `iss` shows which server
answered.

Fleet keeps any query in an authorization endpoint and refuses one that names a
parameter Fleet or the plugin sets.

### Clients

A method also says how Fleet is identified to the authorization server. A
`registered` client was registered with the server in advance. An `automatic`
client requires a protected resource, and Fleet identifies itself and receives
the callback at `<public_url>/oauth/callback`. Every authorization attempt
reports the `redirect_uri` it uses, so clients can tell whether the browser
returns to a loopback address. Clients can also paste the final URL into
`POST /connections/{id}/authorizations/{authorization}/callback`.

A registered client has a client ID and a loopback redirect URI, which
`GET /connections` reports as the method's `redirect_uri`. Clients can pass their
own redirect URI matching it, or Fleet listens for the callback on a loopback
port.

An automatic client's methods report no `redirect_uri`, and clients do not pass
one. They poll the authorization attempt for the result and can paste the final
URL when the browser cannot reach `public_url`, such as a loopback URL opened on
another device. After discovery, Fleet chooses its client ID in this order:

1. When the server advertises `client_id_metadata_document_supported` and
   `public_url` uses `https`, the client ID is `<public_url>/oauth/client.json`,
   the URL of Fleet's own client ID metadata document.
2. When the server advertises it, `oauth_client_metadata_url` is set and the
   callback is `http://127.0.0.1:<port>/oauth/callback`, the client ID is that
   shared document's URL.
3. When the server has a `registration_endpoint`, Fleet registers a public client
   dynamically (RFC 7591) and keeps its client ID with the connection for that
   issuer and redirect URI. Later sign-ins reuse the kept registration while its
   issuer and redirect URI match. A registration that returns a client secret
   or another token endpoint authentication method, or lists redirect URIs without
   Fleet's callback, fails, since Fleet supports only public clients at its own
   callback. When the token endpoint answers `invalid_client` for such a client,
   Fleet forgets the registration, cancels any attempt that uses it, including one
   still starting, and fails the operation, so the next sign-in registers again.
4. Otherwise sign-in fails.

### Callback and metadata document

Fleet serves `GET /oauth/callback` and `GET /oauth/client.json` without the admin
token, since browsers and authorization servers cannot send it. Authorization
servers fetch the metadata document themselves. When `public_url` uses `https`
but they cannot reach it, for example behind a VPN, sign-in to servers that use
metadata documents fails.

The callback completes only a pending automatic attempt whose ID is the
callback's `state`, a random value used once, and the code is useless without the
attempt's PKCE verifier. As for any resource, the callback must also name the
attempt's issuer. This matters most here, since every automatic sign-in shares the
callback and a metadata document client ID is the same at every server. The page
reports only success or failure, reflects nothing from the request and cannot be
cached. Unknown, expired and used states get the same failure page,
change nothing and do not keep Fleet from shutting down when idle.

The metadata document depends only on configuration and is served only when
`public_url` uses `https`:

```json
{
  "client_id": "https://fleet.example.com/oauth/client.json",
  "client_name": "Fleet",
  "redirect_uris": ["https://fleet.example.com/oauth/callback"],
  "grant_types": ["authorization_code", "refresh_token"],
  "response_types": ["code"],
  "token_endpoint_auth_method": "none"
}
```

A shared document has the same form, with its own URL as `client_id` and
`http://127.0.0.1/oauth/callback` as its redirect URI. It relies on the server
accepting any port for a loopback redirect URI, as RFC 8252 requires.

### Requests to discovered servers

Requests made for a resource's sign-in, including dynamic client registration, do
not follow redirects and must use HTTPS to a public address unless the provider's
`http` capability lists their origin. Declared endpoints are not restricted this
way.

Fleet checks the addresses it connects to, including every address a host name
resolves to, and refuses loopback, private, link-local, shared, multicast and
other addresses outside the public internet. A listed origin, such as
`http://127.0.0.1:8080`, may use HTTP or a private address. Requests to origins
outside the list ignore proxy settings, since a proxy would choose the address.

The authorization URL given to the browser must also use HTTPS unless the list
allows its origin, and an IP address there must be public. Fleet does not connect
to it, so it cannot check where the browser's name lookups lead.

### Rejected requests

Plugins report a request the service rejected with `credentials.reject`, passing
the access token the request carried and the response's `WWW-Authenticate` value,
if any. The result says whether to retry with the current credentials:

- A token other than the current one gives true without renewing. The retry
  carries the current token.
- For `insufficient_scope`, the credential stays in place and the result is false.
  Fleet never starts a sign-in itself.
- Otherwise Fleet renews the current token, and the result says whether a new
  token was obtained.
- When renewal needs a sign-in, because there is no refresh token or the server
  answers `invalid_grant`, Fleet discards the credential, keeping client
  registrations, so the connection reports signed out. The result is false. Other
  renewal failures leave the credential in place and are returned as errors.
- API keys and connections without a credential give false.

`credentials.get` renews tokens that are about to expire. A token without a
refresh token is returned as is until it expires. Once it has expired, or when
the server answers `invalid_grant`, Fleet discards the credential in the same way
and returns no credential, as for a signed-out connection. Other renewal failures
leave the credential in place and are returned as errors. Tokens issued without a
lifetime are renewed only when the plugin reports them rejected.

### Challenges

Fleet records what a rejection's challenge asks for and uses it at the next
sign-in, but only for the current token, or for a request without a token when
the connection has no credential. A challenge for another token is not recorded,
since it may come from an earlier sign-in. Fleet reads the first `Bearer` challenge (RFC 6750) and treats a value it
cannot parse as no challenge. It never logs or stores the header.

Scopes the challenge names that the credential was not granted are recorded with
the connection, which `GET /connections` reports as `requested_scopes`. The next
sign-in requests them together with the scopes the method's credential was
granted and those the method requires, ahead of declared and advertised scopes. A
sign-in started again for the same method and redirect URI returns the pending
attempt as is, so scopes recorded after it started apply to the next attempt. A
sign-in clears the scopes it requested once it succeeds, and signing out or saving
an API key clears them all. A token response without `scope` grants the requested
scopes, as RFC 6749 allows.

When the challenge names `resource_metadata` (RFC 9728) and the credential's
method, or without a credential the connection's methods, name exactly one
protected resource, Fleet keeps that URL for the resource. Its sign-in reads the
resource metadata there first, with the same restrictions and checks, and falls
back to the well-known locations.

### Availability

The methods of a protected resource report `available` as `true` when valid
metadata was found or a challenge named its location, and `false` when no
location had any. While unknown, such as after a network or server error, an
invalid document or for a resource outside the provider's `http` capability,
`available` is omitted.

Fleet checks in the background whether each protected resource publishes
metadata: at startup, and when `GET /connections` finds the last answer older
than ten minutes, or older than a minute if it was unknown. `GET /connections`
reports the last answer without waiting for these checks. Since nobody asked for
them, they reach only origins in the provider's `http` capability, or the
sandbox's provider. Answers are kept in memory only.

## Sandbox

`fleet sandbox <directory>` runs Fleet without effects outside its process, for
testing clients and changes. It reads `config.json` from the directory in the usual
format and keeps every store in memory, so each start is fresh. Bundled plugins must
be local, and plugins cannot be installed or previewed from URLs. Providers may use
only capabilities provided by Fleet: blobs, in-memory agent databases,
credentials, workers, roles, skills, agents, tool calls, the registry and workspace providers. Providers
approved for HTTP, WebSocket, filesystem or process access are rejected, whether they are
written through the API or stored on startup. Plugins that only import those
interfaces still load. Push notifications are unavailable.

JSON files in the directory's `providers` and `roles` subdirectories are stored as
providers and roles on startup, each named after its file. A provider file has the
body of `PUT /providers/{name}`. A provider that cannot be loaded is listed as
failed, and a file that cannot be parsed is reported and skipped. Without
`FLEET_ADMIN_TOKEN`, Fleet generates an admin token and prints it.

Sign-in reaches only the sandbox's OAuth provider, under `/sandbox/oauth` on Fleet's
own address; authorizations with other endpoints are rejected. Its `authorize`
endpoint approves every request and redirects back immediately to a callback on
127.0.0.1. Browsers reach it without the admin token. Fleet's requests to its
`token` endpoint stay in process: codes are exchanged with PKCE, and refresh tokens
rotate. The provider is also the authorization server of the protected resource
`/sandbox/oauth/resource`, and serves the metadata for discovery in process as
well. It registers clients dynamically and accepts metadata document URLs as
client IDs without fetching them. Registered clients can pass their own redirect
URI as usual, or Fleet listens for the callback on a loopback port. Automatic
clients return to Fleet's `/oauth/callback`. Callbacks for the resource name the
provider as their issuer.

[`fleet/sandbox`](sandbox) configures the agents, registry, roles, skills, tools and
[sandbox](../fleet-plugin-sandbox) plugins with two roles that follow scripts
sent as messages. From the repository root:

```sh
cargo plugins
cargo run -p fleet -- sandbox fleet/sandbox
```

`cargo plugins` builds this repository's plugins into
`target/wasm32-unknown-unknown/release`. Building the
[Claude Code plugin](../fleet-plugin-claude-code) requires Node 24+, npm and
registry access or cached build dependencies. The Nix build supplies the locked
dependencies offline.

## Remote plugins

Replace a plugin's `path` with an HTTP or HTTPS `url`, or an OCI reference such as
`oci://ghcr.io/owner/name:tag` for a component published in the
[Wasm OCI artifact](https://tag-runtime.cncf.io/wgs/wasm/deliverables/wasm-oci-artifact/)
format, for example with `wkg oci push`. Registries must allow anonymous pulls.
Run `fleet lock`
(`cargo run -p fleet -- lock` from this repository) to download remote components,
validate them, and write their SHA-256 digests to `plugins.lock`.
Running the command again updates all remote plugins. Locking trusts the
downloaded component, so use HTTPS unless the network is trusted.

A remote plugin loads only with a matching lock entry. Components are cached by digest in the
platform cache directory and verified before compilation. Missing cached files
are downloaded from the locked URL. Local components are read directly and are
not locked. Each request of a download has 120 seconds, and each response may
have at most 128 MiB.

Changing the lockfile never grants additional capabilities. A component's
unapproved imports give it no access beyond binding [task handles](#tool-calls).

The plugins in this repository are published for each commit on `main`, for example
`oci://ghcr.io/halo-org/fleet-plugin-tools:<commit>` with the full commit hash.

## Roles

Roles are stored in `fleet.db` and edited through the API. A role definition is
a JSON object:

```json
{
  "model": {
    "name": "work:example",
    "config": {}
  },
  "tools": {},
  "system_prompt": "You are a helpful assistant."
}
```

Definitions support `title`, `description`, `hidden`, `model`, `tools`,
`toolkits`, `workspace`, `parameters`, `compaction` and `system_prompt`. Only
`model` is required. Each model, tool or toolkit selection has a `name` and an
optional `config` object. Tools and toolkits are keyed by their alias, and a
toolkit gives each of its tools an alias. Tool calls in events, previews and
tool call records name a tool by its alias in `tool`, and a toolkit's tool also
by the toolkit's alias in `toolkit`, as in
`{"toolkit": "linear", "tool": "create_issue"}`. `workspace` selects a
workspace for the tools, as described by the tools plugin. Tool and toolkit
selections also accept `hidden`, which defaults to `false`. A hidden tool or
toolkit stays in the role, but the model does not see its tools and a direct
call to one gets an unknown tool result. Tools can still call it through
[tool access](#tool-access).

Model plugins present a toolkit's tool as the toolkit's alias, `__` and the tool's
alias, such as `linear__create_issue`, and a role's tool as its alias, so aliases
may not contain `__`. OpenAI function names are described by the OpenAI plugin.

OpenAI web search is enabled through the model's configuration:

```json
{
  "model": {
    "name": "openai:gpt-6-astra",
    "config": {
      "tools": [{ "type": "web_search" }]
    }
  }
}
```

These tools run within the model provider and can be used alongside the role's
ordinary tools. Each definition accepts OpenAI's web search options, such as
`search_context_size` and `filters`. Missing, null or empty `tools` disables
provider tools. Role parameters can target `["tools"]` in the model configuration.
Provider tool calls are retained for replay with the same provider and model.
They are omitted when either changes.

Parameters have a `target` and optional `title`, `description` and `schema`.
Targets use `"type": "model"`, `"type": "tool"`, `"type": "toolkit"` or
`"type": "workspace"`, with a `path` array of object keys. Tool targets also
specify the tool alias in `tool`, and toolkit targets the toolkit alias in `toolkit`.
Workspace paths start at the role's `workspace`, for example `["config", "cwd"]`.

Compaction accepts `threshold` and `instructions`. If the current model provides a
threshold, Fleet compacts when the last reported context token count reaches it.
A role's `threshold` overrides that value but cannot enable proactive compaction
for a model without a threshold. Fleet can still compact to recover from an
oversized context or incompatible compaction. Use `instructions` to customize
summarization where supported.

The optional `model.compaction-threshold` changes the `fleet:providers@0.0.0`
Wasm ABI. Rebuild Fleet and model plugins from the same revision. Drain old
workers, switch the host and plugins together (including installed components and
pinned digests), then resume work. Mismatched components can fail to load. No
store migration is needed.

Agents look up their role on each turn, so edits apply to running agents without
restarting Fleet.

`GET /providers` lists providers as described in [Providers](#providers). `GET /roles` lists
roles with their display metadata and parameters. `GET /roles/{name}` returns a
role's full definition with its `name` and `version`. `GET /connections` includes
each connection's owning provider. These endpoints do not list credentials or
the write-only properties of provider configs, though a provider's `error` is its
plugin's text and may reflect its config.

`PUT /roles/{name}` stores a definition, without `name` or `version`, and requires
an `Idempotency-Key`. Send `If-None-Match: *` to create a role or `If-Match` with
the quoted version to replace one. `DELETE /roles/{name}` also requires an
`Idempotency-Key` and `If-Match`. A changed or missing role returns
`precondition_failed`.
Versions are unique within the database, so a recreated role does not match an
earlier version. To import a role, send its definition:

```sh
curl -X PUT http://127.0.0.1:1337/roles/assistant \
  -H "Authorization: Bearer $FLEET_ADMIN_TOKEN" \
  -H "Content-Type: application/json" \
  -H "Idempotency-Key: import-assistant" \
  -H "If-None-Match: *" \
  --data @assistant.json
```

Role definitions, including model and tool config and system prompts, are visible
to API clients. Keep credentials in connections, not in roles.

### Toolkits

A toolkit is a named collection of a provider's tools that gives each of them an
alias. Tools exist on their own: a toolkit lists some of them, and a tool can be
in several toolkits. A role lists its toolkits in `toolkits`, next to its `tools`:

```json
{
  "tools": {
    "read": { "name": "tools:read" }
  },
  "toolkits": {
    "linear": { "name": "linear:default", "config": { "team": "fleet" } }
  }
}
```

Providers declare their toolkits by name, as they do their tools, and Fleet looks
a name up as written. By convention, the toolkit with all of a provider's tools is
named `default`, like workspaces such as `sprites:default`. Each tools plugin
describes the toolkits it declares.

Models see a toolkit's tool as the toolkit's alias and the tool's alias in the
toolkit. Model plugins join them with `__`, so OpenAI models see
`linear__create_issue`. The config of a toolkit entry is passed to every tool
called through it. A toolkit offers whatever its provider puts in it, including
tools added later, so listing tools in `tools` remains the least-privilege choice.

Fleet looks tools and toolkits up in a list each provider returns, which says how
long it may be reused: until the provider is replaced, or for a number of
milliseconds. A tool or toolkit missing from the list makes Fleet list the
provider again, at most once every 10 seconds. When listing fails, Fleet keeps
using an earlier list and does not list the provider again for 10 seconds.
Without an earlier list, loading the role's tools fails, and the next attempt
lists again. Fleet retries the load with backoff, unless the listing failed in a
way that retrying cannot fix now, which stalls the agent with `tools_error`. Replacing a provider drops its list, as does signing in, signing out or saving an
API key for one of its connections, or losing a credential the service no longer
accepts, since another account may see other tools. A tool runs with its
definition from the latest list, however old, and Fleet lists before a call only
when it has no list. A call to a toolkit or alias missing from the list gets the
output for an unknown tool.

### Role selection

Roles and parameters have optional titles and descriptions. Hidden roles remain
usable by name but do not appear in the role picker. Parameters may describe
their values with a JSON Schema:

```json
{
  "title": "Reviewer",
  "description": "Review code changes.",
  "hidden": false,
  "model": {
    "name": "work:example",
    "config": { "effort": "high" }
  },
  "parameters": {
    "effort": {
      "title": "Reasoning effort",
      "schema": {
        "type": "string",
        "oneOf": [
          { "const": "low", "title": "Low" },
          { "const": "high", "title": "High" }
        ]
      },
      "target": { "type": "model", "path": ["effort"] }
    }
  }
}
```

The API exposes `title`, `description`, `hidden` and `parameters` as ordinary
fields. Each parameter exposes its title, description, schema and configured
default, when present. Model and tool config, workspaces, parameter targets and
system prompts are left to the role's definition. Parameters marked `writeOnly`
do not expose their defaults in the list.

The UI uses choices for `enum` or `oneOf` with `const`, toggles for booleans,
numeric fields for numbers, and checkboxes for unique arrays of choices. String
formats `date`, `time`, `email` and `uri` use native controls. A string with a
`text/*` content media type uses a multiline field. Other shapes use JSON input.
Schema titles and descriptions also work as field labels and help text.

Untouched parameters are omitted from requests, preserving the role's config.
Reset removes an override. A supplied `null` is an explicit value, and a schema's
`default` annotation does not change the role's config. Schemas guide the form.
They do not add validation to core.

### Plugin access

Approve `"roles": true` in a provider's `capabilities` and have its component import
`fleet:providers/roles@0.0.0`. Tool calls can then list, read, write and delete every stored
role. Use `"roles": "read"` to allow discovery without writes or deletes.
Model calls and metadata lookups receive no role access. Fleet accepts only valid names and
roles that the API can represent as definitions. Idempotency keys are scoped to the provider
and agent. The capability applies no further policy. Plugins such as
[`fleet-plugin-roles`](../fleet-plugin-roles) read their limits from provider config, which
only administrators control.

Agents look up their role on every turn. Write access lets an agent change its own model,
tools and system prompt from its next turn, and those of every agent sharing a writable role.
Give it only to agents trusted with the access of any role they can write.

## Skills

Skills are instructions and files that agents load when they need them. They are stored in
`fleet.db` in the [Agent Skills](https://agentskills.io/specification) layout: a `SKILL.md`
and any other files, such as `scripts/extract.py`, `references/REFERENCE.md` or
`assets/template.docx`. `SKILL.md` starts with YAML frontmatter:

```markdown
---
name: pdf
description: Extracts text and tables from PDF files. Use when working with PDFs.
---

Run `scripts/extract.py` with the file and read `references/REFERENCE.md` for forms.
```

Fleet adds nothing about skills to an agent's context and treats nothing an agent loads
specially, including in compaction. Agents load skills through tools, such as those of
[`fleet-plugin-skills`](../fleet-plugin-skills), as ordinary tool results. A role's system
prompt says which skills to use when, and the config of its tools limits which skills they
can load or write.

Fleet checks files when they are written:

- A skill is created by writing its `SKILL.md`. Other files cannot be written to a missing
  skill, and `SKILL.md` is deleted only with its skill.
- `SKILL.md` is UTF-8 and starts with a line `---`. Its frontmatter ends at the next line
  `---` and is a YAML mapping. Its `name` is the skill's name, and its `description` has 1
  to 1024 characters without surrounding whitespace. Both are the text of a scalar, whatever
  its type, so `name: 123` names the skill `123`. Other fields, such as `license`,
  `metadata` or `allowed-tools`, stay in the file and are ignored.
- A path is relative and has at most 1024 bytes, with `/` between segments of 1 to 255
  bytes other than `.` and `..`, without `\` or control characters. A path cannot name a
  file and also the directory of another file.
- A skill has at most 256 files of at most 10 MiB each, and 40 MiB of files together.

A skill has a version, which every change to its files changes. Writing identical content
keeps it. Versions are unique within the database, so a recreated skill does not match an
earlier version. File contents are stored in their own table, not as blobs.

`GET /skills` lists each skill's `name`, `version` and `description`:

```json
[
  {
    "name": "pdf",
    "version": "7",
    "description": "Extracts text and tables from PDF files. Use when working with PDFs."
  }
]
```

`GET /skills/{name}` also returns its `files` with their `path` and `size` in bytes, in
order of path, and a missing skill returns `skill_not_found`:

```json
{
  "name": "pdf",
  "version": "7",
  "description": "Extracts text and tables from PDF files. Use when working with PDFs.",
  "files": [
    { "path": "SKILL.md", "size": 186 },
    { "path": "scripts/extract.py", "size": 912 }
  ]
}
```

`GET /skills/{name}/{path}`, such as `/skills/pdf/scripts/extract.py`, returns a file's
bytes as `application/octet-stream` with the skill's quoted version in `ETag`. Paths are
percent-encoded in URLs. A missing skill or file returns `skill_file_not_found`.

`PUT /skills/{name}/{path}` stores the request body as a file, at most 10 MiB without
`Content-Encoding`, and requires an `Idempotency-Key`. Send `If-None-Match: *` to create a
skill with its `SKILL.md`, or `If-Match` with the skill's quoted version to write any file
of an existing one. `DELETE /skills/{name}/{path}` deletes a file other than `SKILL.md`, and
`DELETE /skills/{name}` deletes a skill and its files. Both require an `Idempotency-Key` and
`If-Match`. A changed skill, or a missing skill or file, returns `precondition_failed`, and a
file that breaks a rule returns `invalid_request` naming the rule. To import a skill, put
its `SKILL.md`, then its other files with the new version from `GET /skills/{name}`:

```sh
curl -X PUT http://127.0.0.1:1337/skills/pdf/SKILL.md \
  -H "Authorization: Bearer $FLEET_ADMIN_TOKEN" \
  -H "Idempotency-Key: import-pdf" \
  -H "If-None-Match: *" \
  --data-binary @pdf/SKILL.md
```

### Plugin access

Approve `"skills": true` in a provider's `capabilities` and have its component import
`fleet:providers/skills@0.0.0`. Tool calls can then list skills, read their files, and write
and delete files and skills with the rules and versions of the API. They can also write or
delete a file whatever the skill's version, and writing `SKILL.md` that way creates a missing
skill. Use `"skills": "read"` to allow listing and reading only. Model calls and metadata
lookups receive no skill access. Idempotency keys are scoped to the provider and agent. The
capability applies no further policy. Plugins such as
[`fleet-plugin-skills`](../fleet-plugin-skills) read which skills each tool may use from
provider and tool config, so whoever can write a role or set a parameter targeting its tools'
config chooses them. Plugins that export setup must be rebuilt, since its required access
gained `skills`.

Agents follow the instructions of skills they load and may run their scripts. Write access
lets an agent change what every agent loading a skill it can write does. Give it only to
agents trusted with the access of those agents.

## Workspaces

A role's `workspace` selects a workspace provider and its config. Tools open the
environment the first time they need it. An agent owns the environment of a
provider workspace configured without an `id`, which uses the agent's ID. An `id`
or a resolver, such as the agents plugin's `parent`, selects an environment the
agent does not own.

Releasing an environment asks its provider to discard what it holds for it, such
as a sprite. A later open provisions it again. Fleet releases only an agent's own
environment, resolved from the agent's current role. It never opens or provisions
one to release it, and does nothing for an agent that owns no environment. No
record is kept of what an agent opened. If the role or its workspace config was
edited or deleted since, the release may do nothing, and the old environment must
be removed by hand.

Fleet releases a subagent's workspace when its scope closes, whether its call
finished or was interrupted. A root agent's workspace is released once it has been
settled for `release_settled_workspaces_after_ms`:

```json
{
  "release_settled_workspaces_after_ms": 604800000
}
```

The time counts from when the agent settled, so a changed setting also applies to
agents that are already settled. Without the setting, settling never releases a root
agent's workspace, and only [deleting](#deleting-agents) it does. Restoring an agent to pending, snoozing it or sending it a message
cancels its pending release, and settling it again starts a new one. Settling and
unsettling only change `fleet.db` and never call a workspace provider. The agent
stays settled after the release, and its next tool call opens the workspace again.

A release starts only while its agent has no turn, input or tool call in progress
and no tool call is using the environment, including calls of agents sharing it.
Tool calls wait to use the environment until a release that has started ends.
Agents sharing an environment through an `id` lose its contents when its owner's
workspace is released. Pending releases survive restarts, and deadlines that
passed while Fleet was stopped are acted on when it starts. They do not keep Fleet
from shutting down when idle, but shutdown waits for releases already in progress.
Failures are retried with backoff, separately for each agent. A release whose role
or workspace config is rejected as invalid, for example because the role was
deleted, is logged and dropped.

### Provider workspaces

`capabilities.workspace` grants model generation, compaction and private workers
one concrete workspace. It is independent of `capabilities.workspaces`, the list
of providers a tool may use when following an agent's role. Neither implies the
other. A plugin can request `workspace: true` in setup, not choose the destination.
Rebuild setup exporters with Fleet: the new required-access field changes the ABI.

`GET /workspaces` returns an array of `{name, extensions}` for loaded backends'
concrete `default` workspaces without opening them. Fleet logs and skips failed
lookups. Use `extensions["fleet.schema"]` for the configuration fields. Other qualified concrete names work too. Fleet
checks the name with the backend, not a role or resolver. The backend interprets
and validates its config when used. Discovery is not a provisioning test.

For example, configure and authorize a [Sprites backend](../fleet-plugin-sprites)
called `sprites` first. Add a model provider, configure its models, review the
requested access and choose `sprites:default`. Enter the setup script in the
workspace configuration, not the model config. A grant might be:

```json
{
  "workers": true,
  "blobs": true,
  "workspace": {
    "name": "sprites:default",
    "config": { "setup": "set -eu\nnode --version" }
  }
}
```

Only `name` and optional `config` are accepted. Fleet stores a fresh random ID
with the provider and uses it for both IDs in the backend context, not the calling
agent. It opens on demand, not at startup. Every call using a binding must match
the entire approved context and directory. All callers of this provider share
its environment across agent settlement and deletion, provider edits, plugin
upgrades and server restarts. No role or agent record is needed.

Delete the model provider to change its plugin or workspace, including setup.
Deletion stops workers and calls the backend's release before removing the record.
If the workspace is busy or release fails, the provider stays unavailable. Resolve
the error and retry deletion. Recreating the same name gets a new ID. A managed
Sprite is deleted on release; a named shared Sprite is not. While referenced,
the backend cannot be removed or change plugin. A working backend's config and
filesystem mounts are fixed too. If the backend fails to load, repair its config
or mounts with the same plugin, pointing to the original resources. Save failed
dependents again to reload them. When upgrading the backend plugin, bind any new
dependents of that same plugin separately. Review upgrades and credential changes
on both sides: Fleet does not pin an account or freeze the implementation.

If recovery is impossible, an administrator can explicitly delete a **failed**
provider with `DELETE /providers/{name}?abandon_workspace=true` and its current
`If-Match`. This skips release, logs the allocation for manual cleanup and may
leave files, credentials, processes or billable resources behind. It is not a
force stop. Active uses still block deletion. Normal deletes, including the
registry tool, never abandon a workspace.

**This grants code execution.** Trust the model plugin with the files, network
and credentials available there. An ID is not machine, process or account
isolation. Do not share a host, home or named machine with untrusted tools or
callers. Workspace config is visible, not secret storage. Provision CLI software,
SDKs, login and process cleanup separately. See [agy](../fleet-plugin-agy) and
[Claude Code](../fleet-plugin-claude-code) for their requirements.

### Workspace commands

Call `workspace-access.open` once for an operation. Keep the resolved binding for
file access, `spawn` and `cancel`, including across retries. Its directory supplies
the default working directory and the base for relative paths. This is still a
concrete record, not an unforgeable handle. Grant role-following access only to trusted
plugins. Bash checkpoints the binding before dispatch so that a later interruption
can target the original environment even if the role has changed. An opaque handle
local to a component instance would not survive a restart. Replacing the record
requires a durable way to restore a trusted binding. Old log-only checkpoints
still identify a log but cannot identify an environment to cancel.

Use a unique command ID within the environment. Retry with the same ID and the
retry flag, never as a new invocation. A provider can return `unsafe-to-retry`
if an earlier attempt may have taken effect. Dropping a child releases local
resources but does not guarantee that a remote command stops. Request termination
with the original binding and ID. Repeated cancellation and absent commands are safe.

Both workspace and direct host spawns return a `children.child`. Workspace access
does not grant direct host process access. Set `pipe-stdin` to `false` to start
with stdin at EOF, as the Bash tool does. Set it to `true` to write with
`send(some(bytes))` and close stdin with `send(none)`. An empty chunk is not EOF.
Writes to closed stdin fail. Drain `next` concurrently with writes. Allow at
most one call outstanding per direction. A failed send may
have delivered a prefix. Keep reading for the outcome rather than replaying the
write. A read error ends observation. After abandoning an operation discard the
child. Terminal `exit` follows output and releases blocked sends.

Set `timeout-ms` to `some(ms)` for a deadline from launch, even when not reading.
`none` requests no deadline. Backend and transport limits still apply. Nonzero
exits and timeouts are outcomes, not provider errors. Bash still sets a deadline.

Without `output-limit`, stdout and stderr are byte streams with backpressure.
With a limit, the provider drains each pipe and returns at most that many bytes
per pipe: the first half (rounded up) and the last half (rounded down). A positive
`omitted(channel, count)` separates them if bytes were skipped. Zero requests
counts only. Order within a pipe is preserved. Chunk boundaries and ordering
between pipes are not guaranteed.

### Upgrading the child interfaces

Making `workspace-command.timeout-ms` optional breaks ABI compatibility for
`workspaces` and `workspace-access`. Direct `process` commands already had
optional deadlines. The older buffered workspace `exec` and separate process
pipe interfaces are also incompatible. Drain running commands before upgrading.
Rebuild the server and plugins together from the same revision. The full plugin
build requires Node 24+, npm and registry access or cached dependencies:

```sh
rustup target add wasm32-unknown-unknown
cargo plugins --locked
cargo build --release --locked -p fleet
```

Replace local Wasm files for Host, Sandbox, Sprites, Tools, Skills, Claude Code
and agy. Rebuild custom workspace providers and importers of `workspace-access`.
Rebuild `process` importers if upgrading from the separate pipe interfaces.
For Claude Code, [provision the SDK](../fleet-plugin-claude-code#provider-workspace-setup)
in the private workspace before starting the new worker.
Update remote pins and run `fleet lock` for bundled plugins. For installed plugins,
[upgrade each component](#upgrading-plugins) against the new server before resuming
work. Check plugin and provider status. No database migration or additional grants
are needed. Check the [Sprites runtime requirements](../fleet-plugin-sprites#commands)
before switching.

## Inspection

Approve `"inspection": "self"`, `"subtree"` or `"all"` for the read-only
`fleet:providers/inspection@0.0.0` tool host. Omission denies access. Use `self`
for the caller alone, `subtree` to include its descendants, and `all` only for
trusted readers of **every** conversation. This grant is independent of `agents`
and `agent_tasks`. The [Inspect plugin](../fleet-plugin-inspect) provides
`list_agents`, `inspect_agent` and `read_agent` individually and in its `default`
toolkit. Rebuild Fleet and all components exporting `setup` together for the
new `inspection` field in `required-access`, including installed components.

## Subagents

Approve `"agents": true` in a provider's capabilities and import
`fleet:providers/agents@0.0.0`. Tool calls can create agents, queue messages, read
permitted history and wait for the first turn end after a message is consumed. They can also
[send messages to their own agent](#messages-from-tool-calls).
Metadata access covers relatives; history access covers the caller and its descendants.
Workspace resolvers receive metadata access only. See [the agents plugin](../fleet-plugin-agents)
for the delegation tools and parent workspace configuration.

Optionally approve `"agent_tasks": true` in addition to `"agents": true` to let
tools manage named children. Without this grant, `spawn`, `stop` and `message`
are denied. `spawn` creates the child and publishes it atomically with its
[task handle](#tool-calls) and optional initial text prompt. Without a prompt
the child starts idle. The result includes both the publication scope and child ID.
Rebuild components importing `agents` for this new signature.
`message` queues input to a published child of the
direct parent in the sender's task context and returns the child and message IDs
for `wait-for-turn-end`. It does not grant `tool_calls` or change `send` by ID.
A task handle alone does not publish a child. In particular, oneshots remain private.

Through [tool access](#tool-access), `spawn` instead publishes locally to the
outermost driving call, without binding a task handle. Nested `message` checks
local names first. Both operations use the sender's own keys and nested path.
A repeated send recovers the original destination and receipt even after closure
or name reuse. New sends require an open sender, owner and ancestor scopes and
check the destination's role in the enqueue transaction. They do not transfer
ownership. Stopping a sender does not retract accepted input. See the
[Code Mode examples](../fleet-plugin-codemode#subagents).

An agent runs only within the call that created it, including queued input and
background work. Durable resolution or interruption closes that scope recursively;
a response or parent turn end does not. Closing the scope releases the agent's
own workspace. Cleanup survives restarts. Conversations
remain readable afterwards. Managed children cannot receive unscoped HTTP
messages, including messages attached to interrupts.

`stop` closes one **local** publication by child ID, not a task name. Only its
driving call can do this. It fences new sends by name and ID and waits for
termination including descendants, not for external workspace release. Use
`tasks:cancel` for task-owned children. See [stopping and reusing local
names](../fleet-plugin-agents#stopping-local-children).

Upgrade the server and components together. `setup.required-access` gains
`inspection`, `inspection` gains waits and `agents.spawn` now returns a pair.
Rebuild **all** setup exporters and importers of these interfaces, including
installed plugins, the test worker and Code Mode. Run `cargo plugins` in the
[plugin build environment](../fleet-plugin-codemode#build), update remote pins,
run `fleet lock` and [update installed plugins](#upgrading-plugins). Review roles
using `agents:default` (now includes `stop_agent`) and scripts that treated
`spawn_agent` as a string. No format migration. Do not roll back with in-flight
calls: older components don't understand the new receipts and results. No new
grant is needed to use `stop` with `agent_tasks`; inspection is opt-in.

Creation records `fleet.parent`, exposed as `parent` by the API. Clients cannot
set or change it.
Operation keys are scoped to the calling agent and call, not provider names.
Attachments sent to a child must be readable by its caller or an agent created by the same call.

Children do not appear in the root inbox or notifications. They have no inbox
section, snooze or pin. Instead a child's summary has a `state`: `working` while it
waits for or executes a turn, `idle` otherwise, and `ended` once its scope has closed
and its work has stopped. Working and idle children are live. A child whose scope is
closing stays live, reporting `working` or `idle` as usual with `interrupt_pending`,
until Fleet has stopped its remaining work and removed the scope. Ending is permanent
and survives restarts.

`GET /agents?parent=1` scans agent `1`'s children. `state` selects `live`, `working`,
`idle` or `ended` children, and all by default. Children are ordered by state, idle
then working then ended, and then by when they entered it, so
`?parent=1&state=ended&direction=backward` lists the most recently ended first.
Paging works as for root agents, and positions name the state, such as
`ended:1765195200000:42`. Combining `inbox` with `parent`, or using `state` or a
child's position without `parent`, returns 400. Setting a child's inbox or pin
returns 409. A child's summary looks like this:

```json
{
  "id": "42",
  "role": "researcher",
  "title": null,
  "metadata_version": "1",
  "version": "17",
  "parent": {
    "agent": "1",
    "call": "call_1"
  },
  "state": "ended",
  "since": 1765195200000,
  "interrupt_pending": false,
  "stalled": null,
  "stalled_until": null,
  "stalled_descendants": 0,
  "position": "ended:1765195200000:42"
}
```

`call` narrows a scan to the children one tool call created, such as
`?parent=1&call=call_1&state=live`. It combines with `state`, `direction`, `limit`,
`from`, `until` and `since` as the scan of all children does, with the same order and
positions. Using `call` without `parent` returns 400. `stalled=true` narrows a scan to the
children on stalled branches, as described in [Stalled agents](#stalled-agents).

`GET /agents/subscription` reports changes to root agents only, and
`GET /agents/subscription?parent=1` reports changes to agent `1`'s children instead,
including when they end. `&call=call_1` narrows it to the children one call created.
Start each from the `Read-Revision` of a scan of the same agents, such as
`GET /agents?parent=1`, the lowest one if the scan took several pages, or from the `id`
of an update it sent, in `Last-Event-ID`. Each update groups the changes at one
revision; merge summaries by `version`. Using `call` without `parent`, or any other
parameter, returns 400. Subscribe to a parent's children only while showing them, so
children working below a root reach only the clients that show them.

A subscription sends nothing for changes to other agents. Once it has passed over at
least 256 of them since its last update, it sends an update without changes,
`data: {}`, at the end of a revision. Its `id` is a revision up to which the
subscription has nothing more to send. Save it like any other `id`, so a resumed
subscription need not read those changes again. This costs one small update per 256
or more changes to other agents.

Deleting a root agent reports it in `removed` of the root subscription, and each
deleted child in `removed` of its parent's subscriptions, all at one revision. A
client holding the roots and one parent's children thus drops both. Deletions
recorded by earlier versions of Fleet do not name a parent, and only the root
subscription reports them, so bootstrap a parent's subscription with a new scan
rather than children read from an earlier version.

Each tool call reports how many agents it has created as `subagents`. Only a pending
call can create agents, and deleting agents deletes whole trees from their root, so a
call's count only grows while it is pending and is final once it has a result. Creating
an agent advances the caller's revision and changes the creating call, so
`GET /agents/1/tool-calls` and `GET /agents/1/subscription` report the new count at that
revision. Resolving the call reports its final count the same way:

```json
{
  "status": "pending",
  "id": "call_1",
  "tool": "delegate",
  "is_async": true,
  "interrupt_pending": false,
  "subagents": 3
}
```

`GET /agents/1/events` pages report the counts of the calls each model response made
in `subagents`, read at the page's `Read-Revision`:

```json
{
  "status": "settled",
  "cursor": "7",
  "payload": {
    "type": "model_response",
    "output": [
      {
        "type": "tool_call",
        "id": "call_1",
        "tool": "delegate",
        "is_async": true,
        "input": {}
      }
    ],
    "usage": {
      "input": 1200,
      "output": 40,
      "cache_read": 0,
      "cache_write": 0,
      "context": 1240
    },
    "provenance": {
      "provider_id": "openai",
      "model_id": "gpt-5"
    },
    "continuation_token": null
  },
  "subagents": {
    "call_1": 3
  }
}
```

Counts of zero are left out. A tool call without `subagents` and a call missing from
its event's `subagents` have created no agents, and an event whose calls have created
none has no `subagents`. Events in subscription updates never have it, and
counts reach the subscription through tool call updates. To combine the sources, keep for each call
the count read at the highest revision: the `Read-Revision` of a tool calls read or
an events page, or the `id` of the subscription update that changed the call. As when
bootstrapping, start the subscription no later than the reads it updates.

Creating an agent writes the count, the caller's revision and its call in the same
transaction. This wakes the caller's subscriptions and the tool calls waiting on its
tool call state, which see a new revision, but not the caller's execution. The caller's
activity, turns, scopes and summary do not change.

Subagent execution and workspace resolution live above core, using kit contracts,
the store's scope reconciler and `fleet-workspaces`. Plugins select workspace
sources; the host loads current role instances and enforces its approved provider
list.

## Message origins

Each message records where it came from. Messages sent over HTTP, and those a tool call queues
for a child agent through the agents capability, come from a client. A message a tool call
[sends to its own agent](#messages-from-tool-calls) comes from that call. Fleet stores its content
as it was sent or [edited](#pending-messages).

The payload of an input event reports the origin:

```json
{
  "type": "input",
  "message_id": "1",
  "origin": { "type": "client" },
  "content": [{ "type": "text", "text": "Hello" }]
}
```

A message from a tool call has the origin `{ "type": "tool_call", "call_id": "call_1" }`.
The `user` input of a compaction reports `origin` in the same form.
Plugins see the origin in model input and in the events the agents capability reads, so they
must be rebuilt against the updated WIT files.

Models see a message from a tool call as user content between a text block
`<task_message task="slack-prs">` and a text block `</task_message>`, naming the
[task handles](#tool-calls) the call holds. The late result of a
[detached call](#detached-tool-calls) is shown the same way in a `task_result` element
unless a compaction replaced the detach. Several handles are sorted and separated by commas,
as in `task="build, lint"`. A call with none is not named, as in `<task_message>`.
Handles escape `&`, `"` and `<` as `&amp;`, `&quot;`
and `&lt;`. Fleet reads the handles when it makes each request, so a call that binds another
handle after sending a message changes how later requests show it. Model providers receive
both as user input from the call, with the elements in its content, and send it as other user
content. Events and the API keep the content as it was sent. So does a compaction that returns
this input unchanged, except that a late result it keeps without its detach becomes a message
from the call. A summary or opaque state that a compaction returns keeps what the model was
shown.

## Turn boundaries in model input

Model providers receive turn ends in order with the other inputs, including in the delta
after a continuation. They mark where a turn completed, was interrupted or was refused.
They are not messages and do not add text to the prompt. A provider holding a tool call
can distinguish same-turn steering from a new request after an interruption, even when the
tool result is identical.

A turn end has `type: "turn_end"` and a `reason` of `completed`, `tool_requested`,
`interrupted` or `refused`. `tool_requested` occurs only in older histories, immediately
after the result of a tool that ended the turn without a final model response. Fleet still
reads and replays those boundaries, including in compactions. Completing a turn does not
stop outstanding background tasks.

When a provider explicitly declines generation, Fleet records the refusal instead of a model
response. It discards the preview and runs no tool calls from that generation. A refusal does
not stall the agent or prevent later messages. For example:

```json
{
  "type": "turn_end",
  "reason": "refused",
  "message": "Request declined.",
  "provenance": { "provider_id": "sandbox", "model_id": "scripted" },
  "usage": null
}
```

`usage` is the reported token usage or `null` when unavailable. A compaction's `input` array
may retain a boundary in the same form. This is not another turn end event.
Summaries, older compactions and reduced history need not contain every boundary. Fleet
does not infer missing boundaries. Providers that depend on them should preserve the
suffix they need when compacting.

See [tool calls](#tool-calls) for the host and plugin upgrade. The `turn-end` variant is
unchanged.

## Message index

`GET /agents/1/message-index?offset=1&limit=2` reads settled client inputs in event order.
Positions start at 1 and are independent of pending queue positions, event cursors and revisions.
An attachment-only input counts once with an empty preview. Pending messages, messages from
calls and model output do not count.

```json
{
  "total": 3,
  "messages": [
    { "position": 2, "cursor": "5", "preview": "Check the invoices" },
    { "position": 3, "cursor": "8", "preview": "" }
  ]
}
```

Pass `author` on either a page or a search to choose which messages count:

- `user` counts the same client inputs as omitting `author`. Text blocks are joined with a newline.
- `agent` counts runs of adjacent text blocks in settled model responses as returned by
  `/events`, including commentary. Blocks in a run are joined with two newlines. Any non-text
  block ends a run. Opaque provider data omitted from events does not separate blocks. Runs
  are numbered from zero in each event before skipping empty runs. Reasoning, tools, summaries,
  attachments and streaming previews are not indexed.
- `all` combines both authors in event cursor and run order.

With `author`, each preview includes the actual author and run (zero for user messages).
For example, if a tool call separates two text blocks at cursor 9,
`GET /agents/1/message-index?author=all&around=9&limit=3` might return:

```json
{
  "total": 3,
  "messages": [
    { "position": 1, "cursor": "7", "author": "user", "run": 0, "preview": "Invoice?" },
    { "position": 2, "cursor": "9", "author": "agent", "run": 0, "preview": "Checking" },
    { "position": 3, "cursor": "9", "author": "agent", "run": 1, "preview": "Invoice found" }
  ]
}
```

`offset` skips that many messages in scope. Instead, `around=9` centers the page on the last
message at or before event cursor 9, or the first message if there is no earlier one. With
`limit=1` this selects position 3 above. Without either `offset` or `around`, read the last
page. `limit` defaults to 100. `highlight=invoice` moves matching previews to the first
occurrence without filtering the page. Previews are plain text of at most 512 characters.
To read the last message above, use `GET /agents/1/events?direction=forward&from=8&limit=100`
and select run 1 of the first event. Omit `from` for cursor 0.

`GET /agents/1/message-index?search=invoice&author=all` returns all matching positions once
each, in order: `{"positions":[1,3]}` in this example. For `author=agent` the positions are
`[2]`, and without `author` they are `[1]`. Do not combine `search` with page parameters.
Both `search` and `highlight` are form-encoded case-insensitive literal substrings of at most
256 UTF-16 units. Both reads return `Read-Revision` and `Cache-Control: no-store`. Keep query
strings out of proxy access logs and shared caches.

### Upgrading to format 19

Stop Fleet and [back up the data directory](#deployment-and-backups-format-17) before upgrading.
Format 18 introduced the client-only index and rejects `author`. Format 19 indexes both authors.
Opening an older store builds the index from history in one transaction. Allow time for a
history scan and disk space for the indexed text. Older binaries cannot open the upgraded store.
The index is updated with each event and removed with the agent.

## Pending messages

`GET /agents/1/messages` lists agent `1`'s pending messages in queue order. Each reports its
`origin` in the same form as input events:

```json
[
  {
    "status": "pending",
    "position": "4",
    "id": "12",
    "mode": "queue",
    "content": [{ "type": "text", "text": "Also check the docs" }],
    "origin": { "type": "client" }
  }
]
```

With `since`, and in the agent subscription, changed messages are also ordered by position:
pending ones with their current content and position, `{"status":"consumed","id":"12"}` once
consumed and `{"status":"deleted","id":"12"}` once withdrawn. Positions are not consecutive and
change when the queue is reordered, so order messages by them rather than counting.

Steering messages are consumed together at the soonest point, in queue order. Otherwise the next
turn takes the first queued message. [Messages from a tool call](#messages-from-tool-calls) can
also be accepted by a foreground wait or consumed with their producer's result.
A queued message from a client is placed after the last
pending queued message from a client and before the queued messages from tool calls that follow
it, so what a person queues comes before what tool calls queue. Other messages, including steering
messages and those from tool calls, go at the end of the queue. Placing a message before others
moves them one position later.

Each of these requests needs an `Idempotency-Key` and returns 204. Retrying one with the same key
succeeds without effect.

- `PUT /agents/1/messages/12/content` with JSON `{"content":[{"type":"text","text":"..."}]}`
  replaces the content of pending message `12`. Its ID, mode, origin and position are unchanged.
  Content is checked as when sending, including its attachments.
- `DELETE /agents/1/messages/12` withdraws pending message `12`. It is never consumed or added to
  the event log, and its ID cannot be used again.
- `POST /agents/1/messages/12/moves` with JSON `{"before":"7"}` moves message `12` before pending
  message `7`, and `{"before":null}` moves it to the end of the queue. A series of moves can
  produce any order.

A move places only the message moved. Later messages are placed by the same rule against the
queue as it then is. A client's queued message goes after the last pending queued message from a
client, wherever that was moved, and a tool call's message goes at the end. So a message from a
tool call moved ahead of a client's message stays ahead of the client's later messages, and once a
client's message is moved to the end, the client's later messages follow it.

A client can change any pending message of an agent it can send messages to, whatever its origin.
Managed children return 403, as when sending them messages. If the message was consumed or
withdrawn, or the agent has no message with that ID, the request returns 409 with the code
`message_not_pending`. For a consumed or withdrawn message that outcome is final, since it never
becomes pending again. A message that was not sent yet can still arrive, so wait for a message to
be sent before changing it. Moving a message before one that is not pending returns 409 with the
code `conflict`, and moving it before itself returns 400.

Only pending messages change. The event log is never edited. Changing a pending message does not
clear a stall, count as sending a message or wake the agent, and starts or ends no turn.
Withdrawing the only pending message leaves nothing to consume. A turn that ends while a queued
message is pending sends no [notification](#notifications), even if the message is withdrawn
afterwards.

## Stashed messages

Clients can save messages for later on agents they can send to. The stash is separate from
`/messages`. A stashed message is never pending or consumed. Saving, editing or deleting one
changes only the stash, not the agent list, inbox, notifications, stall or work to do. It does
not appear in history, the message index or model input. Deleting the agent deletes its stash.
A new agent starts with an empty stash, even when copying a conversation.

`GET /agents/1/stash` returns the current stash, newest first, with `Read-Revision` and
`Cache-Control: no-store` as for pending messages. IDs and positions are decimal strings.
Sort by numeric position descending, not by ID. Edits keep the original position.

```json
[
  {
    "status": "stashed",
    "id": "12",
    "position": "48",
    "content": [{ "type": "text", "text": "Check the invoice" }]
  }
]
```

`GET /agents/1/stash?since=47` returns just the changed records, including
`{"status":"deleted","id":"12"}` for a message deleted or sent. The same records appear
in the optional `stash` array of `update` events on `GET /agents/1/subscription`. Resume with
`Last-Event-ID` as usual. When bootstrapping from several reads, start from the earliest
`Read-Revision` and apply changes newer than each read. A transfer changes both `messages` and
`stash` at one revision. As with other resources, newer changes can supersede earlier versions.
A stash edit does not wake the agent. A tool waiting for a newer agent revision can still
resume to recheck its condition, without seeing the stash or any new pending input.

All writes require `Idempotency-Key` and return 204. Retry the same request with the same key,
even if the message has since moved or been deleted. A different request with that key returns
409 `idempotency_conflict`.

- `POST /agents/1/stash` with `{"id":"12","content":[{"type":"text","text":"Later"}]}` saves
  a new message. It has no delivery mode yet.
- `PUT /agents/1/stash/12/content` with `{"content":[{"type":"text","text":"Ready"}]}` replaces
  the content. Both writes check content and claim uploaded attachments in the transaction,
  exactly as when sending.
- `DELETE /agents/1/stash/12` removes a stashed message.
- `POST /agents/1/stash/12/send` with `{"id":"13","mode":"queue"}` or `{"id":"13","mode":"steer"}`
  removes the stash entry and sends a normal client message, including queue placement,
  clearing a stall and waking the agent.
- `POST /agents/1/messages/13/stash` with `{"id":"14"}` withdraws a pending queued client message
  and saves it at the top of the stash. As with withdrawal, this can change the agent's busy
  state. A steering message or a message from a tool call returns 409 `conflict`.

Both transfers are atomic and reuse the stored content and attachment IDs. Supply a fresh ID
for each new entry or transfer destination. IDs are reserved across both collections for the
agent, even after consumption, withdrawal or deletion. Reuse returns 409 `conflict`. If the
source is no longer pending, including when consumption wins the race, the response is 409
`message_not_pending`. Editing, deleting or sending a missing stash entry returns 409
`message_not_stashed`. Managed children return 403.

### Upgrading to format 20

Stop Fleet and [back up the data directory](#deployment-and-backups-format-17) before upgrading.
Opening a format 19 database enables stash records and receipts without rewriting history.
Older binaries cannot open the upgraded database. HTTP clients that do not use the stash can
ignore the new update field and still advance their subscription revision.

## Messages from tool calls

A tool call can tell its agent that something happened, such as a timer firing or a change it
watches for, by sending it a message through the [agents capability](#subagents). `send` with the
calling agent's own ID queues a message that comes from the driving call, with the origin
`{"type":"tool_call","call_id":"call_1"}`. It goes at the end of the queue, after a person's
queued messages, and wakes the agent as any pending message does, so an idle agent starts a turn
for it. Retrying `send` with the same key returns the same message ID without sending it again.

While the call runs, its messages follow the usual [queue rules](#pending-messages) unless
a [foreground wait](#tool-calls) explicitly accepts one in the current turn. When Fleet
records the call's final result, it consumes all messages still pending from that call on its own
agent. Their input events come in current queue order immediately before the result, in the same
transaction. They can pass other messages and need no turns of their own. This holds on success,
error and cancellation, including when an interrupt ends the turn. Detaching is not a final result.

While its message is pending, the call that sent it can replace the content with `edit` or
withdraw the message with `withdraw`. Content is checked as for `send`, including its attachments. A
message that was consumed or withdrawn, or does not exist, returns `not-pending`, whoever sent it.
For a message that `send` returned, that is final, since a message never becomes pending again, so
a tool can try to change its message and send a new one if it is too late. Retrying an operation
that succeeded with the same key succeeds again without effect, even after the message was consumed
or the call ended. A call can change only the messages it sent. A person's pending messages and
those of other calls return `access-denied`, though a client can change the [pending
messages](#pending-messages) of an agent it can send messages to. Whether a tool replaces, extends
or adds to its pending messages is up to the tool.

`consumed` waits for a message this driving call sent to its own agent. It returns `true` once
committed as input, without waiting for a response or turn end, or `false` if withdrawn. Unknown
IDs and other senders' messages both return `access-denied`. So do messages that left the queue
before the store retained their sender. A foreground call cannot wait for its pending input
to be consumed. This returns `conflict`, even if a concurrent withdrawal or acceptance
could release it. If a foreground task wait blocks consumption instead,
Fleet refuses that wait so the producer can continue. See [tool calls](#tool-calls).

Sending or consuming a tool message does not wake a stalled agent or clear its
[stall](#stalled-agents). Access closes once the driving call is absent, resolved or
being interrupted. New operations and pending `consumed` waits then return `scope-closed`, even
if Fleet consumes the message with the result. Closing a [subagent](#subagents) still withdraws
its pending input. A tool called through [tool access](#tool-access) sends messages as the
outermost driving call, which can change them. The messages count in tool call state and hold
back notifications like any other queued message.

The ordering guarantee applies to results recorded by this version of Fleet. Before upgrading,
let agents consume any pending messages from calls that already have results. Fleet does not
rewrite history or discard these messages on upgrade, so they can still arrive after the result.

Receipts of these operations survive restarts. Message records retain the sending call after
consumption or withdrawal without a database migration. Rebuild plugins that import
`fleet:providers/agents@0.0.0` against the updated WIT files. The interface gained `edit`,
`withdraw`, `consumed` and the `not-pending` error kind.

## Call state

A tool can import `fleet:providers/call-state@0.0.0` without a capability grant. `get`
returns its last private checkpoint, if any. `checkpoint` durably replaces it with bytes
without detaching, suspending or ending the execution. Each nested invocation has its own
checkpoint. They share the driving call's `tool_access_budget_bytes` with its receipts.
Resolving that call removes them all. Use blobs or workspace files for retained content.

Checkpoints don't enter conversation history. State belongs to the call, not the plugin
instance: a retry can reach a different tool if the role changes. Use stable operation IDs
for external work. A checkpoint cannot make an external request atomic with a Fleet write.

`execute` receives the context, `is-retry` and input. A retry can start after a checkpoint
but before Fleet records a detach or suspension. Save enough to repeat that decision. For
example, save a task ID before detaching. On retry, bind it again, emit the detach and
resume polling. For a timer, save the deadline and suspend again if it hasn't passed.

If repeating an operation would be unsafe, return a tool output with `is-error` set.
On cancellation, Fleet stops execution and calls `interrupt` with the context and input.
It can read the checkpoint but cannot replace it. Cleanup must be safe to repeat. Errors
follow normal retry and stall handling before the call can resolve.
Rebuild tools against the current WIT and update them together with Fleet.

## Detached tool calls

A tool can let a call continue in the background. It first gives an output for the model,
such as `Running in the background as task 786f`. Fleet records the detach as an event,
and from then on the call counts as async. The model continues without
waiting, interrupting the agent leaves the call running and interrupting the call stops it. Its
result arrives later, as for an async call, and the agent responds to it. Only the first detach
of a call counts. A blocking call that is already being interrupted cannot detach. For an
already async call Fleet records no detach event, since the model never waited for the call.

The payload of a detach event is

```json
{
  "type": "tool_call_detached",
  "call_id": "call_1",
  "output": {
    "content": [{ "type": "text", "text": "Running in the background as task 786f." }],
    "is_error": false
  }
}
```

Its output has the shape of a tool result's. Compactions include the output as
`tool_call_detached` model input, and tool call queries report a detached call that is still
pending with `"is_async": true`. A result that follows its detach in the model's input is shown
as [user content](#message-origins) that names the call's tasks. Once a compaction replaces the
detach, the result is given to the model the way an async call's result is.

## Suspended tool calls

A tool can end an execution of a call by suspending it until a time in Unix milliseconds.
The call stays unresolved but nothing runs for it, so the tool's plugin
instance can be dropped. Once the time passes, Fleet executes the call again. That execution
is not a retry, so `is-retry` is false, but a retry of it, such as after a restart, sets it.
Intervals, schedules and time zones are up to the tool, which can read the time through
`wasi:clocks/system-clock`.

An async or detached call can also suspend without a time. Only interruption runs it
again, through `interrupt`. This schedules no alarm and does not prevent idle shutdown,
even with open child scopes. Fleet still reconciles closing scopes before idle shutdown
and on restart.

If a blocking call tries to suspend without a time, Fleet logs the error and
[stalls the agent](#stalled-agents) without a deadline. The reason is `tool_error` or
`toolkit_error`. Fix the plugin, then resume the agent to retry the call.

Suspending adds no event, so the model does not see it, and is independent of detaching. A
blocking call that suspends keeps the turn waiting, as one that is still running does. A detached
or async call that suspends does not delay the turn. Interrupts treat a suspended call as any
other unresolved call. Subagents and other resources of the call remain, since the call is
unresolved. Tool call queries report it as pending.

A time that has passed, also while Fleet was stopped, wakes the call once as soon as possible.
Waking or interrupting a suspended detached or async call does not cancel a model request or
compaction in progress, so the request and its retries can delay the call's next execution or
interrupted output. Interrupting the agent cancels the request instead, and blocking calls are not
delayed this way, since a turn makes no model requests while one waits. The calls of a stalled
agent do not wake until its stall clears. While a call waits for a time, Fleet does not shut down
when idle. Only calls Fleet executes for an agent can suspend. A call made through tool access
that suspends fails. Tool providers must be rebuilt against the updated WIT files, since `suspended`
now takes an optional timestamp. Rebuild providers exporting `setup` too: `required-access`
now includes `agent-tasks`.

## Tool calls

Approve `"tool_calls": true` in a provider's capabilities and import
`fleet:providers/tool-calls@0.0.0`. A tool call can read the state of its agent's other
unresolved tool calls, wait for that state to change and interrupt them. The driving call is
excluded from the pending list but its handles still resolve to it. Access closes once the
driving call is absent, resolved or being interrupted. Any tool call can use `bind` and
`detaching`. All other operations require approval.

**Upgrade the host and plugins together.** The `tool-calls` WIT interface replaces
`request-turn-end` and `withdraw-turn-end` with `accept-message`. Rebuild importers
(`tasks`, `agents`, `codemode`, `mcp`, `tools` and any custom plugins) against this WIT.
`cargo plugins` builds the bundled plugins. Review existing `tool_calls` grants: a granted
foreground tool can now accept queued tool input. No new grant is required.

Before switching, drain or interrupt calls using the removed tools and remove
`tasks:yield`, `tasks:withdraw_yield` and `tasks:turns` from roles, scripts and prompts.
Replace the plugin files and update any pins. `tasks:default` still provides `wait` and
`cancel`. No database migration is needed. Old pending turn requests and nested edits
are ignored and their records are removed with the driving call. A tool result no longer
ends a turn. This does not change a model provider's `yield` or continuation.

Task handles let a model name its tool calls. A call binds a handle to itself with `bind`, such
as a name from its input or an ID it receives from a service. Fleet stores the binding with the
call. Binding a handle the call already holds succeeds, and a call can hold more than one. Binding
fails with `handle-in-use` while another unresolved call of the agent holds the handle, including
one being interrupted, so a handle names at most one unresolved call. It can be bound again once
its call has a result. A call binds its handles before it reads the state, and before it detaches,
since the model may learn a handle from the detach's output.

A tool that takes a name chosen by the model declares the input property that holds it in its
extensions, such as `"fleet.task_handle": "task"`. A call with a string in that property declares
the name, and one without declares nothing. The tool still binds the name itself, before any other
handle, whenever the call carries one, whether or not the call is async or detaches. A direct
`agents.spawn` claims a name atomically with publication. Otherwise `bind` claims the name,
and the tool reports a refused bind in its own words. A name a tool invents while it runs,
such as an ID from a service, needs no declaration, since the model only learns it after the bind.

A handle resolves among the calls in the driving call's context: the pending calls of the latest
compaction before the driving call's response, and the calls of the responses since, up to and
including that response. It is pending while the call that holds it has no result, and otherwise
completed with the call that finished last. A call never sees later calls that reuse its handle.
Calls in the same response see each other, whichever runs first. A pending handle is never left
out of the state. Any other requested handle is left out while another unresolved call in the
context declares it and has bound no handle, and is reported once that call binds a handle or has
a result. Each of these changes the revision, so a call can wait for them. Nothing else holds a
handle back: a misspelled handle is unknown at once, even while calls that never bind run beside
it. A call that declares a handle and never binds it holds back only that handle, until it has a
result. A tool that binds a name chosen by the model without declaring it still works, except that
a call in the same response can report the name as unknown, or as completed with an earlier call,
before it is bound. Tools report unknown handles in their own words.

Declarations are read from the agent's current role and tool listings when the state is read, and
only for unresolved calls that have bound no handle. A change to the role, a plugin or its
listings can therefore change what such a call declares. Such a change does not change the
revision, so a waiting call sees it once something else does.

The state also counts the messages the agent had not seen when the driving call was made,
including those sent since. While access is open, the counts never decrease as messages are
consumed, though withdrawing a pending message removes it from them. A pending handle completes
with the same call. A completed handle stays completed,
even when a later call reuses it, unless a call in the context binds it. A change to the role or
tools can still leave it out while an unbound call declares it. Waits on these conditions do not
depend on timing. Waiting for input suits synchronous waits: a steering message is consumed once
the wait returns. The queued count includes clients and does not by itself indicate a tool
message.

To wait for tasks, use `wait` with the revision and pending call IDs from `state`, then read
`state` again on wake. Pass `all` if every call must finish or `any` if one is enough. A name
left out until a call binds is still a possible escape for `any`: wait for a revision with
`state` instead. State reads and cancellation do not declare task dependencies.

To also accept a queued tool message, check steering and the task condition first. If neither
is ready, call `accept-message` with the same revision before waiting. On `false`, wait for
a revision newer than that snapshot as usual, including if it already changed. On `true`,
one such input has been committed since the response that made the driving call. If none
had been committed, Fleet took the first queued tool message in current queue order,
skipping clients. An edit, withdrawal or producer flush that changes the revision wins
over a stale acceptance. Acceptance does not end the turn or return message contents.

The driving call must still be blocking, without a detach timer. Otherwise acceptance
returns `conflict`. Nested calls share that eligibility and baseline. Parallel waits from
the same response and retries observe the same input rather than draining the queue.
Return control to the model to see the message and establish a fresh baseline. The
[tasks plugin](../fleet-plugin-tasks#accepting-messages) exposes this as `messages: true`.

Fleet tracks live `wait` and `consumed` operations by outermost driving call within one agent.
A task wait can return `conflict` for a dependency cycle even without a revision change. A
provider that will detach on an independent timer signals `detaching` before starting waits
on each attempt. This counts as an escape for consumption even before the detach commits.
It does not detach the call or allow it to wait for its own result. Nested signals are ignored.
The graph is not persisted.

Bindings survive restarts and do not change with the agent's role or its tools. Calls made before
this version of Fleet lose the handles their tools declared. Finished calls keep none, and running
calls have none until their tools bind them, as the agents plugin does when it retries such a call.
The database format is unchanged, since the new fields are optional. An older version can drop
them when it rewrites a call, which loses its handles but nothing else.

The [tasks plugin](../fleet-plugin-tasks) provides `wait` and `cancel` tools on this
interface, and `oneshot_agent_async` in the [agents plugin](../fleet-plugin-agents) declares and
binds its `task` input as a handle. The [MCP plugin](../fleet-plugin-mcp#tasks) binds the IDs of tasks
that servers start for its calls.

## Tool access

Approve `"tool_access": true` in a provider's capabilities and import
`fleet:providers/tool-access@0.0.0`. A tool call can list every tool of its agent's current role,
including hidden ones, with their definitions, and call them. A call runs with the config and
parameters a direct call would get, and with a call ID that stays the same when the call is
retried. A tool that is not in the role returns `tool-not-found`. Calls are not events and do not
appear in queries or the API. Access closes once the driving call is absent, resolved or being
interrupted.

Keys identify calls within the driving call. Fleet records that a call started before running the
tool and stores its output, including outputs with `is-error` set. Calling a key again returns the
stored output without running the tool. A call that started without storing an output runs again
as a retry. A call that fails stores no output: the caller gets the error with its recovery, and
calling the key again retries the tool. A caller can fail its own call with that error, and when
Fleet retries it, replay its calls to continue. When a caller is cancelled, Fleet interrupts
unfinished nested calls before interrupting the caller. A tool removed from the role can no
longer be asked to clean up. Dropping an individual request does not cancel the driving call.
Calls with the same key run one at a time. Reusing a key with another tool or input conflicts.
Calls ignore a tool's `is_async`. A call that detaches runs on until its output, and a call
that suspends fails with recovery `never`. Outputs are limited as for other tool calls.

`tool-access.checkpoint` replaces the same [call state](#call-state) as `call-state.checkpoint`
and forgets the calls with the given keys in one transaction. A running call cannot be
forgotten. Forgetting a call also forgets the receipts and state of the calls it made, but not
their effects or the receipts of other capabilities. A key identifies a call until it is forgotten.
A forgotten key used again is a new call, with a new call ID and its own operation keys in other
capabilities.

A tool called this way may use scoped capabilities as its caller does. They belong to the
outermost driving call: agents it creates are owned by that call and run until it ends, tool call
access sees that call's context and binds handles to it, and further calls through tool access
share its receipts and budget. Only the driving call's own tool and input declare handles, so a
call in the same response can report a handle that a nested tool binds as unknown before it is
bound. Its operation keys are namespaced by the keys of the calls leading
to it, and it has its own state. Attachments a tool creates are held by the agent, so the driving tool
can return them.

Receipts and state survive restarts and are deleted when the driving call resolves or the agent is
deleted. `tool_access_budget_bytes` limits their stored size within a driving call. A call does
not start while the limit is exceeded and returns `budget-exceeded`, but a call that started
stores its output even if that exceeds the limit. A checkpoint whose state alone exceeds the
limit is rejected. Plugins using tool access must read state through `call-state.get`.

The [code mode plugin](../fleet-plugin-codemode) provides `execute`, which runs JavaScript that
calls the tools of the role through this interface. Scripts can sleep and, with agents access,
message their own agent. Give `execute` a `task` name and `background_after_ms` to let the call
continue in the background.

## Stalled agents

Fleet retries failed work with backoff and logs each failure, since time often fixes it. Some
errors need a change first, such as a role naming a missing model or tool, agent parameters
the role cannot apply, or a provider that needs the user to sign in. Others name a time before
which retrying fails, such as a rate limit with `Retry-After`. These stall the agent instead,
until that time if there is one. Fleet logs the error once, records why the agent is stalled,
and starts no new work on it. Stalling does not cancel tool calls that are already running,
such as subagents, and recording their results does not clear the stall. Stalling adds no event
and does not end the turn, so an agent waiting on a stalled subagent keeps waiting. Stalling does
not change the inbox or itself send a notification. Stalled agents stay stalled when Fleet
restarts.

Sending a message to an agent, interrupting it or its tool calls, or resuming it clears its
stall. So does its deadline passing, including while no client is connected. Fleet then works
on the agent again, and it stalls again if that work hits the same error. Deadlines that passed
while Fleet was stopped clear when it starts. While a deadline is pending, Fleet does not shut
down when idle, so the agent retries on time. Stalls without a deadline wait for a person and do
not by themselves keep Fleet running, though tool calls still running do. Changing roles,
plugins, credentials, or configuration does not clear stalls, and neither does a
[message from one of the agent's tool calls](#messages-from-tool-calls). A subagent whose driving call ends
has its stall cleared as its scope closes.

Agent activity and summaries report `stalled`, the reason or `null`, `stalled_until`, the
deadline in Unix milliseconds or `null`, and `stalled_descendants`, how many agents created by
the agent's tool calls, and theirs, are stalled. All update through the agent and collection
subscriptions. A reason has a `kind` and the names involved, never a message:

| `kind` | Fields |
| --- | --- |
| `role_not_found` | `role` |
| `model_not_found` | `role`, `model` |
| `tool_not_found` | `role`, `alias`, `tool` |
| `toolkit_not_found` | `role`, `alias`, `toolkit` |
| `invalid_model_parameters` | `role` |
| `invalid_tool_parameters` | `role` |
| `invalid_toolkit_parameters` | `role` |
| `invalid_extension_parameters` | `role` |
| `model_error` | `model` |
| `tools_error` | `role` |
| `tool_error` | `tool` |
| `toolkit_error` | `toolkit` |
| `unknown_tool_error` | `alias`, and `toolkit` for a toolkit's tool |

For example, `GET /agents/1/activity` returns

```json
{
  "turn": "active",
  "interrupt_pending": false,
  "interrupt_includes_async_tool_calls": false,
  "stalled": {
    "kind": "tool_not_found",
    "role": "researcher",
    "alias": "search",
    "tool": "web:search"
  },
  "stalled_until": null,
  "stalled_descendants": 0
}
```

To find the stalled agents below agent `1`, follow `stalled_descendants` down with
`GET /agents?parent=1&stalled=true`. It scans only those of agent `1`'s children that are
stalled or have stalled descendants, without reading the others. It combines with `state`,
`direction`, `limit`, `from`, `until` and `since` like other scans of children, with the same
order and positions. `stalled` accepts only `true`. Using it without `parent` or with `call`
returns 400. A child enters and leaves the scan in the transaction that changes its `stalled`
or `stalled_descendants`.

`POST /agents/1/resumes` with JSON `{}` and an `Idempotency-Key` resumes agent `1` and every
stalled agent below it, returning 202. Fleet retries their outstanding work. Agents that
aren't stalled are not woken, though their `stalled_descendants` counts update.

Model and tool providers report these errors with the `recovery` of their errors: `never` for
errors that need a change, and `at` with a time the service gave for errors that clear by
then. The [OpenAI plugin](../fleet-plugin-openai) reports `never` for missing credentials,
billing errors and spend limits, and `at` for a usage limit with a reset time or a rate limit
with `Retry-After`. Other errors are `unknown` and retried with backoff. Rebuild provider
components against the updated WIT files before using this version.

## Deleting agents

`DELETE /agents/1` deletes root agent `1` and the agents its tool calls created, recursively,
and returns 204. It takes no body or `Idempotency-Key`, and deleting an agent that does not
exist also returns 204. A subagent is deleted with its root. Deleting one directly returns 403.

One transaction removes the agents' records, events, messages, tool calls, stalls, notifications and
scopes from `fleet.db`, but keeps [token usage](#token-usage) totals. Client idempotency receipts of
requests about them are replaced by a SHA-256 fingerprint, so a retry still succeeds without effect
and a reused key still conflicts. Receipts of requests their tool calls made are removed. The
transaction deletes each blob owned by these agents, even when other agents have attached it.
Their messages and history keep the reference, not a copy. A tombstone with only the ID lets
Fleet distinguish a deleted attachment during replay from an invalid new attachment.

In-flight model requests and tool calls, including async ones, are dropped. A dropped tool call
may still have had external effects. The transaction replaces the agents' pending workspace
releases with one for each agent, which keeps the role name and config the agent had. Each
agent's own environment is then [released](#workspaces) under the current definition of that
role once no tool call is using it, and tool calls of deleted agents cannot use it again. The
releases survive restarts and are retried with backoff while the provider fails. A release whose
role was deleted is logged and dropped, and one whose role no longer configures an owned
workspace does nothing. Agents that use a parent's workspace or a shared `id` release nothing.
Releasing a subagent's environment that was already released when its scope closed succeeds
without effect.

Collection reads omit deleted agents, and collection subscriptions report them in `removed`: roots
in the root subscription and children in their parent's.
Fleet keeps each agent's ID and the collection revision of its deletion, so a resumed subscription
cannot restore the agent. Creating an agent with that ID returns 409. Agent and preview
subscriptions end, and reads of a deleted agent return 404.

The deleted rows are removed, not hidden. The database does not overwrite freed pages, so their
bytes can remain in `fleet.db` until the pages are reused.

## Agent databases

The [SQL plugin](../fleet-plugin-sql) provides `create_database` and `sql`,
including atomic waits and claims. Approve `"databases": true` only for trusted
providers. It grants [the host interface](../fleet-wasm/wit/databases.wit), not
filesystem access. Existing providers default to no grant. A database URI is a
bearer secret usable by unrelated agents with SQL access. No client API is needed.

The creating **agent** owns the database, independently of the call, workspace,
turn or provider. [Deleting the agent's tree](#deleting-agents) revokes the URI
in the deletion transaction, even for other trees. In-flight writes can finish;
parked callers in other trees receive a tool error. File cleanup is asynchronous
and resumes after restart. Deleting a caller does not delete databases it merely
used or undo its writes. Deletion does not securely erase disk pages or backups.

### Deployment and backups (format 17)

Stop Fleet and back up the data directory before upgrading. Format 17 records
ownership and cleanup in `fleet.db` (redb). Older binaries cannot open it. For
older stores also see [format 16](#upgrading-to-format-16). Rebuild the server
and **all** plugins exporting `setup` or importing `agents` together, including
installed components. `required-access` gains `databases` and `spawn` takes an
optional prompt. [Build commands](#upgrading-the-child-interfaces) include the
SQL plugin. Update remote pins, locks and grants before resuming work.

SQLite is bundled into the server. `fleet.db.databases/` beside `fleet.db` is
created on demand. Each database directory contains `main`, `receipts` and
possibly recovery journals. Use one Fleet process and a private persistent
local filesystem with reliable locking, sync and atomic deletion. Keep the entire
directory on one volume, outside agent workspaces and provider mounts. Use a
stable absolute UTF-8 data path. Do not open or modify these files independently.
There is no service to provision or WAL checkpoint to run.

For backups **stop Fleet** and copy `fleet.db` and the entire sibling directory
as one unit, including journals. Restore the matching pair at the same path
with matching providers and plugins. Mixing snapshots or losing just the
receipts can invalidate replay guarantees. Roll back with a pre-upgrade backup
and its matching binary and components, not by downgrading in place.

## Attachments and blobs

Messages and tool results accept attachments alongside text:

```json
{
  "type": "attachment",
  "blob_id": "123",
  "media_type": "video/mp4",
  "name": "recording.mp4"
}
```

The media type must match the blob. The optional filename belongs to this occurrence, not the
blob. It may contain up to 1,024 UTF-8 bytes without control characters. Treat it as untrusted
text, not a path. For existing clients Fleet still accepts `{"type":"image","blob_id":"123"}`
for images and returns that shape for unnamed images. HEAD on the blob gives the exact type.

Blob IDs, like agent IDs, are decimal strings. Bytes are immutable and stored in separate raw
tables in `fleet.db`. Events contain references, not base64 payloads. The host assigns random
128-bit IDs. Anyone with the ID and blob access in this Fleet can read the blob. Treat IDs as
sensitive. There is no listing endpoint.

Models see `fleet://blob/123`. Use `![chart](fleet://blob/123)` for an inline image or
`[file](fleet://blob/123)` for a link. A bare URI stays text. Only explicit attachments supply
media to a model. The basic tools plugin accepts a blob URI as `read.path` to return media
as an attachment or read UTF-8 text within the configured limit. Use `write.blob` to copy
the original bytes to a workspace file. These arguments and the
delegation tools' `attachments` use canonical `fleet://blob/<decimal>` URIs, not IDs, signs,
padding, queries or fragments. A bare decimal `read.path` is still a filename. Delegation
returns text without interpreting it as a list of attachments.

### Upgrading to format 16

Stop Fleet and back up `fleet.db` before upgrading. Rebuild all plugins that use `content-block`.
The WIT `attachment` case replaces `image`. Earlier image blocks without an exact media type
reach plugins as `image/*`. Use blob metadata for the actual type. Format 15 upgrades without
changing blob IDs, uploads, history or receipts. Older binaries cannot open the upgraded database.
To roll back, restore the backup with its matching binary and plugins.

For formats 5 through 14, finish active tools and send pending drafts first. Allow space for a
second copy of the blob data. The upgrade includes the following format 15 changes:

- The upgrade rotates **all** old IDs. It rewrites typed image blocks in messages, events,
  compaction inputs and nested tool results. Old IDs are not aliases. With several holders,
  the old schema cannot identify the creator. The holder with the lowest numeric agent ID
  becomes the sole owner. **Blobs with no holder are discarded**, including completed but
  unattached uploads. They cannot be recovered by their old IDs.
- Incomplete uploads can resume. Old completion receipts are dropped so a guessable upload
  ID cannot reveal a new blob ID. Reload clients to refresh history. Reattach draft images.
- Request receipts keep the original input for idempotency. Fleet does not search text, tool
  arguments, private checkpoints or opaque provider state for IDs. Old references there may
  stop working. The OpenAI adapter reports old image URLs in compactions as incompatible so
  Fleet can rebuild from available history. A provider's remote context may still contain old
  labels or previously sent pixels. Deletion cannot recall those bytes.

Formats before 14 also move pending calls' resume values into their checkpoints. If a custom
tool has both a resume value and a tool access checkpoint, finish its call before upgrading.
Fleet refuses to overwrite either value.
Earlier upgrades recorded detached and suspended tool calls, gave child agents a state,
indexed and counted them by the call that created them, indexed those on stalled branches,
recorded where messages came from and kept receipts of changes to pending messages. Messages
without an origin came from clients. In a format 5, 6 or 7 database, children whose scope has closed
become `ended`, keeping the time they entered their previous section. In a format 5 to 8
database, calls made before the upgrade are counted, and calls that created agents change, so
subscriptions report their counts. Indexing stalled branches changes no summaries or revisions.
A format 5 database also gains an index of each agent's request receipts.

Image uploads accept PNG, JPEG, GIF, and WebP, up to 10 MiB per image. The server validates the
actual format and decodes with resource limits (8,192 pixels per edge and 32 million pixels).
Audio and video uploads accept `audio/wav`, `audio/mpeg` (MP3), `audio/mp4` (M4A) and
`video/mp4`, up to 40 MiB each. Fleet inspects container headers, not codec support or duration.
Messages allow up to 20 attachments and 40 MiB total. The original bytes are not changed.
These are resource limits, not a promise that a model can consume the files.

### Resumable HTTP uploads

Uploads and blob reads require Fleet's usual Bearer token or session cookie. Blob IDs are
not signed public URLs. The web proxy also rejects cross-origin requests.

1. `POST /uploads` with JSON `{"id":"123","media_type":"image/png","size":12345}`.
   Allocate a random 128-bit ID and reuse it when retrying. Matching creation retries succeed.
2. `HEAD /uploads/123` returns `Upload-Offset` and `Upload-Length`.
3. `PATCH /uploads/123` with `Content-Type: application/offset+octet-stream`, an `Upload-Offset`
   header, and at most 1 MiB of raw bytes. The offset advances atomically. A mismatched offset
   returns 409 without modifying the upload. After an uncertain response, HEAD before resending.
4. `POST /uploads/123/complete` with JSON `{}` validates and publishes the blob, returning
   `{"blob_id":"456"}`. Completion is idempotent. Always use the returned blob ID, not the
   upload ID. Before completion the blob cannot be read or attached.
5. `GET /blobs/456` retrieves the original bytes; HEAD returns their media type and length.
   A single byte range, including a suffix, returns 206 or 416 if unsatisfiable. Malformed and
   multipart ranges are ignored. Partial reads of large audio and video files verify only the
   1 MiB chunks they touch.

A completed upload is staged until the first attachment claims it in the same transaction
as the message, stash entry or tool output. Further attachments do not transfer or share ownership.
`DELETE /uploads/123` discards the session and **any unclaimed blob**. It cannot delete a
claimed blob. Do not cancel uploads needed for retries. Sessions and unclaimed blobs expire
24 hours after session creation. Expired staged bytes become unreadable
and are reclaimed at open or on a new upload. Incomplete and unclaimed uploads together are
limited to 64 and 256 MiB. This is not a tus-compatible endpoint.

### Plugin access

Approve `"blobs": true` in a provider's `capabilities` and have its component import
`fleet:providers/blobs@0.0.0`. The host supplies metadata, bounded reads, and immutable writes.
Model generation and compaction get read-only access to the configured blob provider, including
older blobs that are no longer in the current input. Compaction does not revoke access.
Tools can read by ID and create blobs owned by the executing agent. The host assigns the ID.
`put(media-type, content)` returns `(blob-id, blob-metadata)`. Retrying with the same owner,
media type and bytes returns the same ID, not another agent's ID. The Rust `fleet_kit::Blobs`
port follows the same contract. `Store` itself is read-only; use `Store::agent_blobs` to write.

With the same blob grant, model calls can import `fleet:providers/media@0.0.0` to inspect
recordings and extract samples over a half-open time interval. Tools and metadata lookups
cannot use it. The host decodes in an isolated Linux process, not in the plugin. The Nix
server package supplies the programs. For a Cargo build, install `ffmpeg`, `ffprobe`,
`bwrap` and `prlimit` in `/usr/bin`. The runtime must allow Bubblewrap to create user and
network namespaces. Processing fails rather than running the decoder without isolation.

The server creates temporary recordings and audio clips under `media` in its cache
(`$FLEET_DIR/cache/media` when `FLEET_DIR` is set). Each data directory has a separate
subdirectory. The server clears leftover recordings there on startup. Do not remove these
files while the server is running.

The packaged server does not require `/tmp` for media processing. A system installation
of Bubblewrap may still require `/tmp` as a mount point. `fleet sandbox` has no Fleet cache
and uses the system temporary directory instead.

Each provider can run two decoders at once and cache up to four seekable source files and
40 MiB of derived samples. Each use checks that the source is still available. Extraction is limited
to 128 images, 16 MiB of JPEG data and five minutes of mono WAV audio. The deadline is
30 seconds per process. See the [OpenAI plugin](../fleet-plugin-openai/README.md#attachments)
for delivery and replay behavior.

Native model providers use `OpenAiModels::with_blobs(...)` and optionally
`with_media(fleet_media::Ffmpeg::new(blobs, directory))` with the same blob access and a
private directory for temporary files.
The OpenAI adapter stores durable references rather than data URLs in compactions.
For out-of-tree adapters, regenerate bindings and update any `Blobs` implementation
(deny `put` for models). Use
`fleet_kit::blob_uri` for labels and include the Markdown hint. Resolve only typed attachments,
including on replay. Replace an absent attachment or a read racing deletion (`not-found`) with a
short note; propagate permission, corruption and storage errors. Reject incompatible old
compactions with the normal provider error. Test generation, compaction and replay after owner
deletion before switching over.

## Notifications

Fleet sends a Web Push notification to every registered device when a model completes a
top-level turn with no queued messages. Interrupted and refused turns,
snooze expiry and restoring an agent do not notify.
The payload is a [Declarative Web Push](https://www.w3.org/TR/push-api/#declarative-push-message)
message such as

```json
{
  "web_push": 8030,
  "notification": {
    "title": "Fix the build",
    "body": "The build passes again.",
    "navigate": "https://fleet.example/#agent/123",
    "tag": "agent-123"
  }
}
```

The title is the agent's title, or its role and the end of its ID. The body is the final reply as
plain text with whitespace collapsed, or "Finished" when the reply has no text. Markdown is not
removed. `navigate` opens the agent at `/#agent/{id}` on the origin that registered the device. It
is relative when that origin is not HTTPS. Browsers with declarative push show the notification
themselves. Others pass it to the service worker's `push` event. Messages are padded to 2048 bytes
so their size does not reveal the reply length, and long replies are shortened to fit.

1. `GET /notifications` returns `{"web_push":{"public_key":"..."}}`, the base64url VAPID public
   key to pass as `applicationServerKey` when subscribing.
2. `PUT /notifications/devices/123` with JSON
   `{"transport":"web_push","label":"Chrome on Android","endpoint":"https://...","keys":{"p256dh":"...","auth":"..."}}`
   registers or replaces a device and returns 204. Allocate a random 128-bit ID per browser and
   reuse it. Endpoints must use HTTPS and cannot be localhost or a non-public IP address.
3. `DELETE /notifications/devices/123` removes a device and returns 204, even if it is unknown.

Notifications are stored in `fleet.db`, one per agent, and delivered at least once. Before
sending, Fleet checks that the agent has no newer events and nothing queued. Pushes use a 12 hour
TTL and a per-agent `Topic`, so a newer notification replaces an undelivered one. Temporary push
service failures are retried three times, then dropped. Devices whose subscriptions have expired
are removed.

The VAPID key pair is generated on first start and kept in a credential store in the
`notifications` directory beside `fleet.db`. Deleting it invalidates every subscription. Clients
resubscribe when they see a new key.

## Token usage

Fleet totals the tokens that providers report for every model response and compaction it
stores, by UTC hour, model, role and kind. Refusals with reported usage count toward
`model_response` totals. `GET /usage` reads these totals:

| Parameter | Value |
| --- | --- |
| `from` | Required. The inclusive start in Unix milliseconds. |
| `until` | Required. The exclusive end in Unix milliseconds, no earlier than `from`. |
| `group_by` | Optional. A comma-separated list of `model`, `role` and `kind`. Without it, each interval has one total. |
| `interval` | Optional. `hour` or `day`. Without it, each group has one total for the whole range. |
| `utc_offset` | Optional. The offset of local time from UTC in minutes, from -1080 to 1080, that `day` intervals start at. It defaults to 0. |

For example, `GET /usage?from=1765170000000&until=1765342800000&group_by=model&interval=day&utc_offset=-300`
reads two days in UTC-5 and returns

```json
[
  {
    "start": 1765170000000,
    "model": null,
    "input": 64000,
    "output": 2100,
    "cache_read": 0,
    "cache_write": 0,
    "requests": 1
  },
  {
    "start": 1765170000000,
    "model": {
      "provider_id": "openai",
      "model_id": "gpt-5"
    },
    "input": 182000,
    "output": 9100,
    "cache_read": 151000,
    "cache_write": 0,
    "requests": 41
  },
  {
    "start": 1765256400000,
    "model": {
      "provider_id": "openai",
      "model_id": "gpt-5"
    },
    "input": 97000,
    "output": 4400,
    "cache_read": 80000,
    "cache_write": 0,
    "requests": 23
  }
]
```

Totals are ordered by `start`, then by group, and intervals and groups without usage are
omitted. `start` is present only with an interval. `model`, `role` and `kind` are present only
when grouped by them. `model` is `{"provider_id":...,"model_id":...}`, or `null` when the model
is unknown. `role` is the agent's role name when the tokens were used, and a subagent's tokens
count under its own role. `kind` is `model_response` or `compaction`. `input` includes
`cache_read` and `cache_write`, so the share of input read from cache is `cache_read / input`.
`requests` counts stored responses, refusals with reported usage and compactions. A provider
may make several HTTP requests for one of them, such as when the OpenAI provider continues
a response that reached its token limit.
The OpenAI provider sums token usage across these requests. The event's `usage.context`
counts only the final request's input and output. Fleet uses this size to decide when to
compact. Context size is not summed in `/usage`.

The range selects the UTC hours that start within it. A day's `start` is local midnight, and the
day holds each hour that starts on it. With an offset that is not a whole number of hours, the
day's first hour starts less than an hour after its `start`, such as 30 minutes for 330 in India.

A compaction's model is the one named by the compacted context it returns, which bundled
providers always include. Its tokens are totalled under an unknown model when its context names
no single model.

Totals are kept when their agents are [deleted](#deleting-agents) and are never pruned. Usage
from before Fleet recorded it is not included, and neither are model calls that fail or are
interrupted before their response is stored, so totals can be lower than what providers bill.
Totals count tokens, not cost.
