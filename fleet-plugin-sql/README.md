# SQL plugin

`create_database({})` creates a database and returns a `fleet://db/` URI as text.
`sql({database, sql, params?, wait?})` runs SQLite on that database. There is no
implicit database, client endpoint, workspace path or separate service.

**The URI is a secret.** It contains 128 random bits. Possession plus access to
`sql` grants full access to the user database, including changing its schema and
dropping tables. The caller need not be related to its creator. Only pass it to
trusted participants. Remember that prompts, tool arguments, results, histories,
logs and backups may contain it. Parameterize values instead of interpolating
untrusted data into SQL. Do not give agents filesystem access to Fleet's data.

## Install

Build the server and plugins together (see [deployment](../fleet/README.md#agent-databases)).
`cargo plugins` builds `fleet_plugin_sql.wasm`. Add a plugin to `config.json`:

```json
{
  "plugins": {
    "sql": { "path": "./plugins/fleet_plugin_sql.wasm" }
  }
}
```

Create the provider with `PUT /providers/db`:

```json
{
  "plugin": "sql",
  "capabilities": { "databases": true }
}
```

That approval grants the provider access to the `databases` host during tool
execution, not to the filesystem, network, workspaces or agent tree. Both tools
are also in its `default` toolkit. Give an orchestrator these aliases, with
[Code Mode](../fleet-plugin-codemode) and [agents](../fleet-plugin-agents)
configured as usual (including `tool_access` for Code Mode and `agent_tasks` for
agents). Make sure the agents provider allows the worker role.

```yaml
tools:
  execute:
    name: codemode:execute
  spawn_agent:
    name: agents:spawn_agent
  create_database:
    name: db:create_database
  sql:
    name: db:sql
```

The worker needs only `sql: { name: db:sql }` under `tools`. It calls `sql`
directly. No `message_agent` is needed.

## Optional discovery

`list_databases({})` returns a sorted JSON array of **secret bearer URIs** for
ready databases created by this agent, including in earlier calls or turns. It
never lists databases merely used by the agent, even a parent's or child's.
There are no labels or creation times. Do not assume the first is the right one.

This tool is outside `default`. To opt in, for example, create a separate provider
with `PUT /providers/catalog`:

```json
{
  "plugin": "sql",
  "capabilities": { "list_databases": true }
}
```

Add `list_databases: { name: catalog:list_databases, hidden: true }` under
`tools` in the trusted creator's role. A new Code Mode call can then find its
coordination database without printing URIs, for example:

```js
const matches = [];
for (const database of await tools.list_databases({})) {
  const {rows} = await tools.sql({database, sql:
    "SELECT name FROM sqlite_schema WHERE type='table' AND name='jobs'"});
  if (rows.length) matches.push(database);
}
if (matches.length !== 1) throw new Error('Expected one jobs database');
return (await tools.sql({database: matches[0], sql: 'SELECT count(*) FROM jobs'})).rows;
```

`hidden` does not protect against tools with `tool_access`. Trust those tools
and the model with all the agent's URIs. A direct result or a script that prints
the list also exposes it to readers of that agent's history, including ancestor
agents with history access. The grant is separate from `databases`
and [must be set manually](../fleet/README.md#opt-in-discovery).

## Example

Use this body in `execute`. Start small before scaling `n` to 1000. Configure
model capacity, token budgets and rate limits accordingly. Spawns return
readiness, not responses. Local children stop when the **outer** call ends, so
keep the script alive until the database reports completion.

```js
const n = 10;
const database = await tools.create_database({});
const run = (sql, params = [], wait = false) => tools.sql({database, sql, params, wait});
await run(`CREATE TABLE jobs(id INTEGER PRIMARY KEY, claimed_by TEXT, answer INTEGER);
           CREATE INDEX available ON jobs(claimed_by, id);
           WITH RECURSIVE ids(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM ids WHERE i<?)
           INSERT INTO jobs(id) SELECT i FROM ids`, [n]);
for (let i = 0; i < n; i++) {
  const task = `worker-${i}`;
  await tools.spawn_agent({task, role: 'worker', prompt:
    `Use the sql tool directly on ${database}. Claim ONE job as ${task} with wait:true:
     UPDATE jobs SET claimed_by=? WHERE id=(SELECT id FROM jobs WHERE claimed_by IS NULL
     ORDER BY id LIMIT 1) RETURNING id
     Pass your name as the only parameter. Square the returned id. Run
     UPDATE jobs SET answer=? WHERE id=? AND claimed_by=?
     with the square, id and your name. Then stop.`});
}
return (await run(`SELECT sum(answer) FROM jobs HAVING count(answer)=?`, [n], true)).rows;
```

For example, a worker's first **direct** call looks like this (replace the URI):

```json
{
  "database": "fleet://db/0123456789abcdef0123456789abcdef",
  "sql": "UPDATE jobs SET claimed_by=? WHERE id=(SELECT id FROM jobs WHERE claimed_by IS NULL ORDER BY id LIMIT 1) RETURNING id",
  "params": ["worker-0"],
  "wait": true
}
```

A successful result might be `{"columns":["id"],"rows":[[1]]}`. Workers may
also wait for jobs inserted later. A claim isn't a lease: a worker that stops
after claiming won't automatically release its job. This example waits forever
if a worker fails. For production, design explicit recovery and completion
conditions. An orchestrator can use a background `execute` task for cancellation.
Code Mode's existing replay, checkpoint, concurrency and in-order result limits
apply. In particular don't block a script on a condition it has yet to produce.

## Semantics

- A normal call runs one or more statements in a single transaction and returns
  the last statement's columns and rows, as both text and structured JSON.
  Use `?` slots and pass a flat array of JSON scalars in statement order.
  Booleans bind as 0/1. Numbered or named placeholders consume SQLite slot
  numbers per statement, including gaps. Missing or extra bindings fail the call.
  BLOB results use `{"hex":"..."}`. Cast large integers to text for JavaScript.
- `wait: true` takes one row-producing statement, including `INSERT`, `UPDATE`
  or `DELETE` with `RETURNING`. If no rows come back, Fleet rolls back **all**
  effects, including trigger writes, and parks the request. If any rows come
  back, Fleet commits before returning. `SELECT count(*)` returns a row even at
  zero: use `HAVING` or `WHERE` to suppress it.
- A single SQL worker per store serializes checks, parking, commits and cleanup.
  It rechecks parked queries after commits affecting their tables, using SQLite's
  authorizer to track reads and possible writes including triggers. Schema
  changes and uncertain dependencies can cause extra checks. Checks coalesce;
  there is no promise to observe transient states or of fairness between claims.
  Time passing alone never wakes a wait. Use indexes and separate tables to
  avoid unnecessary checks.
- The plugin delegates its result and releases its WebAssembly instance. A direct
  wait remains an ordinary pending tool call, not a timer or a detached task.
  It holds no transaction or dedicated thread. **Nested** waits still keep the
  calling script alive. Interrupting drops the registration, not necessarily a
  write already underway. Storage failures use normal Fleet error recovery.
- On restart or retry, the unresolved call runs again. Its agent, driving call
  and nested path identify the operation. Creation recovers the same URI. Each
  successful SQL result is recorded in a private attached database in the same
  SQLite transaction as the effects. Replay returns it instead of claiming twice;
  a call without a receipt checks again and parks if needed. Receipts are cleaned
  after the driving call resolves. A **new** tool call is a new operation.

## Limits

Limits are fixed on the host, not controlled by the provider. Per store: 128
live database reservations, 4096 outstanding operations including up to 2048
parked waits. Each database has a main file capped at 32768 pages and a receipt
file capped at 16384 pages (128 and 64 MiB at 4 KiB per page). Allow additional
space for journals, redb, history and pending cleanup. Use filesystem quotas.

SQL input is at most 64 KiB of JSON, 64 statements, 1024 parameter slots,
128 columns, 1 MiB per SQLite value/row, 1000 returned rows per statement and
96 KiB of result JSON. SQLite also limits schema size, expression complexity,
trigger recursion and program length. Each evaluation has a progress handler
checking roughly every 1000 VM instructions (about 5 million instructions or
250 ms). These are cooperative limits, not hard deadlines for I/O or individual
functions. Temporary tables for internal work use memory. SQLite's hard heap
limit is **process-wide** (128 MiB), not a cap on total server memory.

Use ordinary tables, indexes, views, triggers and DML. Fleet controls transactions
and disallows explicit transaction control, PRAGMAs, ATTACH/DETACH, TEMP objects,
virtual tables and extension loading. Only [allowed built-in functions](../fleet-store/src/databases/sqlite.rs)
are available, not connection state functions such as `last_insert_rowid()` (use
`RETURNING`). `private` and `receipts` are reserved. These restrictions apply to
SQL, not to other tools with host access.

## Exercising 1000 waits

From the repository root:

```sh
cargo test --locked -p fleet-store --features databases --release --test agent_access -- \
  thousand_indexed_waits --ignored --nocapture
cargo plugins --locked -p fleet-wasm-test-worker
FLEET_TEST_WASM="$PWD/target/wasm32-unknown-unknown/release" \
  cargo test --locked -p fleet -- sandbox::tests::databases::thousand_workers --ignored
```

The first test parks 1000 indexed queries on disk under one driving call, then
inserts the key for the last waiter. The second uses in-memory sandbox storage,
Code Mode and 1000 scripted agents. It waits for all workers to report readiness
before opening their gate, not for proof that every worker parked. Neither test
measures live model throughput. Releasing a large group at once can exhaust the
shared WebAssembly instance pool during follow-up model calls, even if every
SQL write succeeds. The swarm checks completion rows, not final model turns.
Stagger releases when many agents need to resume at once.
