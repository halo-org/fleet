use super::{Compiler, Op, Parsed, Test, UNDEFINED, Value, lex};

#[derive(Clone, Copy, PartialEq)]
enum Target {
    Name,
    Key,
    None,
}

impl Compiler<'_> {
    pub(super) fn expr(&mut self, min: u8) -> Parsed<()> {
        self.nested()?;
        let mut target = self.primary()?;
        while let Some(prec) = precedence(self.token()).filter(|p| *p >= min) {
            let op = self.take()?;
            match op {
                "," => {
                    self.emit(Op::Pop);
                    self.expr(2)?;
                }
                "?" => {
                    let no = self.emit(Op::Branch(Test::Falsy, 0));
                    self.expr(2)?;
                    self.need(":")?;
                    let end = self.emit(Op::Jump(0));
                    self.patch(no);
                    self.expr(2)?;
                    self.patch(end);
                }
                "||" | "&&" | "??" => {
                    self.emit(Op::Dup(0));
                    let skip = self.emit(Op::Branch(short(op), 0));
                    self.emit(Op::Pop);
                    self.expr(prec + 1)?;
                    self.patch(skip);
                }
                _ if prec == 2 => self.assign(target, op)?,
                _ => {
                    self.expr(if op == "**" { prec } else { prec + 1 })?;
                    self.emit(Op::Binary(op.into()));
                }
            }
            target = Target::None;
        }
        self.depth -= 1;
        Ok(())
    }

    fn assign(&mut self, target: Target, op: &str) -> Parsed<()> {
        let read = self.body.code.pop();
        let binary = op.trim_end_matches('=');
        let store = match (target, read) {
            (Target::Name, Some(Op::Load(n))) => {
                if op != "=" {
                    self.emit(Op::Load(n.clone()));
                }
                Op::Store(n)
            }
            (Target::Key, Some(Op::Get)) => {
                if op != "=" {
                    self.emit(Op::Dup(1));
                    self.emit(Op::Dup(1));
                    self.emit(Op::Get);
                }
                Op::Set
            }
            _ => return Err("invalid assignment target".into()),
        };
        if matches!(binary, "||" | "&&" | "??") {
            self.emit(Op::Dup(0));
            let skip = self.emit(Op::Branch(short(binary), 0));
            self.emit(Op::Pop);
            self.expr(2)?;
            self.emit(store);
            let end = self.emit(Op::Jump(0));
            self.patch(skip);
            if target == Target::Key {
                self.emit(Op::Swap);
                self.emit(Op::Pop);
                self.emit(Op::Swap);
                self.emit(Op::Pop);
            }
            self.patch(end);
        } else {
            self.expr(2)?;
            if op != "=" {
                self.emit(Op::Binary(binary.into()));
            }
            self.emit(store);
        }
        Ok(())
    }

    fn update(&mut self, target: Target, op: &str, prefix: bool) -> Parsed<()> {
        let delta = if op == "++" { 1 } else { -1 };
        let op = match (target, self.body.code.pop()) {
            (Target::Name, Some(Op::Load(name))) => Op::Update(name, delta, prefix),
            (Target::Key, Some(Op::Get)) => Op::UpdateKey(delta, prefix),
            _ => return Err("invalid update target".into()),
        };
        self.emit(op);
        Ok(())
    }

    fn primary(&mut self) -> Parsed<Target> {
        if matches!(
            self.token(),
            "!" | "~" | "+" | "-" | "void" | "typeof" | "delete" | "await" | "++" | "--"
        ) {
            let op = self.take()?;
            self.nested()?;
            let target = self.primary()?;
            self.depth -= 1;
            match op {
                "await" if !self.body.asynchronous => {
                    return Err("await outside async function".into());
                }
                "await" => {
                    self.emit(Op::Await);
                }
                "delete" if target == Target::Key => {
                    self.body.code.pop();
                    self.emit(Op::Delete);
                }
                "delete" => return Err("delete requires a property".into()),
                "typeof" if target == Target::Name => {
                    if let Some(Op::Load(n)) = self.body.code.pop() {
                        self.emit(Op::TypeOf(n));
                    }
                }
                "++" | "--" => self.update(target, op, true)?,
                _ => {
                    self.emit(Op::Unary(op.into()));
                }
            }
            return Ok(Target::None);
        }
        let mut construct = self.eat("new");
        let mut target = self.atom()?;
        let mut ends = Vec::new();
        loop {
            let optional = self.eat("?.");
            let call = self.at("(");
            let receiver = call && !construct && target == Target::Key;
            if receiver {
                self.body.code.pop();
                self.emit(Op::Dup(1));
                self.emit(Op::Swap);
                self.emit(Op::Get);
            }
            if optional {
                if construct {
                    return Err("optional constructor".into());
                }
                self.emit(Op::Dup(0));
                let present = self.emit(Op::Branch(Test::Present, 0));
                self.emit(Op::Pop);
                if receiver {
                    self.emit(Op::Pop);
                }
                self.emit(UNDEFINED);
                ends.push(self.emit(Op::Jump(0)));
                self.patch(present);
            }
            if self.eat("(") {
                if !construct && !receiver {
                    self.emit(UNDEFINED);
                    self.emit(Op::Swap);
                }
                self.list(")")?;
                self.emit(if construct { Op::New } else { Op::Call });
                construct = false;
                target = Target::None;
            } else if self.eat("[") {
                self.expr(1)?;
                self.need("]")?;
                self.emit(Op::Get);
                target = Target::Key;
            } else if optional || self.eat(".") {
                let name = self.take()?;
                if !name.starts_with(lex::identifier) {
                    return Err("expected property name".into());
                }
                self.key(name);
                self.emit(Op::Get);
                target = Target::Key;
            } else {
                break;
            }
        }
        if construct {
            self.emit(Op::Array);
            self.emit(Op::New);
            target = Target::None;
        }
        if !ends.is_empty() {
            for end in ends {
                self.patch(end);
            }
            target = Target::None;
        }
        if matches!(self.token(), "++" | "--") && !self.newline() {
            let op = self.take()?;
            self.update(target, op, false)?;
            target = Target::None;
        }
        Ok(target)
    }

    fn atom(&mut self) -> Parsed<Target> {
        let async_prefix = self.at("async")
            && (self.peek(self.pos + 1) == "function"
                || self.peek(self.after(self.pos + 1)) == "=>");
        if async_prefix {
            self.take()?;
        }
        let after = self.after(self.pos);
        let t = self.token();
        if self.peek(after) == "=>" {
            let id = self.function(String::new(), true, async_prefix)?;
            self.emit(Op::Closure(id));
        } else if self.eat("function") {
            let name = if self.at("(") {
                String::new()
            } else {
                let name = self.take()?;
                check_name(name)?;
                name.into()
            };
            let id = self.function(name, false, async_prefix)?;
            self.emit(Op::Closure(id));
        } else if matches!(t, "[" | "{") && self.peek(after) == "=" {
            let start = self.pos;
            self.pos = after + 1;
            self.expr(2)?;
            let resume = self.pos;
            self.emit(Op::Dup(0));
            self.pos = start;
            self.pattern(None, false)?;
            self.pos = resume;
        } else if self.eat("(") {
            self.parens_inner()?;
        } else if self.eat("[") {
            self.list("]")?;
        } else if self.eat("{") {
            self.object()?;
        } else if t.starts_with('`') {
            self.template()?;
        } else {
            self.take()?;
            let op = match t {
                "this" => Op::This,
                "true" | "false" => Op::Push(Value::Bool(t == "true")),
                "null" => Op::Push(Value::Null),
                _ if t.starts_with(['\'', '"']) => Op::Push(Value::from(property(t)?)),
                _ if t.starts_with('/') => {
                    let (pat, flags) = t[1..].rsplit_once('/').ok_or("invalid regex")?;
                    Op::Regex(pat.into(), flags.into())
                }
                _ if t.starts_with(|c: char| c.is_ascii_digit() || c == '.') => {
                    Op::Push(Value::Number(literal(t)?))
                }
                _ => {
                    check_name(t)?;
                    self.emit(Op::Load(t.into()));
                    return Ok(Target::Name);
                }
            };
            self.emit(op);
        }
        Ok(Target::None)
    }

    fn parens_inner(&mut self) -> Parsed<()> {
        self.expr(1)?;
        self.need(")")
    }

    fn list(&mut self, close: &str) -> Parsed<()> {
        self.emit(Op::Array);
        while !self.eat(close) {
            let spread = self.eat("...");
            self.expr(2)?;
            self.emit(if spread { Op::Extend } else { Op::Append });
            if !self.eat(",") {
                self.need(close)?;
                break;
            }
        }
        Ok(())
    }

    fn object(&mut self) -> Parsed<()> {
        self.emit(Op::Object);
        while !self.eat("}") {
            if self.eat("...") {
                self.expr(2)?;
                self.emit(Op::Merge);
            } else {
                let asynchronous = self.at("async") && self.peek(self.pos + 2) == "(";
                if asynchronous {
                    self.take()?;
                }
                let name = if self.eat("[") {
                    self.expr(1)?;
                    self.need("]")?;
                    None
                } else {
                    let token = self.take()?;
                    let name = property(token)?;
                    self.key(&name);
                    Some(token)
                };
                if self.eat(":") {
                    if name == Some("__proto__") {
                        return Err("object prototypes are not supported".into());
                    }
                    self.expr(2)?;
                } else if self.at("(") {
                    let id = self.function(String::new(), false, asynchronous)?;
                    self.emit(Op::Closure(id));
                } else {
                    let name = name.ok_or("expected property value")?;
                    check_name(name)?;
                    self.emit(Op::Load(name.into()));
                }
                self.emit(Op::Define);
            }
            if !self.eat(",") {
                self.need("}")?;
                break;
            }
        }
        Ok(())
    }

    fn template(&mut self) -> Parsed<()> {
        let mut first = true;
        loop {
            let chunk = self.take()?;
            let last = chunk.ends_with('`');
            if !first && !chunk.starts_with('}') || !last && !chunk.ends_with("${") {
                return Err("expected template continuation".into());
            }
            let inner = chunk
                .get(1..chunk.len().saturating_sub(if last { 1 } else { 2 }))
                .ok_or("invalid template")?;
            self.key(&lex::decode(inner)?);
            if !first {
                self.emit(Op::Binary("+".into()));
            }
            if last {
                break;
            }
            self.expr(1)?;
            self.emit(Op::Binary("+".into()));
            first = false;
        }
        Ok(())
    }
}

