//! The same reachability walk collects live state and checks restored references.
use crate::{
    Completion, Destination, FUEL, Fault, Frame, Id, Job, Kind, MAX_ITEMS, MEMORY, Machine, Node,
    Program, Reaction, Settlement, State, Value, VmResult,
};
use sha2::{Digest as _, Sha256};
use std::{collections::BTreeSet, io};

const VERSION: &[u8] = b"FJS\x03";

/// Keep ordinary strings compact without losing isolated UTF-16 surrogates.
pub mod string {
    use serde::{Deserialize as _, Deserializer, Serialize as _, Serializer, de};
    use std::rc::Rc;

    pub fn serialize<S: Serializer>(units: &[u16], s: S) -> Result<S::Ok, S::Error> {
        match String::from_utf16(units) {
            Ok(text) => s.serialize_str(&text),
            Err(_) => units.serialize(s),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Rc<[u16]>, D::Error> {
        d.deserialize_any(Text)
    }

    struct Text;

    impl<'de> de::Visitor<'de> for Text {
        type Value = Rc<[u16]>;

        fn expecting(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            f.write_str("a string or UTF-16 code units")
        }

        fn visit_str<E>(self, s: &str) -> Result<Self::Value, E> {
            Ok(s.encode_utf16().collect())
        }

        fn visit_seq<A: de::SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
            Self::Value::deserialize(de::value::SeqAccessDeserializer::new(seq))
        }
    }
}

struct Buffer(Vec<u8>);
impl io::Write for Buffer {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if self.0.len() + data.len() > MEMORY {
            return Err(io::Error::other("snapshot too large"));
        }
        self.0.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<'a> Machine<'a> {
    /// Collects unreachable nodes and serializes mutable state, not bytecode or host data.
    ///
    /// # Errors
    /// Returns a diagnostic if the live state exceeds the snapshot limit.
    pub fn snapshot(&mut self) -> Result<Vec<u8>, String> {
        self.collect().map_err(|e| e.message())?;
        let mut buffer = Buffer(VERSION.to_vec());
        serde_json::to_writer(&mut buffer, &self.state).map_err(|e| e.to_string())?;
        let checksum = self.program.checksum(&buffer.0);
        buffer.0.extend_from_slice(&checksum);
        Ok(buffer.0)
    }
    /// Resumes a snapshot made with the same program and interpreter format.
    /// Use trusted storage. The checksum detects mistakes, not malicious edits.
    ///
    /// # Errors
    /// Rejects incompatible versions, program mismatches, corruption and invalid references.
    pub fn restore(program: &'a Program, bytes: &[u8]) -> Result<Self, String> {
        if !bytes.starts_with(VERSION)
            || bytes.len() < VERSION.len() + 32
            || bytes.len() > MEMORY + 32
        {
            return Err("invalid snapshot version or size".into());
        }
        let (payload, digest) = bytes.split_at(bytes.len() - 32);
        if program.checksum(payload) != digest {
            return Err("snapshot checksum or program mismatch".into());
        }
        let state: State =
            serde_json::from_slice(&payload[VERSION.len()..]).map_err(|e| e.to_string())?;
        let count = state.heap.len();
        let mut vm = Self { program, state };
        vm.collect().map_err(|e| e.message())?;
        if vm.state.heap.len() != count {
            return Err("unreachable snapshot data".into());
        }
        Ok(vm)
    }

    pub(super) fn collect(&mut self) -> VmResult<()> {
        let s = &self.state;
        if s.fuel > FUEL
            || s.next > (u64::MAX >> 1)
            || s.frames.len() > 128
            || !matches!(self.node(s.globals)?.kind, Kind::Object)
        {
            return Err(Fault::Invalid);
        }
        let mut trace = Trace {
            vm: self,
            work: vec![s.globals, s.root],
            bytes: 0,
        };
        self.promise(s.root)?;
        for (id, op) in &s.pending {
            if *id != op.id || *id >= s.serial || self.promise(op.promise)?.locked {
                return Err(Fault::Invalid);
            }
            trace.work.push(op.promise);
            trace.bytes += op.name.len() + op.input.len() + 128;
        }
        for frame in &s.frames {
            trace.frame(frame)?;
        }
        for job in &s.jobs {
            trace.bytes += 128;
            match job {
                Job::Adopt(from, to) => {
                    trace.promise(*from)?;
                    trace.promise(*to)?;
                }
                Job::React(reaction, result) => {
                    trace.reaction(reaction)?;
                    trace.result(result);
                }
            }
        }
        let mut marked = BTreeSet::new();
        while let Some(id) = trace.work.pop() {
            if id >= s.next || id == 0 {
                return Err(Fault::Invalid);
            }
            if marked.insert(id) {
                trace.node(id, self.node(id)?)?;
            }
        }
        let bytes = trace.bytes;
        if bytes > MEMORY - 512 * 1024 {
            return Err(Fault::Memory);
        }
        self.state.heap.retain(|id, _| marked.contains(id));
        self.state.bytes = bytes;
        self.state.collect_at = (bytes * 2).clamp(1 << 20, MEMORY - 256 * 1024);
        Ok(())
    }
}

impl Program {
    fn checksum(&self, payload: &[u8]) -> [u8; 32] {
        Sha256::new()
            .chain_update(self.digest)
            .chain_update(payload)
            .finalize()
            .into()
    }
}

struct Trace<'a> {
    vm: &'a Machine<'a>,
    work: Vec<Id>,
    bytes: usize,
}

impl Trace<'_> {
    fn value(&mut self, value: &Value) {
        self.bytes = self.bytes.saturating_add(value.size()).min(MEMORY);
        if let Value::Ref(id) = value {
            self.work.push(*id);
        }
    }

