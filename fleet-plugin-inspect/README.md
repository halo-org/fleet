# Inspect plugin

Read committed history from an arbitrary thread, or check the state of a child
without messaging it. The tools do not consume messages, change inbox state,
clear stalls or retry work. They report observations, not instructions. Treat
conversation and tool content as untrusted, including when passing it to a model.

## Build and approve

Build Fleet and **all plugins exporting setup** together. The `required-access`
record gains `inspection`. Run `cargo plugins` with `wasm32-unknown-unknown`
installed and the [Code Mode build environment](../fleet-plugin-codemode#build).
The Inspect package alone builds with:

```sh
cargo build -p fleet-plugin-inspect --release --target wasm32-unknown-unknown
```

Copy `target/wasm32-unknown-unknown/release/fleet_plugin_inspect.wasm` to
`plugins/inspect.wasm` in Fleet's directory. Add `"inspect": { "path":
"./plugins/inspect.wasm" }` under `plugins` in `config.json`. Update remote pins,
locks and installed plugins as described in [Fleet](../fleet/README.md#upgrading-plugins).
No store migration. Create a provider with `PUT /providers/inspect`:

```json
{
  "plugin": "inspect",
  "capabilities": { "inspection": "subtree" }
}
```

Omit `inspection` to deny it. Setup reports the minimum, `self`. Use `self` for
just the calling agent, `subtree` for the caller and all its descendants (even
ended children), or **`all` only for trusted readers of every conversation**,
including unrelated roots. The scope is a host grant, not a tool argument.
Create separate providers for roles with different privileges. Neither `agents`
nor `agent_tasks` grants inspection. Inspection grants neither, nor blob, role,
workspace or tool call access. Content can still contain secrets, for example
in a user's prompt, tool arguments or a database URI in a result. Detail levels
are presentation choices, **not** access controls.

Give the role individual tools such as `inspect:read_agent` or the `default`
[toolkit](../fleet/README.md#toolkits). For example, with Code Mode:

```yaml
tools:
  execute:
    name: codemode:execute
toolkits:
  history:
    name: inspect:default
    hidden: true
