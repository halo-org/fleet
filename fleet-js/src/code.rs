use crate::Value;

#[derive(Debug)]
pub struct Function {
    pub name: String,
    pub arrow: bool,
    pub asynchronous: bool,
    pub max_depth: usize,
    pub code: Vec<Op>,
}

#[derive(Clone, Debug)]
pub enum Op {
    Line(usize),
    Push(Value),
    Pop,
    Dup(usize), // 0 = top, 1 = next, etc
    Swap,
    Load(String),
    TypeOf(String), // typeof name, includes unbound
    Bindings(Vec<(String, Binding, Option<usize>)>),
    Init(String),  // pop value, initialize predeclared binding (var may reinitialize)
    Store(String), // assign to existing mutable binding, keep value
    Enter,
    Leave,
    CopyScope,      // for let in loops
    Closure(usize), // function index in program
    Argument(usize),
    Rest(usize),
    This,
    Array,
    Append, // array,value => array
    Extend, // array, iterable => array
    Object,
    Define,                   // obj,key,value => obj
    Merge,                    // obj, source => obj
    Get,                      // obj,key => value
    Set,                      // obj,key,value => value
    Delete,                   // obj,key => bool
    Update(String, i8, bool), // name, delta, prefix => value
    UpdateKey(i8, bool),      // obj,key => value
    ArrayRest(usize),         // iterable => remaining array
    ObjectRest(Vec<String>),  // obj => object excluding keys
    Iterable,                 // iterable => array
    Keys,                     // obj => array of enumerable keys
    Regex(String, String),
    Unary(String),
    Binary(String),
    Jump(usize),
    Branch(Test, usize), // pop value and jump on match
    Call,                // this, function, args array => value
    New,                 // function, args array => value
    Await,
    Return, // pop value
    Throw,  // pop value
    Try {
        catch: Option<usize>,
        finally: Option<usize>,
    }, // remember scope + stack depth; catch starts with error on stack
    ExitTry(usize), // normal completion of try/catch -> via finally to given IP
    EndFinally, // resume saved completion
    Break {
        target: usize,
        scopes: usize,
        handlers: usize,
    }, // break/continue: absolute scope depth (function=0), absolute handler depth incl any currently in finally
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Binding {
    Let,
    Const,
    Var,
    VarParameter, // initialize the body binding from the parameter of the same name
}

#[derive(Clone, Copy, Debug)]
pub enum Test {
    Truthy,
    Falsy,
    Undefined,
    Present,
}
