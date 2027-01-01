//! A bounded interpreter for a subset of strict JavaScript.
//!
//! Compile once with [`Program::compile`]. Drive a [`Machine`] in slices, handling
//! its [`Operation`]s outside the interpreter. Only deliver results whose order
//! you can reproduce or checkpoint before starting dependent effects.
#![expect(
    clippy::arithmetic_side_effects,
    reason = "bounded program and heap indices and JavaScript arithmetic"
)]
#![expect(
    clippy::indexing_slicing,
    clippy::string_slice,
    reason = "compiler offsets, regex matches and ASCII prefixes lie on validated boundaries"
)]
#![expect(
    clippy::too_many_lines,
    reason = "keep instruction and builtin dispatch tables together"
)]
#![expect(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    reason = "JavaScript numbers and integer coercions"
)]
#![expect(clippy::float_cmp, reason = "JavaScript uses exact equality")]

mod builtins;
mod code;
mod compile;
mod data;
mod lex;
mod promise;
mod run;
mod snapshot;

use code::Function;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::{
    collections::{BTreeMap, VecDeque},
    rc::Rc,
};

const MEMORY: usize = 16 << 20;
const FUEL: usize = 8_000_000;
const MAX_ITEMS: usize = 65_536;
const MAX_STRING: usize = 2 << 20;
const LIBRARY: &str = include_str!("library.js");

/// Immutable bytecode, shared between runs of the same source.
pub struct Program {
    functions: Vec<Function>,
    main: usize,
    methods: BTreeMap<String, usize>,
    digest: [u8; 32],
}

impl Program {
    /// Compiles the body of a strict async function.
    ///
    /// # Errors
    /// Returns a diagnostic on invalid or unsupported syntax or compiler limits.
    pub fn compile(source: &str) -> Result<Self, String> {
        let mut functions = Vec::new();
        let library = compile::compile(LIBRARY, &mut functions)?;
        let mut methods = BTreeMap::new();
        if let Some(code::Op::Bindings(bindings)) = functions[library].code.first() {
            for (name, _, id) in bindings {
                if let Some(id) = id {
                    methods.insert(name.clone(), *id);
                }
            }
        }
        let main =
            compile::compile(source, &mut functions).map_err(|e| format!("SyntaxError: {e}"))?;
        let digest = Sha256::new()
            .chain_update(LIBRARY)
            .chain_update(source)
            .finalize()
            .into();
        Ok(Self {
            functions,
            main,
            methods,
            digest,
        })
    }
}

/// The result of a synchronous host binding. No future enters the machine.
pub enum Call {
    /// A JSON result, or JavaScript `undefined`.
    Return(Option<String>),
    /// Throw a `TypeError` at the call site.
    Throw(String),
    /// Return a promise rejected with an `Error`.
    Reject(String),
    /// Return a pending promise and retain this opaque request for the host.
    Pending(String),
}

/// Synchronous bindings. Keep these deterministic, bounded and free of external effects.
pub trait Host {
    /// Arguments are JSON texts, with `None` for `undefined`.
    /// A callable argument throws a `TypeError` before the host is called.
    fn call(&mut self, name: &str, arguments: Vec<Option<String>>) -> Call;
}

impl Host for () {
    fn call(&mut self, name: &str, _: Vec<Option<String>>) -> Call {
        Call::Throw(format!("unknown binding: {name}"))
    }
}

/// A request not yet resolved, including requests the script did not await.
#[derive(Serialize, Deserialize, Debug)]
#[expect(
    clippy::partial_pub_fields,
    reason = "the promise ID is private to this heap"
)]
pub struct Operation {
    /// Monotonically increasing within a run.
    pub id: u64,
    /// The binding name.
    pub name: String,
    /// The opaque payload returned by the binding.
    pub input: String,
    promise: Id,
}

/// Why execution stopped.
#[derive(Debug, PartialEq, Eq)]
pub enum Status {
    /// The slice ended with more work ready.
    Yielded,
    /// No job can progress without an external resolution.
    Waiting,
    /// JSON text or no result for e.g. `undefined`.
    Complete(Option<String>),
    /// Uncaught exception, deadlock, or resource limit.
    Failed(String),
}

/// All mutable state of one execution. Independent of an async runtime or storage engine.
pub struct Machine<'a> {
    program: &'a Program,
    state: State,
}

#[derive(Serialize, Deserialize)]
struct State {
    heap: BTreeMap<Id, Node>,
    next: Id,
    root: Id,
    globals: Id,
    frames: Vec<Frame>,
    jobs: VecDeque<Job>,
    pending: BTreeMap<u64, Operation>,
    serial: u64,
    fuel: usize,
    #[serde(skip)]
    bytes: usize,
    #[serde(skip)]
    collect_at: usize,
}