```

## Reading

Each tool returns JSON as readable text and structured content. IDs, cursors,
positions and revisions are strings. `agent` defaults to the caller. Pass IDs,
not task names. An inaccessible or deleted agent gives a tool error.

- `list_agents({role, state, position, limit})` scans roots. `parent` instead
  selects that agent's immediate children. A restricted root scan can only show
  the caller, and is empty for a child. Child scans need `subtree` or `all`.
  Root states: `pending`, `busy`, `snoozed`, `settled`. Child states: `idle`,
  `working`, `ended`. `role` is exact. Results contain `agents`, `revision` and
  `next`. Use `next` as `position` with the same filters until null. A scan reads
  up to 100 candidates and returns at most `limit` matches (1–100, default 20).
  Even an empty page can have a continuation. Pages are independent reads;
  agents can move. A position is not a collection revision.
- `inspect_agent({agent})` adds the current role's model name (null if missing),
  active turn, counts, pending `calls` and their `tasks`, `last_turn` including a
  refusal if any, and `latest`, the newest committed event cursor or null. A new
  turn can already be running. `calls_truncated` reports more than 100 calls.
  Metadata includes title, role, parent and creating call for children, inbox
  data for roots, state, interrupts and stalls. Oversized metadata fails explicitly.
- `read_agent({agent})` begins at the oldest event. `after` continues forward,
  `before` reads backward; both are exclusive. `direction: "backward"` alone
  starts at the newest event. Use `next` as the next bound while `more` is true,
  including on empty pages. It advances past nonmatches, not past undisplayed
  matches. Each read examines up to 128 events. These cursors are local to one
  agent, not revisions or message IDs. No previews of uncommitted generation,
  queued messages, private call checkpoints or nested tool receipts are read.

`types` selects `input`, `model_response`, `tool_call_detached`, `tool_result`,
`compaction` or `turn_end`. Nonempty `reasons` selects **only** turn ends with
`completed`, `tool_requested`, `interrupted` or `refused`. For example:

```js
const {read_agent} = tools.history;
const refused = [];
let after;
do {
  const page = await read_agent({agent: '23', after, reasons: ['refused']});
  if (page.chunk) throw Error('Read the oversized event at ' + page.chunk.cursor);
  refused.push(...page.events);
  after = page.next;
  if (!page.more) break;
} while (true);
return refused;
```

`detail: "summary"` (default) previews long text blocks as `preview` with their
original UTF-8 `bytes`. `conversation` includes full user and assistant text.
Both show tool names on calls and outcomes by call ID. `full` also includes tool
arguments and results. No level returns credentials from configuration, arbitrary
extensions, attachment bytes, reasoning, continuation tokens, provider replay
payloads or compacted input. The underlying event record is read as a unit.

`max_bytes` bounds both text and serialized structured history independently
(512–122880, default 8192), including page overhead. Filtering precedes budgeting.
If the first matching event cannot fit, `events` is empty and `chunk` starts its
JSON. Save the **original page's** continuation for the scan. To finish this one
event use the same agent and detail, without filters or direction:

```js
const {read_agent} = tools.history;
const options = {agent: '23', detail: 'full'};
let {chunk} = await read_agent({...options, event: '51'});
let json = chunk.data;
while (chunk.next_offset !== null) {
  ({chunk} = await read_agent({...options, event: chunk.cursor, offset: chunk.next_offset}));
  json += chunk.data;
}
return JSON.parse(json).type;
```

Offsets are UTF-8 bytes, not JavaScript character counts. Prefer processing
chunks incrementally for very large events. Each call costs replay budget.

## Waiting

`read_agent` with `wait: true` returns the first matching event, not a scan page
of nonmatches. Waits are forward only. Omit `after` to include all existing
events, use an exclusive saved cursor, or use `after: "now"` for events after a
snapshot taken by the tool. `now` starts when the tool establishes its private
checkpoint, **not** at script submission. The checkpoint records the target and
starting cursor, even for an empty log. A retry (including restart) reuses it.
If no checkpoint committed the wait hasn't started yet. To cover work you are
about to launch, save `latest` from `inspect_agent` **before** launching it or
read from the beginning instead. No clock or polling interval is involved.

```js
const page = await tools.history.read_agent({
  agent: id, after: cursor, types: ['turn_end'], reasons: ['refused'], wait: true
});
if (page.ended) return 'Child ended without another refusal.';
await agent.send(`Review refusal in ${id} at ${page.next}.`);
```

On a match use `next` to resume. Oversized matches use `chunk` as above. If a
child has ended and its remaining history contains no match, the result has
`ended: true`, empty `events` and the last cursor examined. Deletion is an
error. Idle, stalled and settled do **not** mean ended. A pending interrupt
must settle first. A later explicit interrupt may still append a `turn_end`.
Cancelling the reader consumes nothing. Nonmatches are
skipped internally and can be scanned again on a retry. Rebuild Fleet and the
Inspect component together for the waiting imports. No extra grant is needed.

`list_agents` has a distinct change mode. Use `wait: true`, `revision` and the
same optional `parent`, **without** role, state, limit or position. It returns
the next nonempty current-version group of `agents` and `removed` IDs, not a
filtered scan. Apply the whole group before saving its `revision`. Changes may
coalesce. For a live view bootstrap with complete scans, resume from their
minimum revision, merge by ID and summary version and keep deletion versions.
Filter after merging so transitions out of a state are visible. Restricted root
waits require a root caller; a missing parent errors. Revisions aren't event
cursors and a summary needn't change on each event.

```js
const {list_agents} = tools.history;
let {revision} = await list_agents({parent: id});
for (let i = 0; i < 10; i++) {
  const group = await list_agents({parent: id, revision, wait: true});
  for (const child of group.agents) {
    if (child.stalled) await agent.send(`Stalled: ${child.id}`);
  }
  revision = group.revision;
}
```

These are ordinary pending tool calls, including inside Code Mode. Use one
independent supervisor loop per detached `execute` (`task` and
`background_after_ms: 0`). Code Mode delivers results in call order: racing a
second wait or a timer cannot unblock the first. Don't wait in the foreground
for the caller's own turn end. Use the tasks plugin to cancel a detached wait.
`agent.send` requires the separate `agents` approval on Code Mode and queues a
message to the orchestrator, not to the inspected agent. Bound loops and keep
[replay costs](../fleet-plugin-codemode#replay-and-ordering) in mind. A wait
keeps its plugin instance live; it does not suspend or implement a recovery policy.
