//! Values, property access, coercion and the JSON boundary.
use crate::{Fault, Id, Kind, MAX_ITEMS, MAX_STRING, Machine, Value, VmResult};
use core::fmt::Write as _;
use serde_json::Value as Json;

impl From<String> for Value {
    fn from(v: String) -> Self {
        Self::from(v.as_str())
    }
}

impl From<&str> for Value {
    fn from(v: &str) -> Self {
        Self::String(v.encode_utf16().collect())
    }
}

impl Value {
    pub(super) fn unit(unit: u16) -> Self {
        Self::String([unit].into())
    }

    pub(super) fn storage(values: &[Self]) -> usize {
        values.iter().map(Self::size).fold(0, usize::saturating_add)
    }

    pub(super) fn size(&self) -> usize {
        48 + self.payload()
    }

    pub(super) fn payload(&self) -> usize {
        match self {
            Self::String(s) => size_of_val(&**s),
            Self::Native(n) => n.len(),
            _ => 0,
        }
    }

    pub(super) fn id(&self) -> VmResult<Id> {
        if let Self::Ref(id) = self {
            Ok(*id)
        } else {
            Err(Fault::type_error("expected an object"))
        }
    }

    pub(super) const fn nullish(&self) -> bool {
        matches!(self, Self::Null | Self::Undefined)
    }

    pub(super) fn truthy(&self) -> bool {
        match self {
            Self::Undefined | Self::Null => false,
            Self::Bool(v) => *v,
            Self::Number(n) => *n != 0.0 && !n.is_nan(),
            Self::String(s) => !s.is_empty(),
            _ => true,
        }
    }
}

fn index(key: &str) -> Option<usize> {
    let n = key.parse::<u32>().ok()?;
    (n != u32::MAX && n.to_string() == key).then_some(n as usize)
}

pub fn integer(n: f64) -> u32 {
    n.trunc().rem_euclid(4_294_967_296.0) as u32
}

pub fn number_text(n: f64) -> String {
    if n == 0.0 {
        "0".into()
    } else if n.is_infinite() {
        if n > 0.0 {
            "Infinity".into()
        } else {
            "-Infinity".into()
        }
    } else if n.abs() >= 1e21 {
        format!("{n:e}").replace('e', "e+")
    } else if n.abs() < 1e-6 {
        format!("{n:e}")
    } else {
        n.to_string()
    }
}

