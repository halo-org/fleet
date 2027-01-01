//! A bounded Pratt compiler. Positions in the instruction stream are absolute per function.
use crate::{
    Value,
    code::{Binding, Function, Op, Test},
    lex::{self, Token},
};
use core::mem;
mod expression;
use expression::{check_name, property};

pub type Parsed<T> = Result<T, String>;
const UNDEFINED: Op = Op::Push(Value::Undefined);

#[derive(Default)]
struct Body {
    code: Vec<Op>,
    scopes: Vec<usize>,
    max_depth: usize,
    var_scope: usize,
    has_defaults: bool,
    loops: Vec<Loop>,
    handlers: usize,
    asynchronous: bool,
}

struct Loop {
    scopes: usize,
    handlers: usize,
    breaks: Vec<usize>,
    continues: Option<Vec<usize>>,
}

struct Compiler<'a> {
    tokens: Vec<Token<'a>>,
    pos: usize,
    depth: usize,
    functions: &'a mut Vec<Function>,
    body: Body,
}

pub fn compile(source: &str, functions: &mut Vec<Function>) -> Parsed<usize> {
    let mut compiler = Compiler {
        tokens: lex::tokens(source)?,
        pos: 0,
        depth: 0,
        functions,
        body: Body {
            asynchronous: true,
            ..Body::default()
        },
    };
    compiler.scope();
    while !compiler.at("") {
        if let Err(error) = compiler.statement() {
            return Err(format!("{error} (line {})", compiler.line()));
        }
    }
    Ok(compiler.finish(String::new(), true))
}

impl<'a> Compiler<'a> {
    fn line(&self) -> usize {
        self.tokens[self.pos].line
    }

    fn newline(&self) -> bool {
        self.pos > 0 && self.tokens[self.pos - 1].end < self.line()
    }

