# Does a harness need its own turn driver?

Scratch only, based on `3bf1e09`. **Start with `Models` and disposable sessions.** Require an example where the harness must commit work now, is not finished, and has no blocking call. Only then would I add the signal below. It solves that scheduling problem, not session ownership. No CLI integration or new product setting here.

## What can stay outside core?

A harness can end `generate` at a real synchronous tool request. Return a `ResponseEnd` with the actual call. Fleet commits it, runs the tool and generates again on a result or detach. A supervisor can keep the native process blocked on that request and answer it on the next generation. Treat a continuation token as a cache key for a prefix, not authority to resume an arbitrary process. Check agent, provider, context, binding and expected delta. Evict on mismatch, timeout or resource pressure. Report `InvalidContinuation` for a lost prefix and import the rebuilt input if supported. Don't rerun effects to reconstruct a session. If import is unsafe, surface the error instead of pretending the old turn finished.

This needs **no core change** for synchronous requests, mixed batches, detach, or an async-only handoff where the harness is done. A harness can also buffer async calls until a natural yield if delaying execution is acceptable. It must not acknowledge their durable acceptance before the commit. Neither the process lifetime nor a token determines turn completion.

Counterexample: a client wants to dispatch background work, then do another generation in the same turn even if the work is suspended indefinitely. With a queued follow-up and the background result held back, the actual events are:

```text
ResponseEnd:  input A, async call,           Completed, input B, answer B, Completed
ContinueTurn: input A, async call, answer A, Completed, input B, answer B, Completed
```

Evicting or keeping the process after `ResponseEnd` cannot undo `Completed`. Without B or a result there might be no next request. Waiting in `generate` before returning the call prevents its dispatch. A hidden synchronous tool would fabricate history, block steering and change retries and interruption. Making *all* async-only batches continue would change existing providers. Sending a message is new input, not another generation of A.

## Smallest contract tried

One alternative terminal chunk, not a field on the durable response. `Models::generate` still returns one response. The internal `ModelResult` carries the decision to the existing append:

| Terminal | Any synchronous calls | No synchronous calls (including no calls) |
| --- | --- | --- |
| `ResponseEnd(response)` | Continue after they resolve or detach | Complete |
| `ContinueTurn(response)` | Same | Continue without waiting for async results |

The store already appends `response` and optional `TurnEnd::Completed` atomically. Passing `ends_turn = false` leaves unprocessed history, which is sufficient on restart. No new event, session field, retry path, wake, model lookup, tool execution path or persistence conversion. A token neither requests nor prevents more generation. A continuing request can have an **empty delta**. By inspection this still uses normal role reload, compaction and model selection. This is eligibility, not a promise to call the same provider again.

Cost: the log can contain consecutive responses or a response immediately followed by steering with no intervening result or turn end. Even a provider that never opts in could receive an empty delta or history ending in `Assistant` on a switch. Losing the token can turn the former into the latter. Check the target provider's generation and compaction handling and client rendering before adopting this. The probe does not establish compatibility with real providers, or test switching and compaction with these new inputs.

A public enum addition breaks exhaustive matches. Preview treats both terminals alike. The OpenAI plugin's Rust-to-WIT conversion rejects the new variant rather than silently completing; its provider emits only the old terminal. No WIT change. Only native `Models` can opt in here. There is no product registration. A response field instead would spread a transient decision into constructors, replay and conversions. A provider-wide setting can't distinguish the two outcomes for identical batches.

## What failed or surprised us

The [runtime tests](../../fleet-core/tests/runtime/continue_turn.rs) use `fleet_core::run`, the simulator store and existing tool hooks. A scripted model records actual input; no tools or turn ends are pre-inserted. Seed 5 supplies both tool kinds. Faults and random polling delays are off; explicit tool suspensions, blocked streams, interrupts and partition changes are real.

