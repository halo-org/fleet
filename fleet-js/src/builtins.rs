//! Native leaf operations. Methods that call back into JS are in library.js.
mod strings;
use crate::{Fault, Kind, MAX_ITEMS, MAX_STRING, Machine, Promise, Value, VmResult};
use time::OffsetDateTime;

fn named(list: &str, name: &str) -> bool {
    list.split_ascii_whitespace().any(|s| s == name)
}

const fn number(n: usize) -> Value {
    Value::Number(n as f64)
}

fn arg(args: &[Value], i: usize) -> &Value {
    args.get(i).unwrap_or(&Value::Undefined)
}

fn same(a: &Value, b: &Value) -> bool {
    a == b || matches!((a,b),(Value::Number(x),Value::Number(y)) if x.is_nan()&&y.is_nan())
}

pub fn iso(ms: i64) -> VmResult<String> {
    let t = OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000)
        .map_err(|_| Fault::range("invalid date"))?;
    Ok(format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        t.year(),
        t.month() as u8,
        t.day(),
        t.hour(),
        t.minute(),
        t.second(),
        t.millisecond()
    ))
}

impl Machine<'_> {
    pub(super) fn global(&self, name: &str) -> Option<Value> {
        Some(match name {
            "undefined" => Value::Undefined,
            "Infinity" => Value::Number(f64::INFINITY),
            "NaN" => Value::Number(f64::NAN),
            "globalThis" => Value::Ref(self.state.globals),
            "Math" | "JSON" | "String" | "Number" | "Boolean" | "Array" | "Object" | "Promise"
            | "Map" | "Set" | "RegExp" | "Date" | "Error" | "TypeError" | "RangeError"
            | "ReferenceError" | "SyntaxError" | "parseInt" | "parseFloat" | "isFinite"
            | "isNaN" => Value::Native(name.into()),
            _ => return None,
        })
    }

    fn class(&self, v: &Value) -> &'static str {
        match v {
            Value::String(_) | Value::Invalid => "String",
            Value::Number(_) => "Number",
            Value::Bool(_) => "Boolean",
            _ if self.callable(v) => "Function",
            _ => match self.kind(v) {
                Some(Kind::Array(_)) => "Array",
                Some(Kind::Promise(_)) => "Promise",
                Some(Kind::Set(_)) => "Set",
                Some(Kind::Map(_)) => "Map",
                Some(Kind::Date(_)) => "Date",
                Some(Kind::Regex(..)) => "RegExp",
                Some(Kind::Error) => "Error",
                _ => "Object",
            },
        }
    }

    pub(super) fn instance(&mut self, v: &Value, b: &Value) -> VmResult<bool> {
        let Value::Native(class) = b else {
            return Err(Fault::type_error("expected a built-in constructor"));
        };
        if !matches!(v, Value::Ref(_)) {
            return Ok(false);
        }
        Ok(class == "Object"
            || self.class(v) == class
            || matches!(self.kind(v), Some(Kind::Error))
                && self.get(v, "name")? == Value::from(class.as_str()))
    }

    pub(super) fn method(&self, value: &Value, key: &str) -> Option<Value> {
        if key.len() > 32 {
            return None;
        }
        if let Value::Native(n) = value {
            match (n.as_str(), key) {
                ("Math", "PI") => return Some(Value::Number(core::f64::consts::PI)),
                ("Math", "E") => return Some(Value::Number(core::f64::consts::E)),
                ("Number", "MAX_SAFE_INTEGER") => {
                    return Some(Value::Number(9_007_199_254_740_991.0));
                }
                _ => (),
            }
            let methods = match n.as_str() {
                "Object" => "keys values entries fromEntries assign hasOwn groupBy is",
                "JSON" => "stringify parse",
                "Date" => "now",
                "String" => "fromCharCode fromCodePoint",
                "Math" => {
                    "random min max abs ceil floor round trunc sign sqrt pow log log2 log10 exp sin cos tan hypot"
                }
                "Number" => "isNaN isInteger isFinite isSafeInteger parseInt parseFloat",
                "Promise" => "resolve reject all any allSettled race withResolvers",
                "Array" => "isArray from of",
                _ => "",
            };
            if named(methods, key) {
                return Some(Value::Native(format!("{n}.{key}")));
            }
        }
        let class = self.class(value);
        let methods = match class {
            "Array" => {
                "push pop shift unshift reverse toReversed slice splice join indexOf lastIndexOf includes at fill values"
            }
            "String" => {
                "includes indexOf lastIndexOf startsWith endsWith at charAt charCodeAt codePointAt toLowerCase toUpperCase slice substring split trim trimStart trimEnd repeat replace replaceAll match search padStart padEnd concat localeCompare"
            }
            "Set" => "add has delete clear values keys entries",
            "Map" => "set get has delete clear keys values entries",
            "Number" => "toFixed",
            "Date" => "toISOString getTime toJSON",
            "RegExp" => "test exec",
            "Promise" => "then catch",
            "Function" => "call apply",
            _ => "",
        };
        if named(methods, key)
            || !named(
                "from of fromEntries groupBy isArray all race any allSettled",
                key,
            ) && self.program.methods.contains_key(&format!("{class}_{key}"))
        {
            return Some(Value::Native(format!("{class}.{key}")));
        }
        if named("toString hasOwnProperty valueOf", key) {
            return Some(Value::Native(format!("Object.{key}")));
        }
        None
    }

    #[expect(clippy::cognitive_complexity, reason = "one branch per builtin")]
    pub(super) fn builtin(
        &mut self,
        name: &str,
        this: &Value,
        args: &[Value],
        construct: bool,
    ) -> VmResult<Value> {
        let a = arg(args, 0);
        let b = arg(args, 1);
        let value = match name {
            "Promise.resolve" if matches!(self.kind(a), Some(Kind::Promise(_))) => a.clone(),
            "Promise.resolve" => self.settled(Ok(a.clone()))?,
            "Promise.reject" => self.settled(Err(a.clone()))?,
            "Promise.then" => self.then(this, a.clone(), b.clone())?,
            "Promise.catch" => self.then(this, Value::Undefined, a.clone())?,
            "Promise.withResolvers" => {
                let p = self.alloc(Kind::Promise(Promise::default()))?;
                let promise = p.id()?;
                let obj = self.alloc(Kind::Object)?;
                self.set(&obj, "promise", p)?;
                for (key, reject) in [("resolve", false), ("reject", true)] {
                    let f = self.alloc(Kind::Resolver { promise, reject })?;
                    self.set(&obj, key, f)?;
                }
                obj
            }
            "Object" if a.nullish() => self.alloc(Kind::Object)?,
            "Object" if matches!(a, Value::Ref(_)) => a.clone(),
            "Object.valueOf" => this.clone(),
            "Object.toString" if !args.is_empty() && matches!(this, Value::Number(_)) => {
                return self.radix(this, a);
            }
            "String" if args.is_empty() => Value::from(""),
            "String" | "Object.toString" => {
                let text = self.text(if name == "String" { a } else { this })?;
                self.checked_string(text)?
            }
            "Boolean" => Value::Bool(a.truthy()),
            "Number" => Value::Number(if args.is_empty() {
                0.0
            } else {
                self.number(a)?
            }),
            "Object.is" => Value::Bool(if let (Value::Number(x), Value::Number(y)) = (a, b) {
                x.to_bits() == y.to_bits() || x.is_nan() && y.is_nan()
            } else {
                a == b
            }),
            "Object.hasOwn" | "Object.hasOwnProperty" => {
                let (v, k) = if name == "Object.hasOwn" {
                    (a, b)
                } else {
                    (this, a)
                };
                let key = self.text(k)?;
                Value::Bool(self.has(v, &key)?)
            }
            "Object.assign" => {
                for v in args.iter().skip(1).filter(|v| !v.nullish()) {
                    self.copy(a, v, &[])?;
                }
                a.clone()
            }
            "Object.keys" | "Object.values" | "Object.entries" => {
                let mut items = vec![];
                for k in self.keys(a)? {
                    items.push(if name == "Object.keys" {
                        Value::from(k)
                    } else {
                        let v = self.get(a, &k)?;
                        if name == "Object.entries" {
                            self.array(vec![Value::from(k), v])?
                        } else {
                            v
                        }
                    });
                }
                self.array(items)?
            }
            "JSON.parse" => {
                if !b.nullish() {
                    return Err(Fault::type_error("JSON reviver not supported"));
                }
                let text = self.text(a)?;
                self.parse(&text)?
            }
            "JSON.stringify" => {
                if !b.nullish() {
                    return Err(Fault::type_error("JSON replacer not supported"));
                }
                if let Some(mut json) = self.json(a)? {
                    if !arg(args, 2).nullish() {
                        let space = arg(args, 2);
                        let indent = match space {
                            Value::Number(n) => " ".repeat((*n as usize).min(10)),
                            Value::String(s) => char::decode_utf16(s.iter().copied())
                                .take(10)
                                .collect::<Result<String, _>>()
                                .map_err(|_| Fault::type_error("Invalid Unicode"))?,
                            _ => String::new(),
                        };
                        if !indent.is_empty() {
                            json = self.pretty(&json, &indent)?;
                        }
                    }
                    self.checked_string(json)?
                } else {
                    Value::Undefined
                }
            }
            "Error" | "TypeError" | "RangeError" | "ReferenceError" | "SyntaxError" => {
                let message = if *a == Value::Undefined {
                    String::new()
                } else {
                    self.text(a)?
                };
                self.error(name, &message)?
            }
            "Array.isArray" => Value::Bool(matches!(self.kind(a), Some(Kind::Array(_)))),
            "Array" if args.len() == 1 && matches!(a, Value::Number(_)) => {
                let array = self.array(vec![])?;
                self.set(&array, "length", a.clone())?;
                array
            }
            "Array" | "Array.of" => self.array(args.to_vec())?,
            "Map" | "Set" => {
                let map = name == "Map";
                let collection = self.alloc(if map {
                    Kind::Map(vec![])
                } else {
                    Kind::Set(vec![])
                })?;
                if !a.nullish() {
                    for item in self.items(a)? {
                        if map {
                            let pair = self.items(&item)?;
                            self.collection("set", &collection, &pair)?;
                        } else {
                            self.collection("add", &collection, &[item])?;
                        }
                    }
                }
                collection
            }
            "Date.now" | "Date" if name == "Date.now" || !construct || args.is_empty() => {
                return Err(Fault::Exception(
                    "Error",
                    "The current time is not available because a run must be reproducible.".into(),
                ));
            }
            "Date" => {
                let ms = self.number(a)?;
                if args.len() != 1 || !ms.is_finite() {
                    return Err(Fault::type_error("Date requires a millisecond timestamp"));
                }
                iso(ms as i64)?;
                self.alloc(Kind::Date(ms as i64))?
            }
            "Date.toISOString" | "Date.toJSON" | "Date.getTime" => {
                let Some(Kind::Date(ms)) = self.kind(this) else {
                    return Err(Fault::type_error("expected date"));
                };
                if name == "Date.getTime" {
                    Value::Number(*ms as f64)
                } else {
                    Value::from(iso(*ms)?)
                }
            }
            "Math.random" => {
                return Err(Fault::Exception(
                    "Error",
                    "Random numbers are not available because a run must be reproducible.".into(),
                ));
            }
            "RegExp" => {
                let pattern = if a == &Value::Undefined {
                    String::new()
                } else {
                    self.text(a)?
                };
                let flags = if b == &Value::Undefined {
                    String::new()
                } else {
                    self.text(b)?
                };
                self.regex(pattern, flags)?
            }
            _ if name.starts_with("Array.") => self.array_method(&name[6..], this, args)?,
            _ if name.starts_with("Map.") || name.starts_with("Set.") => {
                self.collection(&name[4..], this, args)?
            }
            _ if name.starts_with("String.") || name.starts_with("RegExp.") => {
                self.string_method(name, this, args)?
            }
            _ => self.numeric(name, this, args)?,
        };
        Ok(value)
    }

    fn pretty(&mut self, json: &str, indent: &str) -> VmResult<String> {
        let mut out = String::new();
        let mut quoted = false;
        let mut escaped = false;
        let mut depth = 0_usize;
        let mut chars = json.chars().peekable();
        let mut last = ' ';
        while let Some(c) = chars.next() {
            if quoted {
                out.push(c);
                if escaped {
                    escaped = false;
                } else if c == '\\' {
                    escaped = true;
                } else if c == '"' {
                    quoted = false;
                }
            } else {
                let close = matches!(c, ']' | '}');
                if close {
                    depth = depth.saturating_sub(1);
                } else {
                    out.push(c);
                }
                let open = matches!(c, '[' | '{');
                if open {
                    depth += 1;
                }
                if open && !matches!(chars.peek(), Some(']' | '}'))
                    || close && !matches!(last, '[' | '{')
                    || c == ','
                {
                    self.charge(depth * indent.len())?;
                    out.push('\n');
                    out += &indent.repeat(depth);
                }
                if close {
                    out.push(c);
                }
                if c == ':' {
                    out.push(' ');
                }
                quoted = c == '"';
            }
            last = c;
            if out.len() > MAX_STRING {
                return Err(Fault::Memory);
            }
        }
        Ok(out)
    }

    pub(super) fn offset(&mut self, arg: &Value, len: usize, default: usize) -> VmResult<usize> {
        if arg == &Value::Undefined {
            return Ok(default);
        }
        let n = self.number(arg)?.trunc();
        Ok(if n < 0.0 {
            len.saturating_sub((-n) as usize)
        } else {
            (n as usize).min(len)
        })
    }

    fn array_method(&mut self, name: &str, this: &Value, args: &[Value]) -> VmResult<Value> {
        let Some(Kind::Array(items)) = self.kind(this) else {
            return Err(Fault::type_error("expected array"));
        };
        let len = items.len();
        let id = this.id()?;
        let a = arg(args, 0);
        let b = arg(args, 1);
        if name == "push" {
            return Ok(number(self.append(id, args.to_vec())?));
        }
        if name != "pop" {
            self.charge(len)?;
        }
        if name == "join" {
            let sep = if *a == Value::Undefined {
                ",".into()
            } else {
                self.text(a)?
            };
            let mut text = String::new();
            for (i, v) in self.items(this)?.iter().enumerate() {
                if i > 0 {
                    text += &sep;
                }
                if !v.nullish() {
                    text += &self.text(v)?;
                }
                if text.len() > MAX_STRING {
                    return Err(Fault::Memory);
                }
            }
            return self.checked_string(text);
        }
        let (start, end) = match name {
            "slice" => (self.offset(a, len, 0)?, self.offset(b, len, len)?),
            "fill" => (
                self.offset(b, len, 0)?,
                self.offset(arg(args, 2), len, len)?,
            ),
            "splice" => {
                let start = self.offset(a, len, 0)?;
                let count = if args.len() == 1 {
                    len
                } else {
                    self.number(b)? as usize
                };
                (start, start + count.min(len - start))
            }
            "at" => {
                let n = self.number(a)?.trunc();
                if n < -(len as f64) {
                    return Ok(Value::Undefined);
                }
                (self.offset(a, len, 0)?, len)
            }
            "indexOf" | "includes" => (self.offset(b, len, 0)?, len),
            "lastIndexOf" => (
                0,
                if args.len() < 2 {
                    len
                } else {
                    let n = self.number(b)?.trunc();
                    if n < -(len as f64) {
                        0
                    } else {
                        (self.offset(b, len, 0)? + 1).min(len)
                    }
                },
            ),
            _ => (0, len),
        };
        if name == "fill" {
            self.reserve(end.saturating_sub(start).saturating_mul(a.size()))?;
        } else if matches!(name, "indexOf" | "lastIndexOf" | "includes") {
            self.charge(len.saturating_mul(a.payload()))?;
        }
        self.reserve(Value::storage(args))?;
        let Kind::Array(items) = &mut self.node_mut(id)?.kind else {
            return Err(Fault::Invalid);
        };
        let range = start..end.max(start);
        Ok(match name {
            "at" => items.get(start).cloned().unwrap_or_default(),
            "pop" => items.pop().unwrap_or_default(),
            "shift" => {
                if items.is_empty() {
                    Value::Undefined
                } else {
                    items.remove(0)
                }
            }
            "unshift" | "splice" => {
                let add = if name == "unshift" {
                    args
                } else {
                    args.get(2..).unwrap_or_default()
                };
                let range = if name == "unshift" { 0..0 } else { range };
                if len - range.len() + add.len() > MAX_ITEMS {
                    return Err(Fault::Memory);
                }
                let removed = items.splice(range, add.iter().cloned()).collect();
                if name == "unshift" {
                    number(items.len())
                } else {
                    self.array(removed)?
                }
            }
            "fill" => {
                items[range].fill(a.clone());
                this.clone()
            }
            "reverse" => {
                items.reverse();
                this.clone()
            }
            "slice" | "values" | "toReversed" => {
                let mut copy = items[range].to_vec();
                if name == "toReversed" {
                    copy.reverse();
                }
                self.array(copy)?
            }
            "includes" => Value::Bool(items[range].iter().any(|v| same(v, a))),
            "indexOf" | "lastIndexOf" => {
                let found = if name == "indexOf" {
                    items[range].iter().position(|v| v == a)
                } else {
                    items[range].iter().rposition(|v| v == a)
                };
                found.map_or_else(|| Value::Number(-1.0), |n| number(n + start))
            }
            _ => return Err(Fault::type_error("unsupported array method")),
        })
    }

    fn collection(&mut self, name: &str, this: &Value, args: &[Value]) -> VmResult<Value> {
        let key = arg(args, 0);
        let len = match self.kind(this) {
            Some(Kind::Map(v)) => v.len(),
            Some(Kind::Set(v)) => v.len(),
            _ => return Err(Fault::type_error("expected collection")),
        };
        self.charge(len.saturating_mul(1 + key.payload()))?;
        self.reserve(key.size() + arg(args, 1).size())?;
        let (pos, pairs) = match &mut self.node_mut(this.id()?)?.kind {
            Kind::Map(map) => {
                let pos = map.iter().position(|(k, _)| same(k, key));
                match name {
                    "set" => {
                        let v = arg(args, 1).clone();
                        if let Some(i) = pos {
                            map[i].1 = v;
                        } else {
                            map.push((key.clone(), v));
                        }
                        return Ok(this.clone());
                    }
                    "get" => return Ok(pos.map(|i| map[i].1.clone()).unwrap_or_default()),
                    "clear" => {
                        map.clear();
                        return Ok(Value::Undefined);
                    }
                    "delete" => {
                        if let Some(i) = pos {
                            map.remove(i);
                        }
                        return Ok(Value::Bool(pos.is_some()));
                    }
                    _ => (),
                }
                (pos, map.clone())
            }
            Kind::Set(set) => {
                let pos = set.iter().position(|v| same(v, key));
                match name {
                    "add" => {
                        if pos.is_none() {
                            set.push(key.clone());
                        }
                        return Ok(this.clone());
                    }
                    "clear" => {
                        set.clear();
                        return Ok(Value::Undefined);
                    }
                    "delete" => {
                        if let Some(i) = pos {
                            set.remove(i);
                        }
                        return Ok(Value::Bool(pos.is_some()));
                    }
                    _ => (),
                }
                (pos, set.iter().map(|v| (v.clone(), v.clone())).collect())
            }
            _ => return Err(Fault::Invalid),
        };
        if name == "has" {
            return Ok(Value::Bool(pos.is_some()));
        }
        let out = pairs
            .into_iter()
            .map(|(k, v)| match name {
                "keys" => Ok(k),
                "values" => Ok(v),
                _ => self.array(vec![k, v]),
            })
            .collect::<VmResult<_>>()?;
        self.array(out)
    }

    fn numeric(&mut self, name: &str, this: &Value, args: &[Value]) -> VmResult<Value> {
        let a = arg(args, 0);
        let b = arg(args, 1);
        if name == "Number.toFixed" {
            let n = self.number(this)?;
            let digits = self.number(a)?;
            if !(0.0..=100.0).contains(&digits) && !digits.is_nan() {
                return Err(Fault::range("invalid precision"));
            }
            return Ok(Value::from(format!("{n:.prec$}", prec = digits as usize)));
        }
        if matches!(
            name,
            "parseInt" | "Number.parseInt" | "parseFloat" | "Number.parseFloat"
        ) {
            let text = self.text(a)?;
            let mut t = text.trim_start();
            let sign = if t.starts_with('-') { -1.0 } else { 1.0 };
            t = t.strip_prefix(['+', '-']).unwrap_or(t);
            if name.ends_with("Float") {
                let mut end = 0;
                let mut dot = false;
                let mut exp = false;
                for (i, c) in t.char_indices() {
                    match c {
                        '0'..='9' => end = i + 1,
                        '.' if !dot && !exp => dot = true,
                        'e' | 'E' if !exp => exp = true,
                        '-' | '+' if t[..i].ends_with(['e', 'E']) => (),
                        _ => break,
                    }
                }
                return Ok(Value::Number(
                    sign * t[..end].parse::<f64>().unwrap_or(f64::NAN),
                ));
            }
            let mut radix = crate::data::integer(self.number(b)?);
            if matches!(radix, 0 | 16) && (t.starts_with("0x") || t.starts_with("0X")) {
                radix = 16;
                t = &t[2..];
            }
            if radix == 0 {
                radix = 10;
            }
            let mut result = f64::NAN;
            if (2..=36).contains(&radix) {
                for d in t.chars().map_while(|c| c.to_digit(radix)) {
                    result = result.max(0.0).mul_add(f64::from(radix), f64::from(d));
                }
            }
            return Ok(Value::Number(sign * result));
        }
        let n = self.number(a)?;
        if name.starts_with("Number.is") || matches!(name, "isNaN" | "isFinite") {
            return Ok(Value::Bool(
                (!name.starts_with("Number.") || matches!(a, Value::Number(_)))
                    && match name {
                        "isNaN" | "Number.isNaN" => n.is_nan(),
                        "Number.isSafeInteger" => {
                            n.fract() == 0.0 && n.abs() < 9_007_199_254_740_992.0
                        }
                        "Number.isInteger" => n.fract() == 0.0,
                        _ => n.is_finite(),
                    },
            ));
        }
        Ok(Value::Number(match name {
            "Math.abs" => n.abs(),
            "Math.floor" => n.floor(),
            "Math.ceil" => n.ceil(),
            "Math.round" => {
                if n.fract() == -0.5 {
                    n.ceil()
                } else {
                    n.round()
                }
            }
            "Math.trunc" => n.trunc(),
            "Math.sqrt" => n.sqrt(),
            "Math.pow" => n.powf(self.number(b)?),
            "Math.sign" => {
                if n == 0.0 {
                    n
                } else {
                    n.signum()
                }
            }
            "Math.log" => n.ln(),
            "Math.log2" => n.log2(),
            "Math.log10" => n.log10(),
            "Math.exp" => n.exp(),
            "Math.sin" => n.sin(),
            "Math.cos" => n.cos(),
            "Math.tan" => n.tan(),
            "Math.min" | "Math.max" | "Math.hypot" => {
                let mut acc = match name {
                    "Math.min" => f64::INFINITY,
                    "Math.max" => f64::NEG_INFINITY,
                    _ => 0.0,
                };
                for v in args {
                    let x = self.number(v)?;
                    if x.is_nan() {
                        return Ok(Value::Number(x));
                    }
                    acc = match name {
                        "Math.min" => acc.min(x),
                        "Math.max" => acc.max(x),
                        _ => acc.hypot(x),
                    };
                }
                acc
            }
            _ => return Err(Fault::type_error(format!("unsupported builtin {name}"))),
        }))
    }

    fn radix(&mut self, this: &Value, arg: &Value) -> VmResult<Value> {
        let radix = self.number(arg)? as u32;
        let n = self.number(this)?;
        if radix == 10 {
            return Ok(Value::from(crate::data::number_text(n)));
        }
        if !(2..=36).contains(&radix) || n.fract() != 0.0 || n.abs() > 9_007_199_254_740_991.0 {
            return Err(Fault::range("expected safe integer and radix 2..36"));
        }
        let mut value = n.abs() as u64;
        let mut out = String::new();
        loop {
            let digit = (value % u64::from(radix)) as u32;
            out.push(char::from_digit(digit, radix).ok_or(Fault::Invalid)?);
            value /= u64::from(radix);
            if value == 0 {
                break;
            }
        }
        if n < 0.0 {
            out.push('-');
        }
        Ok(Value::from(out.chars().rev().collect::<String>()))
    }
}