fn short(op: &str) -> Test {
    match op {
        "||" => Test::Truthy,
        "&&" => Test::Falsy,
        _ => Test::Present,
    }
}

fn precedence(t: &str) -> Option<u8> {
    Some(match t {
        "," => 1,
        "=" | "+=" | "-=" | "*=" | "/=" | "%=" | "**=" | "&=" | "|=" | "^=" | "<<=" | ">>="
        | ">>>=" | "&&=" | "||=" | "??=" => 2,
        "?" => 3,
        "||" | "??" => 4,
        "&&" => 5,
        "|" => 6,
        "^" => 7,
        "&" => 8,
        "==" | "!=" | "===" | "!==" => 9,
        "<" | ">" | "<=" | ">=" | "in" | "instanceof" => 10,
        "<<" | ">>" | ">>>" => 11,
        "+" | "-" => 12,
        "*" | "/" | "%" => 13,
        "**" => 14,
        _ => return None,
    })
}

pub(super) fn check_name(name: &str) -> Parsed<()> {
    if !name.starts_with(lex::identifier)
        || matches!(
            name,
            "class"
                | "extends"
                | "import"
                | "export"
                | "new"
                | "super"
                | "with"
                | "yield"
                | "debugger"
                | "this"
                | "true"
                | "false"
                | "null"
                | "enum"
                | "let"
                | "const"
                | "var"
                | "return"
                | "throw"
                | "if"
                | "else"
                | "break"
                | "continue"
                | "while"
                | "for"
                | "do"
                | "switch"
                | "case"
                | "default"
                | "function"
                | "try"
                | "catch"
                | "finally"
                | "delete"
                | "typeof"
                | "void"
                | "await"
                | "in"
                | "instanceof"
                | "eval"
                | "arguments"
        )
    {
        return Err(format!("unexpected or unsupported token {name}"));
    }
    Ok(())
}

pub(super) fn property(t: &str) -> Parsed<String> {
    if t.starts_with(['\'', '"']) {
        lex::decode(&t[1..t.len() - 1])
    } else if t.starts_with(lex::identifier) || t.starts_with(|c: char| c.is_ascii_digit()) {
        Ok(t.into())
    } else {
        Err("invalid property name".into())
    }
}

fn literal(t: &str) -> Parsed<f64> {
    let t = t.replace('_', "").to_ascii_lowercase();
    for (prefix, base) in [("0x", 16), ("0b", 2), ("0o", 8)] {
        if let Some(digits) = t.strip_prefix(prefix) {
            return u64::from_str_radix(digits, base)
                .map(|n| n as f64)
                .map_err(|_| "invalid integer".into());
        }
    }
    if t.strip_prefix('0')
        .is_some_and(|s| s.starts_with(|c: char| c.is_ascii_digit()))
    {
        return Err("legacy octal not supported".into());
    }
    t.parse().map_err(|_| "invalid number".into())
}