    fn token(&self) -> &'a str {
        self.tokens[self.pos].text
    }

    fn at(&self, s: &str) -> bool {
        self.token() == s
    }

    fn peek(&self, index: usize) -> &'a str {
        self.tokens.get(index).map_or("", |t| t.text)
    }

    fn after(&self, index: usize) -> usize {
        self.tokens.get(index).map_or(index, |t| t.close + 1)
    }

    fn eat(&mut self, s: &str) -> bool {
        if self.at(s) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn take(&mut self) -> Parsed<&'a str> {
        let t = self.token();
        if t.is_empty() {
            return Err("unexpected end".into());
        }
        self.pos += 1;
        Ok(t)
    }

    fn need(&mut self, s: &str) -> Parsed<()> {
        if self.eat(s) {
            Ok(())
        } else {
            Err(format!("expected {s}, found {}", self.token()))
        }
    }

    fn semi(&mut self) -> Parsed<()> {
        if self.eat(";") || self.at("}") || self.at("") || self.newline() {
            Ok(())
        } else {
            Err(format!("expected semicolon before {}", self.token()))
        }
    }

    fn nested(&mut self) -> Parsed<()> {
        self.depth += 1;
        if self.depth > 48 {
            return Err("expression nesting limit exceeded".into());
        }
        Ok(())
    }

    const fn ip(&self) -> usize {
        self.body.code.len()
    }

    fn emit(&mut self, op: Op) -> usize {
        let i = self.ip();
        self.body.code.push(op);
        i
    }

    fn patch(&mut self, i: usize) {
        let end = self.ip();
        match &mut self.body.code[i] {
            Op::Jump(to) | Op::Branch(_, to) | Op::ExitTry(to) | Op::Break { target: to, .. } => {
                *to = end;
            }
            _ => unreachable!("branch fixup"),
        }
    }

    fn key(&mut self, s: &str) {
        self.emit(Op::Push(Value::from(s)));
    }

    fn scope(&mut self) -> usize {
        let start = self.emit(Op::Bindings(Vec::new()));
        self.body.scopes.push(start);
        start
    }

    fn enter(&mut self) -> usize {
        self.body.max_depth = self.body.max_depth.max(self.body.scopes.len());
        self.emit(Op::Enter);
        self.scope()
    }

    fn leave(&mut self) {
        self.body.scopes.pop();
        self.emit(Op::Leave);
    }

    fn declare(&mut self, name: &str, mut kind: Binding, function: Option<usize>) -> Parsed<()> {
        let start = if kind == Binding::Var {
            self.body.var_scope
        } else {
            *self.body.scopes.last().expect("function scope")
        };
        if start == self.body.var_scope
            && start != 0
            && let Op::Bindings(params) = &self.body.code[0]
            && params.iter().any(|(n, _, _)| n == name)
        {
            if kind == Binding::Var {
                kind = Binding::VarParameter;
            } else if function.is_none() {
                return Err(format!("duplicate declaration: {name}"));
            }
        }
        let Op::Bindings(decls) = &mut self.body.code[start] else {
            unreachable!("scope prologue")
        };
        if decls.len() >= 1024 {
            return Err("too many bindings".into());
        }
        if let Some((_, prev, _)) = decls.iter().find(|(n, _, _)| n == name) {
            if matches!(kind, Binding::Var | Binding::VarParameter) && *prev == kind {
                return Ok(());
            }
            return Err(format!("duplicate declaration: {name}"));
        }
        decls.push((name.into(), kind, function));
        Ok(())
    }

    fn finish(&mut self, name: String, arrow: bool) -> usize {
        self.emit(UNDEFINED);
        self.emit(Op::Return);
        let body = mem::take(&mut self.body);
        let index = self.functions.len();
        self.functions.push(Function {
            name,
            arrow,
            asynchronous: body.asynchronous,
            max_depth: body.max_depth,
            code: body.code,
        });
        index
    }

    fn function(&mut self, name: String, arrow: bool, asynchronous: bool) -> Parsed<usize> {
        let outer = mem::take(&mut self.body);
        self.body.asynchronous = asynchronous;
        self.scope();
        if self.eat("(") {
            let mut i = 0;
            while !self.eat(")") {
                let rest = self.eat("...");
                self.emit(if rest { Op::Rest(i) } else { Op::Argument(i) });
                self.pattern(Some(Binding::Let), !rest)?;
                i += 1;
                if rest || !self.eat(",") {
                    self.need(")")?;
                    break;
                }
            }
        } else if arrow {
            self.emit(Op::Argument(0));
            self.pattern(Some(Binding::Let), false)?;
        } else {
            return Err("expected function parameters".into());
        }
        if arrow {
            self.need("=>")?;
        }
        if self.eat("{") {
            if self.body.has_defaults {
                self.body.var_scope = self.enter();
            }
            while !self.eat("}") {
                self.statement()?;
            }
        } else if arrow {
            self.expr(2)?;
            self.emit(Op::Return);
        } else {
            return Err("expected function body".into());
        }
        let id = self.finish(name, arrow);
        self.body = outer;
        Ok(id)
    }

    fn default_value(&mut self) -> Parsed<()> {
        if self.eat("=") {
            self.body.has_defaults = true;
            self.emit(Op::Dup(0));
            let use_default = self.emit(Op::Branch(Test::Undefined, 0));
            let skip = self.emit(Op::Jump(0));
            self.patch(use_default);
            self.emit(Op::Pop);
            self.expr(2)?;
            self.patch(skip);
        }
        Ok(())
    }

    fn bind(&mut self, name: &str, kind: Option<Binding>) -> Parsed<()> {
        check_name(name)?;
        if let Some(kind) = kind {
            self.declare(name, kind, None)?;
            self.emit(Op::Init(name.into()));
        } else {
            self.emit(Op::Store(name.into()));
            self.emit(Op::Pop);
        }
        Ok(())
    }

    fn pattern(&mut self, kind: Option<Binding>, default: bool) -> Parsed<()> {
        self.nested()?;
        let start = self.pos;
        let end = self.after(start);
        if self.at("") {
            return Err("expected binding".into());
        }
        self.pos = end;
        if default {
            self.default_value()?;
        }
        let resume = self.pos;
        self.pos = start;
        if self.eat("[") {
            self.emit(Op::Iterable);
            let mut index = 0;
            while !self.eat("]") {
                if self.eat(",") {
                    index += 1;
                    continue;
                }
                self.emit(Op::Dup(0));
                if self.eat("...") {
                    self.emit(Op::ArrayRest(index));
                    self.pattern(kind, false)?;
                    self.need("]")?;
                    break;
                }
                self.key(&index.to_string());
                self.emit(Op::Get);
                self.pattern(kind, true)?;
                index += 1;
                if !self.eat(",") {
                    self.need("]")?;
                    break;
                }
            }
            self.emit(Op::Pop);
        } else if self.eat("{") {
            self.emit(Op::Unary("requireObject".into()));
            let mut keys = Vec::new();
            while !self.eat("}") {
                self.emit(Op::Dup(0));
                if self.eat("...") {
                    self.emit(Op::ObjectRest(keys));
                    self.pattern(kind, false)?;
                    self.need("}")?;
                    break;
                }
                let key = property(self.take()?)?;
                self.key(&key);
                self.emit(Op::Get);
                if self.eat(":") {
                    self.pattern(kind, true)?;
                } else {
                    self.default_value()?;
                    self.bind(&key, kind)?;
                }
                keys.push(key);
                if !self.eat(",") {
                    self.need("}")?;
                    break;
                }
            }
            self.emit(Op::Pop);
        } else {
            let name = self.take()?;
            self.bind(name, kind)?;
        }
        self.pos = resume;
        self.depth -= 1;
        Ok(())
    }

    fn declaration(&mut self, kind: Binding) -> Parsed<()> {
        loop {
            let start = self.pos;
            if self.at("") {
                return Err("expected binding".into());
            }
            self.pos = self.after(start);
            if self.eat("=") {
                self.expr(2)?;
            } else if kind == Binding::Const || self.pos != start + 1 {
                return Err("missing initializer".into());
            } else if kind == Binding::Var {
                let name = self.peek(start);
                check_name(name)?;
                self.declare(name, kind, None)?;
                if self.eat(",") {
                    continue;
                }
                break;
            } else {
                self.emit(UNDEFINED);
            }
            let resume = self.pos;
            self.pos = start;
            self.pattern(Some(kind), false)?;
            self.pos = resume;
            if !self.eat(",") {
                break;
            }
        }
        Ok(())
    }

    fn binding(&mut self) -> Option<Binding> {
        if self.eat("let") {
            Some(Binding::Let)
        } else if self.eat("const") {
            Some(Binding::Const)
        } else if self.eat("var") {
            Some(Binding::Var)
        } else {
            None
        }
    }

    fn block(&mut self) -> Parsed<()> {
        self.need("{")?;
        self.enter();
        while !self.eat("}") {
            self.statement()?;
        }
        self.leave();
        Ok(())
    }

    fn parens(&mut self) -> Parsed<()> {
        self.need("(")?;
        self.expr(1)?;
        self.need(")")
    }

    fn statement(&mut self) -> Parsed<()> {
        self.nested()?;
        self.emit(Op::Line(self.line()));
        if self.at("{") {
            self.block()?;
        } else if let Some(kind) = self.binding() {
            self.declaration(kind)?;
            self.semi()?;
        } else if self.at("function") || self.at("async") && self.peek(self.pos + 1) == "function" {
            let asynchronous = self.eat("async");
            self.need("function")?;
            let name = self.take()?;
            check_name(name)?;
            let id = self.function(String::new(), false, asynchronous)?;
            self.declare(name, Binding::Let, Some(id))?;
        } else if self.eat("if") {
            self.parens()?;
            let skip = self.emit(Op::Branch(Test::Falsy, 0));
            self.statement()?;
            if self.eat("else") {
                let end = self.emit(Op::Jump(0));
                self.patch(skip);
                self.statement()?;
                self.patch(end);
            } else {
                self.patch(skip);
            }
        } else if self.eat("while") {
            let start = self.ip();
            self.parens()?;
            let end = self.emit(Op::Branch(Test::Falsy, 0));
            self.begin_loop(true);
            self.statement()?;
            self.emit(Op::Jump(start));
            self.patch(end);
            self.end_loop(start);
        } else if self.eat("do") {
            let start = self.ip();
            self.begin_loop(true);
            self.statement()?;
            self.need("while")?;
            let test = self.ip();
            self.parens()?;
            self.emit(Op::Branch(Test::Truthy, start));
            self.eat(";");
            self.end_loop(test);
        } else if self.eat("for") {
            self.for_loop()?;
        } else if self.eat("switch") {
            self.switch()?;
        } else if self.at("continue") || self.at("break") {
            let next = self.take()? == "continue";
            let ip = self.ip();
            let label = self
                .body
                .loops
                .iter_mut()
                .rev()
                .find(|l| !next || l.continues.is_some())
                .ok_or("not inside a loop")?;
            if next {
                label.continues.as_mut().expect("loop").push(ip);
            } else {
                label.breaks.push(ip);
            }
            let op = Op::Break {
                target: 0,
                scopes: label.scopes,
                handlers: label.handlers,
            };
            self.emit(op);
            self.semi()?;
        } else if self.eat("try") {
            self.try_block()?;
        } else if self.eat("return") {
            if self.at(";") || self.at("}") || self.at("") || self.newline() {
                self.emit(UNDEFINED);
            } else {
                self.expr(1)?;
            }
            self.emit(Op::Return);
            self.semi()?;
        } else if self.eat("throw") {
            if self.newline() {
                return Err("newline after throw".into());
            }
            self.expr(1)?;
            self.emit(Op::Throw);
            self.semi()?;
        } else if !self.eat(";") {
            self.expr(1)?;
            self.emit(Op::Pop);
            self.semi()?;
        }
        self.depth -= 1;
        Ok(())
    }

    fn begin_loop(&mut self, iteration: bool) {
        self.body.loops.push(Loop {
            scopes: self.body.scopes.len() - 1,
            handlers: self.body.handlers,
            breaks: Vec::new(),
            continues: iteration.then(Vec::new),
        });
    }

    fn end_loop(&mut self, next: usize) {
        let label = self.body.loops.pop().expect("active loop");
        for ip in label.breaks {
            self.patch(ip);
        }
        for ip in label.continues.unwrap_or_default() {
            if let Op::Break { target, .. } = &mut self.body.code[ip] {
                *target = next;
            }
        }
    }

    fn for_loop(&mut self) -> Parsed<()> {
        self.need("(")?;
        self.enter();
        let kind = self.binding();
        let start = self.pos;
        let after = self.after(start);
        if matches!(self.peek(after), "of" | "in") {
            self.pos = after;
            let keys = self.take()? == "in";
            self.expr(1)?;
            self.need(")")?;
            let resume = self.pos;
            self.emit(if keys { Op::Keys } else { Op::Iterable });
            self.temporary("#values")?;
            self.emit(Op::Push(Value::Number(0.0)));
            self.temporary("#index")?;
            let test = self.ip();
            self.emit(Op::Load("#index".into()));
            self.emit(Op::Load("#values".into()));
            self.key("length");
            self.emit(Op::Get);
            self.emit(Op::Binary("<".into()));
            let end = self.emit(Op::Branch(Test::Falsy, 0));
            self.begin_loop(true);
            self.enter();
            self.emit(Op::Load("#values".into()));
            self.emit(Op::Update("#index".into(), 1, false));
            self.emit(Op::Get);
            self.pos = start;
            self.pattern(kind, false)?;
            self.pos = resume;
            self.statement()?;
            self.leave();
            self.emit(Op::Jump(test));
            self.patch(end);
            self.end_loop(test);
        } else {
            if let Some(kind) = kind {
                self.declaration(kind)?;
            } else if !self.at(";") {
                self.expr(1)?;
                self.emit(Op::Pop);
            }
            self.need(";")?;
            let test = self.ip();
            let end = if self.at(";") {
                None
            } else {
                self.expr(1)?;
                Some(self.emit(Op::Branch(Test::Falsy, 0)))
            };
            self.need(";")?;
            let body = self.emit(Op::Jump(0));
            let update = self.ip();
            if kind == Some(Binding::Let) {
                self.emit(Op::CopyScope);
            }
            if !self.at(")") {
                self.expr(1)?;
                self.emit(Op::Pop);
            }
            self.need(")")?;
            self.emit(Op::Jump(test));
            self.patch(body);
            self.begin_loop(true);
            self.statement()?;
            self.emit(Op::Jump(update));
            if let Some(end) = end {
                self.patch(end);
            }
            self.end_loop(update);
        }
        self.leave();
        Ok(())
    }

    fn temporary(&mut self, name: &str) -> Parsed<()> {
        self.declare(name, Binding::Let, None)?;
        self.emit(Op::Init(name.into()));
        Ok(())
    }

    fn switch(&mut self) -> Parsed<()> {
        self.parens()?;
        self.need("{")?;
        self.enter();
        self.temporary("#switch")?;
        self.begin_loop(false);
        let mut miss = None;
        let mut default = None;
        while !self.eat("}") {
            let fall = miss.map(|_| self.emit(Op::Jump(0)));
            if let Some(ip) = miss.take() {
                self.patch(ip);
            }
            if self.eat("case") {
                self.emit(Op::Load("#switch".into()));
                self.expr(1)?;
                self.emit(Op::Binary("===".into()));
                miss = Some(self.emit(Op::Branch(Test::Falsy, 0)));
            } else {
                self.need("default")?;
                if default.is_some() {
                    return Err("duplicate default".into());
                }
                miss = Some(self.emit(Op::Jump(0)));
                default = Some(self.ip());
            }
            self.need(":")?;
            if let Some(fall) = fall {
                self.patch(fall);
            }
            while !matches!(self.token(), "case" | "default" | "}") {
                self.statement()?;
            }
        }
        let done = self.emit(Op::Jump(0));
        if let Some(ip) = miss {
            self.patch(ip);
        }
        if let Some(ip) = default {
            self.emit(Op::Jump(ip));
        }
        self.patch(done);
        self.end_loop(0);
        self.leave();
        Ok(())
    }

    fn try_block(&mut self) -> Parsed<()> {
        let start = self.emit(Op::Try {
            catch: None,
            finally: None,
        });
        self.body.handlers += 1;
        self.block()?;
        let normal = self.emit(Op::ExitTry(0));
        let mut catch = None;
        let caught = if self.eat("catch") {
            catch = Some(self.ip());
            self.enter();
            if self.eat("(") {
                self.pattern(Some(Binding::Let), false)?;
                self.need(")")?;
            } else {
                self.emit(Op::Pop);
            }
            self.block()?;
            self.leave();
            Some(self.emit(Op::ExitTry(0)))
        } else {
            None
        };
        let finally = if self.eat("finally") {
            let ip = self.ip();
            self.block()?;
            self.emit(Op::EndFinally);
            Some(ip)
        } else {
            None
        };
        if catch.is_none() && finally.is_none() {
            return Err("expected catch or finally".into());
        }
        self.body.handlers -= 1;
        self.body.code[start] = Op::Try { catch, finally };
        self.patch(normal);
        if let Some(i) = caught {
            self.patch(i);
        }
        Ok(())
    }
}