- Injecting a steer during generation of an async-only batch puts it **before** the first `Completed` with `ContinueTurn`, **after** with `ResponseEnd`. The queued message follows a completed answer in both cases.
- A mixed batch with both calls suspended holds back even steering. Waking just the synchronous call gives `result, steer, response, Completed, queued input`. A detach similarly releases the next generation, with a distinct final result later. Both terminals behave alike here.
- An async-only request to continue can finish and admit the queue while the tool is suspended. Waking the tool later causes another generation. In this always-ready schedule the call wasn't even prepared when the next generation began. Report *accepted*, not *started* or *completed*.
- A pending generation does not receive live steering. In one schedule the async tool has already returned output but the result is still not in the log: reconciliation collects outcomes while awaiting the step. Waiting inside that generation for the committed result can deadlock. Repeated continuations inherently defer the queue. Separately, by inspection, if every step is immediately ready it can monopolize polling: reconciliation polls the step before tool futures and signals. This is not a wait primitive or a budget; use bounded, cooperative steps, not empty polling responses.
- Interrupting a blocked generation settles `Interrupted`, not `Completed`. Excluding async work leaves the suspension intact; including it settles the tool result with the interrupt. Dropping the stream does not prove that a process died or an external write rolled back.
- After committing an async yield and losing the next generation, a new partition and adapter see the token with no delta, reject it, then see the user and assistant call. The suspended call isn't executed again. This demonstrates scheduling recovery, not exactly-once inference, native replay or ownership fencing. A tool already prepared but not durably resolved may still need a retry.
- **Input collision on the unchanged path:** suspend a synchronous call, then (a) interrupt just the tool and steer, or (b) interrupt the agent and queue the same text. Only (b) logs `Interrupted`. Both the token delta and the rebuilt `ModelInput` are identical across the two runs. Neither contains turn ends or message mode. Evicting is safer than guessing which live RPC to resume, but full model input still cannot restore turn-local budgets or infer cancellation. This experiment does not solve that problem.

## Compared with `scratch/native-turn-driver-4b14fc54` (`ced85f0`)

That branch adds `run_with_driver`, a selection path, a session in reconciliation, `TurnStep`, full history and separate error/commit handling (+236/-23 in `fleet-core/src` versus +42/-22 here). `Yield` requests continuation and hands back a session. `Complete` with synchronous calls stalls there; here the existing `ResponseEnd` behavior is preserved. That driver can see `TurnEnd` and the committed cursor, unlike `Models`. Its path bypasses `ModelRequest`, model input recovery, compaction, previews and product `TaskModels` projection. It retries appends with the same step; the ordinary model path can regenerate on retry. Neither port makes external effects exactly once.

[Control probe](driver.rs) against that branch's **actual `run_with_driver`** (not its Python adapter): after an async-only yield the next step gets the session. A lone synchronous suspension loses it even with the outer runtime kept alive. Add an unrelated running async sibling and the same suspension retains it. `Wait` can drop the reconciliation task when no tool futures remain. Session presence is a cache hint, not a reliable turn boundary. A driver does buy scoped cleanup and richer observations; pursue that separately only if safe cold import or cancellation requires them. A long-lived duplex process, explicit cancellation acknowledgement or durable ownership would need more than a continue bit.

## Reproduce from the repository root

```sh
git diff 3bf1e09 -- fleet-core/src fleet-store/src/preview.rs fleet-plugin-openai/src
cargo test --locked -p fleet-core --test runtime continue_turn
cargo test --locked -p fleet-core
cargo test --locked -p fleet-simulator -p fleet-store -p fleet-models -p fleet-plugin-openai --all-features
cargo clippy --locked -p fleet-core -p fleet-simulator -p fleet-store -p fleet-models -p fleet-plugin-openai --all-features --all-targets -- -D warnings
cargo fmt --all --check
rustfmt --edition 2024 --check experiments/continue-turn/driver.rs
cargo build --locked -p fleet-plugin-openai --target wasm32-unknown-unknown
```

Controls use separate temporary trees. Fetch both scratch refs first if needed. The second runs the existing cooperative subprocess/supervisor tests with unmodified core (Unix, Python 3). Neither uses external inference.

```sh
driver=$(mktemp -d)
git archive ced85f0 | tar -x -C "$driver"
cp experiments/continue-turn/driver.rs "$driver/fleet-core/tests/driver_probe.rs.inc"
printf '\n#[cfg(test)]\n#[path = "driver_probe.rs.inc"]\nmod driver_probe;\n' >> "$driver/fleet-core/tests/runtime.rs"
(cd "$driver" && cargo test --locked -p fleet-core --test runtime driver_)

models=$(mktemp -d)
git archive 8736cde | tar -x -C "$models"
(cd "$models/experiments/harness" && cargo test --locked)
```