impl Machine<'_> {
    pub(super) fn callable(&self, v: &Value) -> bool {
        matches!(v,Value::Native(n) if !matches!(n.as_str(),"JSON"|"Math"))
            || matches!(
                self.kind(v),
                Some(Kind::Host(_) | Kind::Closure { .. } | Kind::Resolver { .. })
            )
    }

    pub(super) fn typeof_value(&self, v: &Value) -> &'static str {
        match v {
            Value::Undefined => "undefined",
            Value::String(_) | Value::Invalid => "string",
            Value::Number(_) => "number",
            Value::Bool(_) => "boolean",
            _ if self.callable(v) => "function",
            _ => "object",
        }
    }

    pub(super) fn checked_string(&mut self, text: String) -> VmResult<Value> {
        if text.len() > MAX_STRING {
            return Err(Fault::Memory);
        }
        self.charge(text.len())?;
        let value = Value::from(text);
        self.reserve(value.payload())?;
        Ok(value)
    }

    pub(super) fn array(&mut self, items: Vec<Value>) -> VmResult<Value> {
        if items.len() > MAX_ITEMS {
            return Err(Fault::Memory);
        }
        self.reserve(Value::storage(&items))?;
        self.alloc(Kind::Array(items))
    }

    pub(super) fn append(&mut self, id: Id, values: Vec<Value>) -> VmResult<usize> {
        self.charge(values.len())?;
        self.reserve(Value::storage(&values))?;
        let Kind::Array(items) = &mut self.node_mut(id)?.kind else {
            return Err(Fault::type_error("expected array"));
        };
        if items.len() + values.len() > MAX_ITEMS {
            return Err(Fault::Memory);
        }
        items.extend(values);
        Ok(items.len())
    }

    pub(super) fn items(&mut self, value: &Value) -> VmResult<Vec<Value>> {
        if let Value::String(s) = value {
            self.charge(s.len())?;
            return char::decode_utf16(s.iter().copied())
                .enumerate()
                .map(|(i, c)| {
                    if i >= MAX_ITEMS {
                        return Err(Fault::Memory);
                    }
                    Ok(c.map_or_else(
                        |e| Value::unit(e.unpaired_surrogate()),
                        |c| Value::from(c.to_string()),
                    ))
                })
                .collect();
        }
        let items = match self.kind(value) {
            Some(Kind::Array(a) | Kind::Set(a)) => a.clone(),
            Some(Kind::Map(m)) => m
                .clone()
                .into_iter()
                .map(|(k, v)| self.array(vec![k, v]))
                .collect::<VmResult<_>>()?,
            _ => return Err(Fault::type_error("not iterable")),
        };
        self.charge(items.len())?;
        Ok(items)
    }

    pub(super) fn field(&mut self, id: Id, key: &str) -> VmResult<Option<Value>> {
        self.charge(self.node(id)?.fields.len() + key.len())?;
        Ok(self
            .node(id)?
            .fields
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.clone()))
    }

    pub(super) fn get(&mut self, v: &Value, key: &str) -> VmResult<Value> {
        if v.nullish() {
            return Err(Fault::type_error(format!(
                "cannot read {key} of null or undefined"
            )));
        }
        if let Value::Ref(id) = v
            && let Some(value) = self.field(*id, key)?
        {
            return Ok(value);
        }
        if let Value::String(s) = v {
            if key == "length" {
                return Ok(Value::Number(s.len() as f64));
            }
            if let Some(i) = index(key) {
                return Ok(s.get(i).copied().map(Value::unit).unwrap_or_default());
            }
        }
        match self.kind(v) {
            Some(Kind::Array(a)) => {
                if key == "length" {
                    return Ok(Value::Number(a.len() as f64));
                }
                if let Some(i) = index(key) {
                    return Ok(a.get(i).cloned().unwrap_or_default());
                }
            }
            Some(Kind::Map(m)) if key == "size" => return Ok(Value::Number(m.len() as f64)),
            Some(Kind::Set(s)) if key == "size" => return Ok(Value::Number(s.len() as f64)),
            _ => (),
        }
        Ok(self.method(v, key).unwrap_or_default())
    }

    pub(super) fn set(&mut self, v: &Value, key: &str, value: Value) -> VmResult<()> {
        let id = v.id()?;
        self.charge(key.len() + self.node(id)?.fields.len())?;
        self.reserve(64 + key.len() + value.size())?;
        if let Kind::Array(a) = &self.node(id)?.kind {
            let len = a.len();
            if key == "length" || index(key).is_some() {
                let i = index(key);
                let new_len = if let Some(i) = i {
                    (i + 1).max(len)
                } else {
                    let n = self.number(&value)?;
                    if n != n as usize as f64 {
                        return Err(Fault::range("invalid array length"));
                    }
                    n as usize
                };
                if new_len > MAX_ITEMS {
                    return Err(Fault::Memory);
                }
                self.charge(new_len.abs_diff(len))?;
                self.reserve(new_len.saturating_sub(len) * 48)?;
                if let Kind::Array(a) = &mut self.node_mut(id)?.kind {
                    a.resize(new_len, Value::Undefined);
                    if let Some(i) = i {
                        a[i] = value;
                    }
                }
                return Ok(());
            }
        }
        let fields = &mut self.node_mut(id)?.fields;
        if let Some((_, slot)) = fields.iter_mut().find(|(k, _)| k == key) {
            *slot = value;
        } else {
            if fields.len() >= MAX_ITEMS {
                return Err(Fault::Memory);
            }
            fields.push((key.into(), value));
        }
        Ok(())
    }

    pub(super) fn delete(&mut self, obj: &Value, key: &str) -> VmResult<()> {
        let id = obj.id()?;
        self.charge(self.node(id)?.fields.len())?;
        let n = self.node_mut(id)?;
        if matches!(n.kind, Kind::Array(_)) && (key == "length" || index(key).is_some()) {
            return Err(Fault::type_error("sparse arrays are not supported"));
        }
        n.fields.retain(|(k, _)| k != key);
        Ok(())
    }

    pub(super) fn keys(&mut self, v: &Value) -> VmResult<Vec<String>> {
        if v.nullish() {
            return Err(Fault::type_error("expected object"));
        }
        let n = match (v, self.kind(v)) {
            (Value::String(s), _) => s.len(),
            (_, Some(Kind::Array(a))) => a.len(),
            _ => 0,
        };
        if n > MAX_ITEMS {
            return Err(Fault::Memory);
        }
        self.charge(n)?;
        let mut keys = (0..n).map(|i| i.to_string()).collect::<Vec<_>>();
        if let Value::Ref(id) = v {
            self.charge(self.node(*id)?.fields.len())?;
            let obj = self.node(*id)?;
            keys.extend(
                obj.fields
                    .iter()
                    .filter(|(k, _)| {
                        !matches!(obj.kind, Kind::Error)
                            || !matches!(k.as_str(), "name" | "message" | "stack")
                    })
                    .map(|(k, _)| k.clone()),
            );
            if !obj.fields.is_empty() {
                keys.sort_by_key(|s| index(s).unwrap_or(usize::MAX));
            }
        }
        Ok(keys)
    }

    pub(super) fn copy(&mut self, dest: &Value, src: &Value, except: &[String]) -> VmResult<()> {
        for k in self.keys(src)? {
            self.charge(except.len())?;
            if !except.contains(&k) {
                let v = self.get(src, &k)?;
                self.set(dest, &k, v)?;
            }
        }
        Ok(())
    }

    pub(super) fn text(&mut self, v: &Value) -> VmResult<String> {
        self.string(v, 0)
    }

    fn string(&mut self, v: &Value, depth: usize) -> VmResult<String> {
        if depth >= 32 {
            return Err(Fault::range("Maximum call stack size exceeded"));
        }
        Ok(match v {
            Value::String(s) => {
                self.charge(s.len())?;
                String::from_utf16(s).map_err(|_| Fault::type_error("Invalid Unicode"))?
            }
            Value::Invalid => return Err(Fault::type_error("Invalid Unicode")),
            Value::Number(n) => number_text(*n),
            Value::Bool(b) => b.to_string(),
            Value::Undefined => "undefined".into(),
            Value::Null => "null".into(),
            _ if self.callable(v) => "[function]".into(),
            _ => match self.kind(v) {
                Some(Kind::Array(items)) => {
                    let len = items.len();
                    self.charge(len)?;
                    let mut text = String::new();
                    for i in 0..len {
                        let Some(Kind::Array(items)) = self.kind(v) else {
                            return Err(Fault::Invalid);
                        };
                        let item = items[i].clone();
                        if i > 0 {
                            text.push(',');
                        }
                        if !item.nullish() {
                            text += &self.string(&item, depth + 1)?;
                        }
                        if text.len() > MAX_STRING {
                            return Err(Fault::Memory);
                        }
                    }
                    text
                }
                Some(Kind::Error) => {
                    let name = self.get(v, "name")?;
                    let message = self.get(v, "message")?;
                    let mut text = self.string(&name, depth + 1)?;
                    let msg = self.string(&message, depth + 1)?;
                    if !msg.is_empty() {
                        text += ": ";
                        text += &msg;
                        if text.len() > MAX_STRING {
                            return Err(Fault::Memory);
                        }
                    }
                    text
                }
                Some(Kind::Promise(_)) => "[object Promise]".into(),
                Some(Kind::Map(_)) => "[object Map]".into(),
                Some(Kind::Set(_)) => "[object Set]".into(),
                _ => "[object Object]".into(),
            },
        })
    }

    pub(super) fn number(&mut self, v: &Value) -> VmResult<f64> {
        Ok(match v {
            Value::Null => 0.0,
            Value::Bool(b) => f64::from(*b),
            Value::Number(n) => *n,
            Value::Undefined => f64::NAN,
            _ => {
                let text = self.text(v)?;
                let t = text.trim();
                if t.is_empty() {
                    0.0
                } else {
                    t.parse().unwrap_or(f64::NAN)
                }
            }
        })
    }

    pub(super) fn unary(&mut self, op: &str, v: Value) -> VmResult<Value> {
        Ok(match op {
            "!" => Value::Bool(!v.truthy()),
            "+" => Value::Number(self.number(&v)?),
            "-" => Value::Number(-self.number(&v)?),
            "~" => Value::Number(f64::from((!integer(self.number(&v)?)).cast_signed())),
            "typeof" => Value::from(self.typeof_value(&v)),
            "void" => Value::Undefined,
            "requireObject" if v.nullish() => {
                return Err(Fault::type_error("cannot destructure null or undefined"));
            }
            "requireObject" => v,
            _ => return Err(Fault::Invalid),
        })
    }

    pub(super) fn binary(&mut self, op: &str, a: &Value, b: &Value) -> VmResult<Value> {
        if matches!(op, "===" | "!==" | "==" | "!=") {
            self.charge(a.payload().min(b.payload()))?;
            let mut equal = a == b;
            if !equal && op.len() == 2 && self.typeof_value(a) != self.typeof_value(b) {
                equal = if a.nullish() || b.nullish() {
                    a.nullish() && b.nullish()
                } else {
                    self.number(a)? == self.number(b)?
                };
            }
            return Ok(Value::Bool(equal != op.starts_with('!')));
        }
        if op == "in" {
            let k = self.text(a)?;
            return Ok(Value::Bool(
                self.has(b, &k)? || self.method(b, &k).is_some(),
            ));
        }
        if op == "instanceof" {
            return self.instance(a, b).map(Value::Bool);
        }
        if op == "+"
            && [&a, &b].iter().any(|v| {
                matches!(
                    v,
                    Value::String(_) | Value::Ref(_) | Value::Native(_) | Value::Invalid
                )
            })
        {
            let text = self.text(a)? + &self.text(b)?;
            return self.checked_string(text);
        }
        if matches!(op, "<" | ">" | "<=" | ">=") {
            let ord = if let (Value::String(a), Value::String(b)) = (&a, &b) {
                self.charge(a.len() + b.len())?;
                Some(a.cmp(b))
            } else {
                self.number(a)?.partial_cmp(&self.number(b)?)
            };
            return Ok(Value::Bool(ord.is_some_and(|o| match op {
                "<" => o.is_lt(),
                ">" => o.is_gt(),
                "<=" => o.is_le(),
                _ => o.is_ge(),
            })));
        }
        let x = self.number(a)?;
        let y = self.number(b)?;
        let left = integer(x);
        let right = integer(y);
        Ok(Value::Number(match op {
            "+" => x + y,
            "-" => x - y,
            "*" => x * y,
            "/" => x / y,
            "%" => x % y,
            "**" => x.powf(y),
            "|" => f64::from((left | right).cast_signed()),
            "^" => f64::from((left ^ right).cast_signed()),
            "&" => f64::from((left & right).cast_signed()),
            "<<" => f64::from(left.wrapping_shl(right).cast_signed()),
            ">>" => f64::from(left.cast_signed().wrapping_shr(right)),
            ">>>" => f64::from(left.wrapping_shr(right)),
            _ => return Err(Fault::Invalid),
        }))
    }

    pub(super) fn has(&mut self, v: &Value, key: &str) -> VmResult<bool> {
        if let Some(Kind::Array(a)) = self.kind(v)
            && (key == "length" || index(key).is_some_and(|i| i < a.len()))
        {
            return Ok(true);
        }
        Ok(self.field(v.id()?, key)?.is_some())
    }

    pub(super) fn error(&mut self, name: &str, message: &str) -> VmResult<Value> {
        let obj = self.alloc(Kind::Error)?;
        let mut stack = String::new();
        for frame in self.state.frames.iter().rev().take(16) {
            writeln!(stack, "    at code:{}", frame.line).expect("writing to a string");
        }
        self.set(&obj, "name", Value::from(name))?;
        self.set(&obj, "message", Value::from(message))?;
        self.set(&obj, "stack", Value::from(stack))?;
        Ok(obj)
    }

    pub(super) fn exception(&mut self, error: Fault) -> VmResult<Value> {
        match error {
            Fault::Throw(value) => Ok(value),
            Fault::Exception(name, msg) => self.error(name, &msg),
            other => Err(other),
        }
    }

    pub(super) fn describe(&mut self, v: &Value) -> VmResult<String> {
        if matches!(self.kind(v), Some(Kind::Error)) {
            let mut text = self.text(v)?;
            let stack = self.get(v, "stack")?;
            if matches!(&stack, Value::String(s) if !s.is_empty()) {
                text.push('\n');
                text += self.text(&stack)?.trim_end();
            }
            return Ok(text);
        }
        if matches!(v, Value::Ref(_))
            && let Some(json) = self.json(v)?
        {
            return Ok(json);
        }
        self.text(v)
    }

    pub(super) fn parse(&mut self, text: &str) -> VmResult<Value> {
        if text.len() > MAX_STRING {
            return Err(Fault::Memory);
        }
        self.charge(text.len())?;
        let json: Json = serde_json::from_str(text)
            .map_err(|e| Fault::Exception("SyntaxError", e.to_string()))?;
        self.import(json, 0)
    }

    fn import(&mut self, json: Json, depth: usize) -> VmResult<Value> {
        if depth > 32 {
            return Err(Fault::range("Maximum call stack size exceeded"));
        }
        Ok(match json {
            Json::Null => Value::Null,
            Json::Bool(v) => Value::Bool(v),
            Json::Number(n) => Value::Number(n.as_f64().ok_or(Fault::Invalid)?),
            Json::String(s) => self.checked_string(s)?,
            Json::Array(arr) => {
                let values = arr
                    .into_iter()
                    .map(|v| self.import(v, depth + 1))
                    .collect::<VmResult<_>>()?;
                self.array(values)?
            }
            Json::Object(map) => {
                let obj = self.alloc(Kind::Object)?;
                for (k, v) in map {
                    let value = self.import(v, depth + 1)?;
                    self.set(&obj, &k, value)?;
                }
                obj
            }
        })
    }

    pub(super) fn json(&mut self, v: &Value) -> VmResult<Option<String>> {
        if matches!(v, Value::Undefined) || self.callable(v) {
            return Ok(None);
        }
        let mut out = String::new();
        self.encode(v, &mut out, &mut vec![])?;
        Ok(Some(out))
    }

    fn encode(&mut self, v: &Value, out: &mut String, path: &mut Vec<Id>) -> VmResult<()> {
        self.charge(1)?;
        if path.len() > 32 {
            return Err(Fault::range("Maximum call stack size exceeded"));
        }
        match v {
            Value::Invalid => return Err(Fault::type_error("Invalid Unicode")),
            Value::String(_) => out.push_str(&Json::from(self.text(v)?).to_string()),
            Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Value::Number(n) if n.is_finite() => out.push_str(&number_text(*n)),
            Value::Ref(id) if !self.callable(v) => {
                if path.contains(id) {
                    return Err(Fault::type_error("circular reference"));
                }
                path.push(*id);
                if let Some(Kind::Date(ms)) = self.kind(v) {
                    out.push_str(&Json::from(crate::builtins::iso(*ms)?).to_string());
                } else if let Some(Kind::Array(items)) = self.kind(v) {
                    let len = items.len();
                    out.push('[');
                    for i in 0..len {
                        if i > 0 {
                            out.push(',');
                        }
                        let Kind::Array(items) = &self.node(*id)?.kind else {
                            return Err(Fault::Invalid);
                        };
                        self.encode(&items[i].clone(), out, path)?;
                    }
                    out.push(']');
                } else {
                    if self
                        .field(*id, "toJSON")?
                        .is_some_and(|f| self.callable(&f))
                    {
                        return Err(Fault::type_error("custom toJSON is not supported"));
                    }
                    out.push('{');
                    let mut first = true;
                    for key in self.keys(v)? {
                        let value = self.get(v, &key)?;
                        if value == Value::Undefined || self.callable(&value) {
                            continue;
                        }
                        if !first {
                            out.push(',');
                        }
                        first = false;
                        out.push_str(&Json::from(key).to_string());
                        out.push(':');
                        self.encode(&value, out, path)?;
                    }
                    out.push('}');
                }
                path.pop();
            }
            Value::Native(_) if !self.callable(v) => out.push_str("{}"),
            _ => out.push_str("null"),
        }
        if out.len() > MAX_STRING {
            return Err(Fault::Memory);
        }
        Ok(())
    }
}