type Id = u64;
type Settlement = Result<Value, Value>;
type VmResult<T> = Result<T, Fault>;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Default)]
enum Value {
    #[default]
    Undefined,
    Null,
    Bool(bool),
    Number(#[serde(with = "bits")] f64),
    String(#[serde(with = "snapshot::string")] Rc<[u16]>),
    Ref(Id),
    Native(String),
    Invalid,
}

mod bits {
    use serde::{Deserialize as _, Deserializer, Serializer};
    #[cfg_attr(
        target_pointer_width = "64",
        expect(clippy::trivially_copy_pass_by_ref, reason = "serde field adapter")
    )]
    pub fn serialize<S: Serializer>(n: &f64, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_u64(n.to_bits())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<f64, D::Error> {
        u64::deserialize(d).map(f64::from_bits)
    }
}

#[derive(Serialize, Deserialize, Default)]
struct Node {
    kind: Kind,
    fields: Vec<(String, Value)>,
}

#[derive(Serialize, Deserialize, Default)]
enum Kind {
    #[default]
    Object,
    Array(Vec<Value>),
    Map(Vec<(Value, Value)>),
    Set(Vec<Value>),
    Error,
    Date(i64),
    Regex(String, String),
    Scope {
        parent: Option<Id>,
        bindings: BTreeMap<String, Variable>,
    },
    Closure {
        function: usize,
        scope: Id,
        this: Value,
    },
    Host(String),
    Resolver {
        promise: Id,
        reject: bool,
    },
    Promise(Promise),
}

#[derive(Serialize, Deserialize, Clone)]
struct Variable {
    value: Option<Value>,
    constant: bool,
}

#[derive(Serialize, Deserialize)]
struct Frame {
    function: usize,
    ip: usize,
    line: usize,
    scope: Id,
    depth: usize,
    this: Value,
    args: Vec<Value>,
    stack: Vec<Value>,
    handlers: Vec<Handler>,
    target: Destination,
}

#[derive(Serialize, Deserialize, Clone, Copy)]
enum Destination {
    Caller,
    Resolve(Id),
    AsyncHandler { promise: Id, out: Id },
}

#[derive(Serialize, Deserialize)]
struct Handler {
    scope: Id,
    depth: usize,
    height: usize,
    catch: Option<usize>,
    finally: Option<usize>,
    saved: Option<Completion>,
}

#[derive(Serialize, Deserialize)]
enum Completion {
    Return(Value),
    Throw(Value),
    Jump {
        ip: usize,
        depth: usize,
        handlers: usize,
    },
}

#[derive(Serialize, Deserialize, Default)]
struct Promise {
    locked: bool,
    result: Option<Settlement>,
    listeners: Vec<Reaction>,
}

#[derive(Serialize, Deserialize)]
enum Reaction {
    Await(Box<Frame>),
    Then { ok: Value, err: Value, out: Id },
    Forward(Id),
}

#[derive(Serialize, Deserialize)]
enum Job {
    React(Reaction, Settlement),
    Adopt(Id, Id),
}

enum Fault {
    Throw(Value),
    Exception(&'static str, String),
    Memory,
    Fuel,
    Invalid,
}

impl Fault {
    fn type_error(s: impl Into<String>) -> Self {
        Self::Exception("TypeError", s.into())
    }

    fn range(s: impl Into<String>) -> Self {
        Self::Exception("RangeError", s.into())
    }

    fn message(&self) -> String {
        match self {
            Self::Memory => "Uncaught InternalError: out of memory".into(),
            Self::Fuel => "The script computed for too long.".into(),
            Self::Invalid => "Invalid machine state.".into(),
            Self::Exception(name, text) => format!("Uncaught {name}: {text}"),
            Self::Throw(_) => "Uncaught exception".into(),
        }
    }
}

impl<'a> Machine<'a> {
    /// Starts a fresh, isolated execution. No code runs until the first slice.
    #[must_use]
    pub fn new(program: &'a Program) -> Self {
        let mut vm = Self {
            program,
            state: State {
                heap: BTreeMap::new(),
                next: 1,
                root: 0,
                globals: 0,
                frames: Vec::new(),
                jobs: VecDeque::new(),
                pending: BTreeMap::new(),
                serial: 0,
                fuel: FUEL,
                bytes: 0,
                collect_at: 1 << 20,
            },
        };
        vm.state.root = vm.insert(Kind::Promise(Promise::default()));
        vm.state.globals = vm.insert(Kind::Object);
        let scope = vm.insert(Kind::Scope {
            parent: None,
            bindings: BTreeMap::new(),
        });
        vm.state.frames.push(Frame::new(
            program.main,
            scope,
            Value::Undefined,
            vec![],
            Destination::Resolve(vm.state.root),
        ));
        vm
    }
    /// Installs a host function under a global path, creating intermediate objects.
    /// Install a callable namespace before its children.
    ///
    /// # Errors
    /// Rejects empty paths, duplicate names and allocation failures.
    pub fn bind(&mut self, path: &[&str], name: &str) -> Result<(), String> {
        self.install(path, name).map_err(|e| e.message())
    }