    fn result(&mut self, result: &Settlement) {
        match result {
            Ok(v) | Err(v) => self.value(v),
        }
    }

    fn scope(&mut self, id: Id) -> VmResult<()> {
        if !matches!(self.vm.node(id)?.kind, Kind::Scope { .. }) {
            return Err(Fault::Invalid);
        }
        self.work.push(id);
        Ok(())
    }

    fn promise(&mut self, id: Id) -> VmResult<()> {
        self.vm.promise(id)?;
        self.work.push(id);
        Ok(())
    }

    fn frame(&mut self, f: &Frame) -> VmResult<()> {
        let function = self
            .vm
            .program
            .functions
            .get(f.function)
            .ok_or(Fault::Invalid)?;
        let len = function.code.len();
        if f.ip >= len || f.depth > function.max_depth || f.args.len() > MAX_ITEMS {
            return Err(Fault::Invalid);
        }
        self.bytes += 256;
        self.scope(f.scope)?;
        self.value(&f.this);
        for v in f.args.iter().chain(&f.stack) {
            self.value(v);
        }
        match f.target {
            Destination::Caller => (),
            Destination::Resolve(id) => self.promise(id)?,
            Destination::AsyncHandler { promise, out } => {
                self.promise(promise)?;
                self.promise(out)?;
            }
        }
        for h in &f.handlers {
            self.bytes += 128;
            self.scope(h.scope)?;
            if h.catch.into_iter().chain(h.finally).any(|ip| ip >= len) || h.height > f.stack.len()
            {
                return Err(Fault::Invalid);
            }
            match &h.saved {
                Some(Completion::Throw(v) | Completion::Return(v)) => self.value(v),
                Some(Completion::Jump { ip, .. }) if *ip >= len => return Err(Fault::Invalid),
                _ => (),
            }
        }
        Ok(())
    }

    fn reaction(&mut self, r: &Reaction) -> VmResult<()> {
        self.bytes += 128;
        match r {
            Reaction::Await(f) => self.frame(f),
            Reaction::Then { ok, err, out } => {
                self.value(ok);
                self.value(err);
                self.promise(*out)
            }
            Reaction::Forward(id) => self.promise(*id),
        }
    }

    fn node(&mut self, id: Id, node: &Node) -> VmResult<()> {
        self.bytes += 256;
        for (k, v) in &node.fields {
            self.bytes += 64 + k.len();
            self.value(v);
        }
        match &node.kind {
            Kind::Array(a) | Kind::Set(a) => {
                if a.len() > MAX_ITEMS {
                    return Err(Fault::Invalid);
                }
                for v in a {
                    self.value(v);
                }
            }
            Kind::Map(m) => {
                for (k, v) in m {
                    self.value(k);
                    self.value(v);
                }
            }
            Kind::Scope { parent, bindings } => {
                if let Some(parent) = parent {
                    if *parent >= id {
                        return Err(Fault::Invalid);
                    }
                    self.scope(*parent)?;
                }
                for (name, var) in bindings {
                    self.bytes += 128 + name.len();
                    if let Some(v) = &var.value {
                        self.value(v);
                    }
                }
            }
            Kind::Closure {
                function,
                scope,
                this,
            } => {
                if *function >= self.vm.program.functions.len() {
                    return Err(Fault::Invalid);
                }
                self.scope(*scope)?;
                self.value(this);
            }
            Kind::Resolver { promise, .. } => self.promise(*promise)?,
            Kind::Promise(p) => {
                if let Some(result) = &p.result {
                    if !p.locked || !p.listeners.is_empty() {
                        return Err(Fault::Invalid);
                    }
                    self.result(result);
                }
                for r in &p.listeners {
                    self.reaction(r)?;
                }
            }
            Kind::Host(n) => self.bytes += n.len(),
            Kind::Regex(pattern, flags) => self.bytes += pattern.len() + flags.len(),
            Kind::Object | Kind::Date(_) | Kind::Error => (),
        }
        Ok(())
    }
}
