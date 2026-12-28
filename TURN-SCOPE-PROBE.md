# Successful branches only (store experiment)

Run `cargo test -p fleet-store --features tool-access --test tool_access`.
This tests whether a failed wrapper can be prevented from silently ending a
turn when its caller catches the error. No scheduling, WIT or plugin changes.

`complete_with_votes` simulates receiving the local requests and withdrawals
of one invocation with its winning output. The tests supply tokens directly.
Each token identifies one proposal, never a mutable name. The effects of
successful children and local effects merge into the parent at the transaction
that accepts the receipt. Withdrawn beats active in either commit order.
An error output propagates neither requests nor withdrawals. Only the root's
accumulator would be considered for scheduling on foreground success.

`votes` is a test observer. The prototype deliberately does not implement
token issuance, access checks on individual tokens, host collection of local
effects, suspension, resource budgeting or atomic scheduling. The per-branch
map is a proof of semantics, not a scalable storage design. Use a distinct
key shape so checkpoints can forget receipts without forgetting their effects.
Driving-call cleanup already removes these records. A committed child counts
regardless of whether a wrapper reads the result. If a wrapper never completes,
its own accumulated children never reach the parent. An attempt that does not
commit its local changes must reproduce them on retry, or checkpoint them with
its state. This is more machinery than eagerly recording a driving-call effect.