    fn install(&mut self, path: &[&str], name: &str) -> VmResult<()> {
        let (last, parents) = path
            .split_last()
            .ok_or_else(|| Fault::type_error("empty path"))?;
        let mut obj = self.state.globals;
        for key in parents {
            if let Some(value) = self.field(obj, key)? {
                obj = value.id()?;
            } else {
                let child = self.alloc(Kind::Object)?;
                self.set(&Value::Ref(obj), key, child.clone())?;
                obj = child.id()?;
            }
        }
        if self.field(obj, last)?.is_some() {
            return Err(Fault::type_error("duplicate binding"));
        }
        self.reserve(name.len())?;
        let value = self.alloc(Kind::Host(name.into()))?;
        self.set(&Value::Ref(obj), last, value)
    }
    /// Outstanding operations in creation order. Resolve them in any order.
    pub fn pending(&self) -> impl Iterator<Item = &Operation> {
        self.state.pending.values()
    }
    /// Replenishes computation fuel, for example after an externally timed wait.
    pub const fn replenish(&mut self) {
        self.state.fuel = FUEL;
    }
    /// Settles one host promise with JSON, `undefined` or an error message. Does not run jobs.
    ///
    /// # Errors
    /// Unknown IDs, malformed input or resource exhaustion. Discard the machine on error.
    pub fn resolve(&mut self, id: u64, result: Result<Option<&str>, &str>) -> Result<(), String> {
        let promise = self
            .state
            .pending
            .remove(&id)
            .ok_or("unknown operation")?
            .promise;
        let mut settle = || -> VmResult<()> {
            let value = match result {
                Ok(Some(text)) => Ok(self.parse(text)?),
                Ok(None) => Ok(Value::Undefined),
                Err(message) => Err(self.error("Error", message)?),
            };
            self.resolve_promise(promise, value)
        };
        settle().map_err(|e| e.message())
    }
    /// Runs at most `steps` instructions or jobs. A builtin also consumes work fuel.
    /// Stop driving the machine after `Complete` or `Failed`.
    pub fn run(&mut self, steps: usize, host: &mut impl Host) -> Status {
        match self.drive(steps, host) {
            Ok(status) => status,
            Err(e) => Status::Failed(e.message()),
        }
    }

    fn drive(&mut self, steps: usize, host: &mut impl Host) -> VmResult<Status> {
        for _ in 0..steps {
            if self.state.bytes >= self.state.collect_at {
                self.collect()?;
            }
            self.charge(1)?;
            if !self.state.frames.is_empty() {
                if let Err(error) = self.step(host) {
                    let thrown = self.exception(error)?;
                    self.unwind(Completion::Throw(thrown))?;
                }
            } else if let Some(result) = self.promise(self.state.root)?.result.clone() {
                return Ok(match result {
                    Ok(v) => match self.json(&v) {
                        Ok(text) => Status::Complete(text),
                        Err(e) => Status::Failed(format!(
                            "The returned value cannot be converted to JSON: {}",
                            e.message()
                        )),
                    },
                    Err(v) => Status::Failed(format!("Uncaught {}", self.describe(&v)?)),
                });
            } else if let Some(job) = self.state.jobs.pop_front() {
                self.job(job, host)?;
            } else if self.state.pending.is_empty() {
                return Ok(Status::Failed(
                    "The script waited for a promise that never settles.".into(),
                ));
            } else {
                return Ok(Status::Waiting);
            }
        }
        Ok(Status::Yielded)
    }

    fn charge(&mut self, n: usize) -> VmResult<()> {
        self.state.fuel = self.state.fuel.checked_sub(n).ok_or(Fault::Fuel)?;
        Ok(())
    }

    const fn reserve(&mut self, n: usize) -> VmResult<()> {
        self.state.bytes = self.state.bytes.saturating_add(n);
        if self.state.bytes > MEMORY {
            return Err(Fault::Memory);
        }
        Ok(())
    }

    fn insert(&mut self, kind: Kind) -> Id {
        let id = self.state.next;
        self.state.next += 1;
        self.state.heap.insert(
            id,
            Node {
                kind,
                ..Node::default()
            },
        );
        id
    }

    fn alloc(&mut self, kind: Kind) -> VmResult<Value> {
        self.reserve(256)?;
        Ok(Value::Ref(self.insert(kind)))
    }

    fn node(&self, id: Id) -> VmResult<&Node> {
        self.state.heap.get(&id).ok_or(Fault::Invalid)
    }

    fn node_mut(&mut self, id: Id) -> VmResult<&mut Node> {
        self.state.heap.get_mut(&id).ok_or(Fault::Invalid)
    }

    fn kind(&self, v: &Value) -> Option<&Kind> {
        if let Value::Ref(id) = v {
            self.state.heap.get(id).map(|n| &n.kind)
        } else {
            None
        }
    }
}
