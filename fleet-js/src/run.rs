//! Instruction execution and abrupt completions.
use crate::{
    Call, Completion, Destination, Fault, Frame, Handler, Host, Id, Kind, Machine, Promise,
    Settlement, Value, Variable, VmResult,
    code::{Binding, Op, Test},
};
use std::collections::BTreeMap;

impl Frame {
    pub(super) const fn new(
        function: usize,
        scope: Id,
        this: Value,
        args: Vec<Value>,
        target: Destination,
    ) -> Self {
        Self {
            function,
            scope,
            this,
            args,
            target,
            ip: 0,
            line: 1,
            depth: 0,
            stack: Vec::new(),
            handlers: Vec::new(),
        }
    }
}

impl Machine<'_> {
    fn frame(&self) -> VmResult<&Frame> {
        self.state.frames.last().ok_or(Fault::Invalid)
    }

    fn current(&mut self) -> VmResult<&mut Frame> {
        self.state.frames.last_mut().ok_or(Fault::Invalid)
    }

    fn push(&mut self, value: Value) -> VmResult<()> {
        self.reserve(value.size())?;
        self.current()?.stack.push(value);
        Ok(())
    }

    fn pop(&mut self) -> VmResult<Value> {
        self.current()?.stack.pop().ok_or(Fault::Invalid)
    }

    fn top(&self) -> VmResult<Value> {
        self.frame()?.stack.last().cloned().ok_or(Fault::Invalid)
    }

    fn pop_key(&mut self) -> VmResult<String> {
        let v = self.pop()?;
        self.text(&v)
    }

    fn scope(&self, id: Id) -> VmResult<(Option<Id>, &BTreeMap<String, Variable>)> {
        if let Kind::Scope { parent, bindings } = &self.node(id)?.kind {
            Ok((*parent, bindings))
        } else {
            Err(Fault::Invalid)
        }
    }

    fn bindings(&mut self, id: Id) -> VmResult<&mut BTreeMap<String, Variable>> {
        if let Kind::Scope { bindings, .. } = &mut self.node_mut(id)?.kind {
            Ok(bindings)
        } else {
            Err(Fault::Invalid)
        }
    }

    fn leave(&mut self) -> VmResult<()> {
        let parent = self.scope(self.frame()?.scope)?.0.ok_or(Fault::Invalid)?;
        let frame = self.current()?;
        frame.scope = parent;
        frame.depth = frame.depth.checked_sub(1).ok_or(Fault::Invalid)?;
        Ok(())
    }

    fn find(&mut self, name: &str) -> VmResult<Option<Id>> {
        let mut scope = Some(self.frame()?.scope);
        while let Some(id) = scope {
            self.charge(1)?;
            let (parent, vars) = self.scope(id)?;
            if vars.contains_key(name) {
                return Ok(Some(id));
            }
            scope = parent;
        }
        Ok(None)
    }

    fn load(&mut self, name: &str, optional: bool) -> VmResult<Value> {
        if let Some(id) = self.find(name)? {
            return self
                .scope(id)?
                .1
                .get(name)
                .and_then(|v| v.value.clone())
                .ok_or_else(|| reference(name));
        }
        if let Some(value) = self.field(self.state.globals, name)? {
            return Ok(value);
        }
        self.global(name)
            .or_else(|| optional.then_some(Value::Undefined))
            .ok_or_else(|| reference(name))
    }

    fn store(&mut self, name: &str, value: Value, init: bool) -> VmResult<()> {
        let id = self.find(name)?.ok_or_else(|| reference(name))?;
        self.reserve(value.size())?;
        let var = self.bindings(id)?.get_mut(name).ok_or(Fault::Invalid)?;
        if !init && var.value.is_none() {
            return Err(reference(name));
        }
        if var.constant && var.value.is_some() {
            return Err(Fault::type_error("Assignment to constant"));
        }
        var.value = Some(value);
        Ok(())
    }

    fn closure(&mut self, function: usize) -> VmResult<Value> {
        let f = self.frame()?;
        self.alloc(Kind::Closure {
            function,
            scope: f.scope,
            this: f.this.clone(),
        })
    }

    pub(super) fn step(&mut self, host: &mut impl Host) -> VmResult<()> {
        let frame = self.frame()?;
        let op = self
            .program
            .functions
            .get(frame.function)
            .and_then(|f| f.code.get(frame.ip))
            .ok_or(Fault::Invalid)?
            .clone();
        self.current()?.ip += 1;
        let value = match op {
            Op::Line(n) => {
                self.current()?.line = n;
                return Ok(());
            }
            Op::Push(v) => v,
            Op::Pop => {
                self.pop()?;
                return Ok(());
            }
            Op::Dup(n) => self
                .frame()?
                .stack
                .iter()
                .rev()
                .nth(n)
                .cloned()
                .ok_or(Fault::Invalid)?,
            Op::Swap => {
                let a = self.pop()?;
                let b = self.pop()?;
                self.push(a)?;
                b
            }
            Op::Load(name) => self.load(&name, false)?,
            Op::TypeOf(name) => {
                let v = self.load(&name, true)?;
                Value::from(self.typeof_value(&v))
            }
            Op::Bindings(vars) => {
                let scope = self.frame()?.scope;
                self.charge(vars.len())?;
                for (name, kind, function) in vars {
                    self.reserve(name.len() + 128)?;
                    let value = if let Some(index) = function {
                        Some(self.closure(index)?)
                    } else if kind == Binding::VarParameter {
                        let parameter = self.load(&name, false)?;
                        self.reserve(parameter.size())?;
                        Some(parameter)
                    } else {
                        (kind == Binding::Var).then_some(Value::Undefined)
                    };
                    self.bindings(scope)?.insert(
                        name,
                        Variable {
                            value,
                            constant: kind == Binding::Const,
                        },
                    );
                }
                return Ok(());
            }
            Op::Init(n) => {
                let v = self.pop()?;
                return self.store(&n, v, true);
            }
            Op::Store(n) => return self.store(&n, self.top()?, false),
            Op::Enter | Op::CopyScope => {
                let scope = self.frame()?.scope;
                let (parent, bindings) = if matches!(op, Op::Enter) {
                    self.current()?.depth += 1;
                    (Some(scope), BTreeMap::new())
                } else {
                    let (parent, vars) = self.scope(scope)?;
                    let vars = vars.clone();
                    self.charge(vars.len())?;
                    self.reserve(vars.len() * 128)?;
                    (parent, vars)
                };
                let id = self.alloc(Kind::Scope { parent, bindings })?.id()?;
                self.current()?.scope = id;
                return Ok(());
            }
            Op::Leave => return self.leave(),
            Op::Closure(i) => self.closure(i)?,
            Op::Argument(i) => self.frame()?.args.get(i).cloned().unwrap_or_default(),
            Op::Rest(i) => self.array(self.frame()?.args.get(i..).unwrap_or_default().to_vec())?,
            Op::This => self.frame()?.this.clone(),
            Op::Array => self.array(vec![])?,
            Op::Object => self.alloc(Kind::Object)?,
            Op::Append | Op::Extend => {
                let v = self.pop()?;
                let array = self.top()?;
                let items = if matches!(op, Op::Extend) {
                    self.items(&v)?
                } else {
                    vec![v]
                };
                self.append(array.id()?, items)?;
                return Ok(());
            }
            Op::Define | Op::Set => {
                let value = self.pop()?;
                let key = self.pop_key()?;
                let obj = self.pop()?;
                self.set(&obj, &key, value.clone())?;
                if matches!(op, Op::Set) { value } else { obj }
            }
            Op::Merge => {
                let src = self.pop()?;
                let obj = self.top()?;
                if !src.nullish() {
                    self.copy(&obj, &src, &[])?;
                }
                return Ok(());
            }
            Op::Get => {
                let key = self.pop_key()?;
                let obj = self.pop()?;
                self.get(&obj, &key)?
            }
            Op::Delete => {
                let key = self.pop_key()?;
                let obj = self.pop()?;
                self.delete(&obj, &key)?;
                Value::Bool(true)
            }
            Op::Update(n, delta, prefix) => {
                let v = self.load(&n, false)?;
                let old = self.number(&v)?;
                let new = old + f64::from(delta);
                self.store(&n, Value::Number(new), false)?;
                Value::Number(if prefix { new } else { old })
            }
            Op::UpdateKey(delta, prefix) => {
                let key = self.pop_key()?;
                let obj = self.pop()?;
                let v = self.get(&obj, &key)?;
                let old = self.number(&v)?;
                let new = old + f64::from(delta);
                self.set(&obj, &key, Value::Number(new))?;
                Value::Number(if prefix { new } else { old })
            }
            Op::ArrayRest(i) => {
                let v = self.pop()?;
                let mut items = self.items(&v)?;
                let rest = items.split_off(i.min(items.len()));
                self.array(rest)?
            }
            Op::ObjectRest(except) => {
                let v = self.pop()?;
                let obj = self.alloc(Kind::Object)?;
                self.copy(&obj, &v, &except)?;
                obj
            }
            Op::Iterable => {
                let v = self.pop()?;
                if matches!(self.kind(&v), Some(Kind::Array(_))) {
                    v
                } else {
                    let items = self.items(&v)?;
                    self.array(items)?
                }
            }
            Op::Keys => {
                let v = self.pop()?;
                let keys = self.keys(&v)?.into_iter().map(Value::from).collect();
                self.array(keys)?
            }
            Op::Regex(pattern, flags) => self.regex(pattern, flags)?,
            Op::Unary(op) => {
                let v = self.pop()?;
                self.unary(&op, v)?
            }
            Op::Binary(op) => {
                let b = self.pop()?;
                let a = self.pop()?;
                self.binary(&op, &a, &b)?
            }
            Op::Jump(ip) => {
                self.current()?.ip = ip;
                return Ok(());
            }
            Op::Branch(test, ip) => {
                let v = self.pop()?;
                if match test {
                    Test::Truthy => v.truthy(),
                    Test::Falsy => !v.truthy(),
                    Test::Undefined => v == Value::Undefined,
                    Test::Present => !v.nullish(),
                } {
                    self.current()?.ip = ip;
                }
                return Ok(());
            }
            Op::Call | Op::New => {
                let args = self.pop()?;
                let args = self.items(&args)?;
                let fun = self.pop()?;
                let construct = matches!(op, Op::New);
                let this = if construct {
                    Value::Undefined
                } else {
                    self.pop()?
                };
                return self.invoke(fun, this, args, construct, Destination::Caller, host);
            }
            Op::Await => {
                let value = self.pop()?;
                return self.suspend(value);
            }
            Op::Return => {
                let value = self.pop()?;
                return self.unwind(Completion::Return(value));
            }
            Op::Throw => return Err(Fault::Throw(self.pop()?)),
            Op::Try { catch, finally } => {
                let f = self.current()?;
                f.handlers.push(Handler {
                    catch,
                    finally,
                    scope: f.scope,
                    depth: f.depth,
                    height: f.stack.len(),
                    saved: None,
                });
                return Ok(());
            }
            Op::Break {
                target,
                scopes,
                handlers,
            } => {
                return self.unwind(Completion::Jump {
                    ip: target,
                    depth: scopes,
                    handlers,
                });
            }
            Op::ExitTry(ip) => {
                let f = self.frame()?;
                let h = f.handlers.last().ok_or(Fault::Invalid)?;
                return self.unwind(Completion::Jump {
                    ip,
                    depth: h.depth,
                    handlers: f.handlers.len() - 1,
                });
            }
            Op::EndFinally => {
                let saved = self
                    .current()?
                    .handlers
                    .pop()
                    .and_then(|h| h.saved)
                    .ok_or(Fault::Invalid)?;
                return self.unwind(saved);
            }
        };
        self.push(value)
    }

    pub(super) fn unwind(&mut self, completion: Completion) -> VmResult<()> {
        loop {
            self.charge(1)?;
            if let Completion::Jump {
                ip,
                depth,
                handlers,
            } = completion
                && self.frame()?.handlers.len() == handlers
            {
                while self.frame()?.depth > depth {
                    self.leave()?;
                }
                self.current()?.ip = ip;
                return Ok(());
            }
            if let Some(mut h) = self.current()?.handlers.pop() {
                let f = self.current()?;
                f.scope = h.scope;
                f.depth = h.depth;
                f.stack.truncate(h.height);
                if let Completion::Throw(value) = &completion
                    && let Some(ip) = h.catch.take()
                {
                    f.ip = ip;
                    f.handlers.push(h);
                    return self.push(value.clone());
                }
                if let Some(ip) = h.finally.take() {
                    h.catch = None;
                    h.saved = Some(completion);
                    f.ip = ip;
                    f.handlers.push(h);
                    return Ok(());
                }
                continue;
            }
            let f = self.state.frames.pop().ok_or(Fault::Invalid)?;
            let result = match completion {
                Completion::Return(v) => Ok(v),
                Completion::Throw(_) if matches!(f.target, Destination::Caller) => continue,
                Completion::Throw(v) => Err(v),
                Completion::Jump { .. } => return Err(Fault::Invalid),
            };
            return self.deliver(f.target, result);
        }
    }

    fn deliver(&mut self, target: Destination, result: Settlement) -> VmResult<()> {
        match target {
            Destination::Caller => self.push(result.map_err(Fault::Throw)?),
            Destination::Resolve(id) => self.resolve_promise(id, result),
            Destination::AsyncHandler { promise, out } => {
                self.resolve_promise(promise, result)?;
                self.resolve_promise(out, Ok(Value::Ref(promise)))
            }
        }
    }

    pub(super) fn invoke(
        &mut self,
        mut fun: Value,
        mut this: Value,
        mut args: Vec<Value>,
        construct: bool,
        target: Destination,
        host: &mut impl Host,
    ) -> VmResult<()> {
        while let Value::Native(n) = &fun
            && matches!(n.as_str(), "Function.call" | "Function.apply")
        {
            self.charge(args.len() + 1)?;
            let next = args.first().cloned().unwrap_or_default();
            if n == "Function.apply" {
                args = match args.get(1) {
                    Some(v) if !v.nullish() => self.items(v)?,
                    _ => Vec::new(),
                };
            } else if !args.is_empty() {
                args.remove(0);
            }
            fun = this;
            this = next;
        }
        if let Value::Native(n) = &fun {
            if construct
                && !matches!(
                    n.as_str(),
                    "Array"
                        | "Promise"
                        | "Error"
                        | "TypeError"
                        | "RangeError"
                        | "SyntaxError"
                        | "ReferenceError"
                        | "Map"
                        | "Set"
                        | "RegExp"
                        | "Date"
                        | "Object"
                )
            {
                return Err(Fault::type_error("unsupported constructor"));
            }
            if !construct && matches!(n.as_str(), "Promise" | "Map" | "Set") {
                return Err(Fault::type_error("constructor requires new"));
            }
            if let Some(index) = self.program.methods.get(&n.replace('.', "_")) {
                return self.enter_function(*index, None, this, args, target);
            }
            let v = self.builtin(n, &this, &args, construct)?;
            return self.deliver(target, Ok(v));
        }
        if construct {
            return Err(Fault::type_error("user constructors are not supported"));
        }
        let value = match self.kind(&fun) {
            Some(Kind::Closure {
                function,
                scope,
                this: captured,
            }) => {
                let f = self
                    .program
                    .functions
                    .get(*function)
                    .ok_or(Fault::Invalid)?;
                let receiver = if f.arrow { captured.clone() } else { this };
                return self.enter_function(*function, Some((*scope, fun)), receiver, args, target);
            }
            Some(Kind::Resolver { promise, reject }) => {
                let v = args.into_iter().next().unwrap_or_default();
                self.resolve_promise(*promise, if *reject { Err(v) } else { Ok(v) })?;
                Value::Undefined
            }
            Some(Kind::Host(name)) => {
                let name = name.clone();
                let args = args
                    .iter()
                    .map(|v| {
                        if self.callable(v) {
                            return Err(Fault::type_error("Cannot pass a function to the host"));
                        }
                        let text = self.json(v)?;
                        self.reserve(text.as_ref().map_or(0, String::len))?;
                        Ok(text)
                    })
                    .collect::<VmResult<_>>()?;
                match host.call(&name, args) {
                    Call::Return(Some(text)) => self.parse(&text)?,
                    Call::Return(None) => Value::Undefined,
                    Call::Throw(message) => return Err(Fault::type_error(message)),
                    Call::Reject(message) => {
                        let e = self.error("Error", &message)?;
                        self.settled(Err(e))?
                    }
                    Call::Pending(input) => {
                        self.reserve(name.len() + input.len() + 128)?;
                        let p = self.alloc(Kind::Promise(Promise::default()))?;
                        let id = self.state.serial;
                        self.state.serial = id.checked_add(1).ok_or(Fault::Invalid)?;
                        self.state.pending.insert(
                            id,
                            crate::Operation {
                                id,
                                name,
                                input,
                                promise: p.id()?,
                            },
                        );
                        p
                    }
                }
            }
            _ => return Err(Fault::type_error("not a function")),
        };
        self.deliver(target, Ok(value))
    }

    fn enter_function(
        &mut self,
        function: usize,
        closure: Option<(Id, Value)>,
        this: Value,
        args: Vec<Value>,
        mut target: Destination,
    ) -> VmResult<()> {
        if self.state.frames.len() >= 128 {
            return Err(Fault::range("Maximum call stack size exceeded"));
        }
        let f = self.program.functions.get(function).ok_or(Fault::Invalid)?;
        self.reserve(Value::storage(&args).saturating_add(256))?;
        let mut bindings = BTreeMap::new();
        let parent = closure.map(|(scope, value)| {
            if !f.name.is_empty() {
                bindings.insert(
                    f.name.clone(),
                    Variable {
                        value: Some(value),
                        constant: true,
                    },
                );
            }
            scope
        });
        let scope = self.alloc(Kind::Scope { parent, bindings })?.id()?;
        if f.asynchronous {
            let promise = self.alloc(Kind::Promise(Promise::default()))?;
            let id = promise.id()?;
            target = match target {
                Destination::Caller => {
                    self.push(promise)?;
                    Destination::Resolve(id)
                }
                Destination::Resolve(out) => Destination::AsyncHandler { promise: id, out },
                Destination::AsyncHandler { .. } => return Err(Fault::Invalid),
            };
        }
        self.state
            .frames
            .push(Frame::new(function, scope, this, args, target));
        Ok(())
    }
}

fn reference(name: &str) -> Fault {
    Fault::Exception("ReferenceError", format!("{name} is not defined"))
}
