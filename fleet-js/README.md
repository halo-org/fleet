# fleet-js

A small, resumable interpreter for orchestration scripts. Rust only, including on
`wasm32-unknown-unknown`. No Fleet, I/O, database, clock, random source, async
executor or guest imports. Not a browser, Node, or a conforming ECMAScript engine.

## Driving a run

`Program::compile` takes the **body** of a strict async function. Keep the immutable
program separate from the machine. Each `Machine::new` gets a fresh heap. Install
bindings with `bind(&["namespace", "name"], "identifier")` before running.

```rust
use fleet_js::{Call, Host, Machine, Program, Status};

struct Bindings;
impl Host for Bindings {
    fn call(&mut self, name: &str, args: Vec<Option<String>>) -> Call {
        assert_eq!(name, "read");
        Call::Pending(args[0].clone().unwrap())
    }
}

let program = Program::compile("return (await api.read('one')).length").unwrap();
let mut vm = Machine::new(&program);
vm.bind(&["api", "read"], "read").unwrap();
assert_eq!(vm.run(1000, &mut Bindings), Status::Waiting);
let bytes = vm.snapshot().unwrap();
let mut vm = Machine::restore(&program, &bytes).unwrap();
let op = vm.pending().next().unwrap();
assert_eq!(op.input, "\"one\"");
vm.resolve(op.id, Ok(Some("[1,2,3]"))).unwrap();
assert_eq!(vm.run(1000, &mut Bindings), Status::Complete(Some("3".into())));
```

- `Host::call` runs inline. Keep it deterministic and bound its resource use.
  Arguments and immediate results are JSON texts (`None` for `undefined`).
  A callable argument throws a `TypeError` before the host is called. Nested
  values follow `JSON.stringify` rules. For effects, return `Call::Pending` with a
  request string. Host resources never live inside the VM.
- `run` counts instructions and jobs, not wall time. On `Yielded`, run another
  slice. On `Waiting`, service `pending()` outside the interpreter and `resolve`
  by ID. One resolution cannot block another. Run until waiting again after each
  delivery for a microtask checkpoint. Resolving several IDs without running
  enqueues their jobs together. A wait without any pending host operation fails.
- Stop on `Complete` or `Failed`. The root promise decides the result, not
  unhandled rejections or draining every job. Pending requests include race
  losers and unobserved promises. A race does not cancel them. The host owns
  cancellation, recovery, idempotency and any coordination with durable storage.
- Snapshot even mid-expression. Keep the same source and bindings, external
  state and pending-operation mapping together. Never use an operation ID as a
  cross-run identifier. Save state **before** starting effects, especially after
  nondeterministic deliveries. A snapshot alone does not make external effects
  exactly once. Errors from `bind`, `snapshot` or `resolve` should stop the run.
- Snapshots contain private script data. Use trusted storage. A format tag,
  SHA-256 checksum over program identity and state, and reference checks catch
  mismatches and corruption. This isn't authentication or a parser for arbitrary
  attacker-supplied snapshots. Drain before an incompatible upgrade. Bump the
  format version for incompatible compiler, VM or serialization changes.

## Language

The bounded lexer pairs delimiters, including template substitutions. A Pratt
compiler emits stack instructions per function without retaining a recursive
syntax tree. This keeps syntax limits under our control on the small Wasm stack.
Calls, exception handlers, saved completions, await continuations and FIFO
promise jobs are data. Stable heap IDs preserve aliases, closure environments
and cycles. The standard library uses interpreted JS for callbacks, sorting,
promise composition and executors so these don't require native continuations.

Supported paths include:

- Top-level return/await, block `let`/`const`, function `var`, declarations,
  function expressions, arrows, async functions, recursion, closures, method
  calls and `this`, positional/default/rest parameters, nested array/object
  binding patterns, simple destructuring assignments, computed keys and spread.
- Templates, optional chains, `??`, logical assignments, arithmetic, comparisons,
  bitwise operators, updates, `typeof`, `in`, built-in `instanceof`, property
  access and deletion. `if`, `switch`, `while`, `do`, classic `for`, `for of`,
  `for in`, break, continue, throw and `try`/`catch`/`finally` across awaits.
- Dense arrays, common mutators, slices, join, map/filter/find, predicates,
  reductions, flatten and stable callback sort. Object keys/entries, assignment,
  grouping and construction. Map and Set, including iteration and object keys.
  String slicing, search, split, replace, padding and case conversion. JSON,
  Math, number conversions, Error types and numeric dates with UTC ISO output.
- `new Promise`, `resolve`, `reject`, `withResolvers`, `then`, `catch`,
  `finally`, `all`, `allSettled`, `any` and `race`. Native promises only.
- `regex-lite` patterns, up to 512 bytes with nesting limit 12 and compiled
  size limit 64 KiB. Literals and `RegExp`, `test`, `exec`, `match`, `search`,
  simple split and literal replacement. Flags `i`, `m`, `s`, `u` (UTF-8 is
  always on), `g` for string methods. ASCII character classes and case folding.
  No counted repetitions, special groups, backreferences, lookaround, stateful
  `lastIndex`, replacement callbacks or `$` substitutions.

Use the subset, not this compiler as a JavaScript syntax validator. There are
no modules, eval, Function constructor, classes, custom constructors, prototypes,
getters/setters, proxies, symbols, custom iterators/thenables, generators, labels,
typed arrays, BigInt, `arguments`, custom JSON hooks or locale services. Missing
names and unsupported calls throw; other missing properties read as `undefined`.
Don't depend on full JS coercion, early errors, ASI, exotic `this` binding,
function reflection, numeric formatting or exact Unicode edge cases. String
indices count UTF-16 units. Indexing can produce isolated surrogates. They survive
snapshots but cannot cross the JSON boundary or be converted to UTF-8 text.
Arrays have no holes; collection iterators produce arrays. Avoid mutating a
collection during iteration. Imported JSON object keys may be sorted. Dates
require a millisecond timestamp. Math.random and ambient time throw.

## Bounds and checks

- Source up to 128 KiB, 16,384 tokens, 64 delimiter levels, 48 nested compiler
  calls, 1,024 declarations per scope. Execution uses up to 128 active frames.
- 8 million work units, including native work charges. `replenish` resets fuel
  only when the host requests it. Expensive builtins can exhaust fuel in a
  single instruction. This is not a real-time deadline.
- Strings share immutable UTF-16 storage. Length and indexing take constant
  work. Conversion, copying and scanning cost linear work. The heap estimate
  counts two bytes per code unit per reference. Snapshots store strings as
  UTF-8 JSON text or, for ill-formed UTF-16, an array of code units.
- 16 MiB estimated machine allocation budget with periodic tracing and sweeping
  and a collection before snapshots. Conservative charges can fail earlier.
  This is not a process RSS bound: program, allocator, transient buffers, host
  data and serialized copies cost additional memory. 16 MiB snapshot payload,
  65,536 array elements, 2 MiB strings/JSON and 32 levels for JSON conversion.
- Snapshots of `return await wait()` and a loop with a counter and transient
  object measured 648 and 914 bytes with a single binding. The loop took 1,001
  bytes after 10,000 resolutions. IDs grow, not a log of historical results.
  Reachable state, including reactions on unresolved promises, still costs space.

Run `cargo test -p fleet-js -- --nocapture` to reproduce. With Node available,
set `FLEET_JS_COMPARE_NODE=1` to also compare the pure script examples with Node,
including supervisor races, partial failures, retries and Unicode indexing.
