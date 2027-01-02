# Delegating operations instead of a database

Run `node --test scratch/topology/swarm.test.mjs` (tested with Node 26).
This is a deterministic, standalone design sketch, not Fleet code. No network,
model calls or JavaScript snapshotting. No role changes. The host is trusted;
workers are scripted JSON callers, not untrusted code running in the host.

`swarm.mjs` is the parent program: it sets up an application database and
chooses which operations each child gets at spawn. It can assign a new child
an existing team's tools during the run. No new coordination protocol or
parent callback is needed when a worker submits a draft. Two independently
routed pipelines share one database. Editors can route work back; a reporter
can see only aggregate results. The sole trusted caller ID in a grant is
bound by the host, not by a tool argument. A child may recover its current
job even if it lost the model-visible result and makes a fresh call.

`host.mjs` is a deliberately narrow mock executor for persisted manifests.
Each operation has a description, scalar input fields, a fixed SQL statement
and parameter bindings. Only the first two are model-visible. No user SQL,
closure serialization or access to ambient parent tools. `connect` represents
trusted host setup, not an API exposed to agents. JS is not a sandbox here.

`swarm.test.mjs` probes field/identity confusion, stale submissions, replay
across close/reopen, and replacing a worker. Reopening the file removes any
need for live parent handlers; the test driver still knows which agents to
schedule. Tests serialize operations and inject faults; they do not test
parallel SQLite writers or real crashes. Polling serves only as a deterministic
test driver; real workers should not burn inference on empty polls.

**Not a proposed storage layout.** For convenience this prototype puts grants,
receipts and application data in one trusted SQLite file. In Fleet they must
be isolated: the worker shouldn't get a database URI, and the application must
not be able to update internal grants or receipts. Fleet already has private
SQL receipts. Its scope closure and SQLite operations are in different stores,
so do not assume the sketch's atomic stop+release across them. A practical
alternative: stop and fence the child, explicitly reconcile its outstanding
claims by stable identity, and make release idempotent with the same attempt
check. A dead owner needs recovery policy, not just tool injection. A failover
must not rely on time alone to trigger a Fleet SQL wait.
