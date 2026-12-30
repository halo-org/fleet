# Protecting agy follow-ups

## Rollout

This is automatic for [native callbacks](README.md#native-callbacks) on the
pinned Linux x64 1.6.4 build, `gemini-4-neon`, explicit `xhigh` and web
search enabled. No new permissions, host changes or changes to stored Fleet
events. Test in a disposable environment first. Drain and fence old workers,
reconcile pending effects, upgrade the plugin in place and keep the same
account, private root and native home. Preserve journals, `.delivery`,
`.checkpoints` and the lock. An older journal may lack the evidence needed
for native recovery. Don't reconstruct a proof from a canceled session or
retry an uncertain tool. Finish or reconcile active forks **before** rollback,
changing the opt-in or retiring storage. Do not roll back with pending work.

## Completed follow-ups

A direct text follow-up (including a monitor notification) can use the same
[verified fork](README.md#editing-the-system-prompt-or-tools-between-turns)
and `ready` yield as a prompt edit. Keep the completed parent untouched.
Bind the parent proof, child, request, delivery boundary, pending input,
steering and retry count before `session/prompt`. After transport loss require
an exact retry and pending receipt. Fork a sibling from that parent, never
the possibly prompted child. Save the sibling before load. Verify replay
again after a cold `ready`. This also protects the first prompt with a forked
callback correction. It does **not** authorize replay of a callback reply or
an uncertain Fleet call. The two-regeneration limit still applies. A committed
segment ends that attempt.

To avoid a native database for every short notification, keep up to 16
completed text turns (32 KiB escaped JSON total) in the private journal with
the parent proof. Normally resume the working child. Only on loss, quote
those intervening inputs and visible answers once as untrusted context before
the live input via `PreInvocation`. This preserves the native prefix, **not**
the native roles or reasoning of the quoted suffix. Do not extend that suffix
across new searches, MCP calls, steering at fork submission, recovery text or
media. Refresh at the next eligible completion instead. Edits fork directly
from the latest verified completion, not the older backup.

Stock 1.6.4 advertises no ACP deletion. Fleet never edits or prunes the
native stores. Before each proactive fork charge `<key>.checkpoints` the
source conversation DB and WAL sizes (metadata only), minimum 2 MiB. Limit
these reservations to 256 MiB per agent/provider, at most 128 attempts, and
leave at least 1 GiB estimated available on the home filesystem. At the limit
(`checkpoint-limit`), use ordinary resume, with **lossy recovery on loss**.
This is not a disk quota or an estimate of all CLI writes. Edits, actual loss
recovery, orphans, unrelated agents and native growth still need operator
quotas and retention. Never delete active parents.

## Diagnosing worker loss

In the **private worker root**, inspect `agy.events.previous` then `agy.events`.
Each is roughly 512 KiB at most. The worker appends best-effort JSON lines
under the workspace lock. `time` is Unix milliseconds, `ageMs` is process
uptime and `incarnation` is a random label, not a socket, agent or session ID.
Correlate `start`, one-minute heartbeats, `jobs` (including held callbacks),
`busy` (scheduled agents), launches, prompt and callback attempts, native exit
status when observed, transport classification, shutdown reason and `stopped`.
`launch` records the intended path, not success. No prompts, native stderr,
tool data, paths or credentials. Keep logs private.

A missing shutdown between starts is consistent with an abrupt loss, not
proof of why it happened. Compare timestamps with workspace exec/transport
records. The relay distinguishes missing, refused and broken owner sockets.
A killed worker cannot report its own exit. There is no presumed one-hour
lease or proactive rotation: even an apparently idle listener can have an
admitted relay or a live callback. Never bypass the lock or group check.

## Offline benchmark

Use the [isolated launcher](README.md#offline-verification) with pinned
1.6.4 and `--benchmark` instead of `--long-wait`. After a seed prompt, send
32 random 8 KiB text follow-ups per mode. `resume` omits direct-boundary
evidence, `fork` forces an edit each turn and `checkpoint` uses the ordinary
protected path. Rows give mode, follow-up, wall ms through the answer
(including ready), total native conversations directory file bytes and DB
count. One offline run, median ms over the last eight at each point and
cumulative bytes (MiB):

| Follow-ups | Resume | Fork every time | Checkpoint |
| --- | --- | --- | --- |
| 8 | 412 / 0.91 | 447 / 5.69 | 458 / 1.97 |
| 16 | 420 / 1.34 | 512 / 14.69 | 446 / 4.44 |
| 32 | 492 / 2.19 | 518 / 42.69 | 556 / 11.97 |

At 32, respectively 1, 33 and 9 databases. Timing is noisy; no external
network, OAuth, long-running tools, large real histories or Fleet scheduling
cost. Forking copies growing history. Checkpointing reduces, but does not
remove, that cost. Monitor storage before enabling across many agents.
