//! Token boundaries and matching delimiters. A template substitution is a pair of delimiters.
use crate::compile::Parsed;

#[derive(Clone, Copy)]
pub struct Token<'a> {
    pub text: &'a str,
    pub line: usize,
    pub end: usize,
    pub close: usize,
}

#[expect(
    clippy::cognitive_complexity,
    reason = "token classification and delimiter tracking are one pass"
)]
pub fn tokens(mut source: &str) -> Parsed<Vec<Token<'_>>> {
    if source.len() > 128 * 1024 {
        return Err("source too large".into());
    }
    let mut out: Vec<Token<'_>> = Vec::new();
    let mut opens = Vec::new();
    let mut line = 1;
    let mut operand = true;
    while let Some(c) = source.chars().next() {
        let start = source;
        source = &source[c.len_utf8()..];
        if c.is_whitespace() || c == '\u{feff}' {
            line += usize::from(
                matches!(c, '\n' | '\u{2028}' | '\u{2029}')
                    || c == '\r' && !source.starts_with('\n'),
            );
            continue;
        }
        if start.starts_with("//") {
            source =
                source.trim_start_matches(|c| !matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}'));
            continue;
        }
        if let Some(comment) = start.strip_prefix("/*") {
            let (before, after) = comment.split_once("*/").ok_or("unfinished comment")?;
            line += before.matches('\n').count();
            source = after;
            continue;
        }
        if out.len() >= 16384 {
            return Err("too many tokens".into());
        }
        let mut template = c == '`';
        if matches!(c, ')' | '}' | ']') {
            let (index, close, substitution) = opens.pop().ok_or("unexpected closing delimiter")?;
            if c != close {
                return Err(format!("mismatched {c} on line {line}"));
            }
            template = substitution;
            let i = out.len();
            let open: &mut Token<'_> = &mut out[index];
            open.close = i;
        }
        let mut next = false;
        if template || matches!(c, '\'' | '"') || c == '/' && operand {
            let delim = if template { '`' } else { c };
            let mut class = false;
            loop {
                let ch = take(&mut source)?;
                if ch == delim && !class {
                    break;
                }
                if ch == '\\' {
                    take(&mut source)?;
                } else if ch == '$' && template && source.starts_with('{') {
                    take(&mut source)?;
                    next = true;
                    opens.push((out.len(), '}', true));
                    break;
                } else if !template && matches!(ch, '\n' | '\r') {
                    return Err(format!("unterminated literal on line {line}"));
                } else if c == '/' && matches!(ch, '[' | ']') {
                    class = ch == '[';
                }
            }
            if c == '/' {
                source = source.trim_start_matches(|x: char| x.is_ascii_alphabetic());
            }
        } else if identifier(c) {
            source = source.trim_start_matches(|x: char| identifier(x) || x.is_ascii_digit());
            next = matches!(
                &start[..start.len() - source.len()],
                "return" | "throw" | "typeof" | "delete" | "void" | "await" | "case" | "in" | "of"
            );
        } else if c.is_ascii_digit() || c == '.' && source.starts_with(|x: char| x.is_ascii_digit())
        {
            if c == '0' && source.starts_with(['x', 'X', 'b', 'B', 'o', 'O']) {
                source = source.trim_start_matches(|x: char| x.is_ascii_alphanumeric() || x == '_');
            } else {
                let digit = |x: char| x.is_ascii_digit() || x == '_';
                source = source.trim_start_matches(digit);
                if c != '.'
                    && let Some(rest) = source.strip_prefix('.')
                {
                    source = rest.trim_start_matches(digit);
                }
                if let Some(rest) = source.strip_prefix(['e', 'E']) {
                    source = rest
                        .strip_prefix(['+', '-'])
                        .unwrap_or(rest)
                        .trim_start_matches(digit);
                }
            }
        } else {
            if let Some(close) = match c {
                '(' => Some(')'),
                '{' => Some('}'),
                '[' => Some(']'),
                _ => None,
            } {
                opens.push((out.len(), close, false));
            }
            next = !matches!(c, ')' | '}' | ']');
            for op in [
                ">>>=", "===", "!==", "**=", "&&=", "||=", "??=", "<<=", ">>=", ">>>", "...", "=>",
                "?.", "??", "++", "--", "==", "!=", "<=", ">=", "**", "&&", "||", "<<", ">>", "+=",
                "-=", "*=", "/=", "%=", "^=", "|=", "&=",
            ] {
                if let Some(rest) = start.strip_prefix(op) {
                    source = rest;
                    if matches!(op, "++" | "--") {
                        next = operand;
                    }
                    break;
                }
            }
        }
        if opens.len() > 64 {
            return Err("nesting limit exceeded".into());
        }
        let text = &start[..start.len() - source.len()];
        let end = line + text.matches('\n').count();
        out.push(Token {
            text,
            line,
            end,
            close: out.len(),
        });
        operand = next;
        line = end;
    }
    if !opens.is_empty() {
        return Err("unclosed delimiter".into());
    }
    out.push(Token {
        text: "",
        line,
        end: line,
        close: out.len(),
    });
    Ok(out)
}

fn take(source: &mut &str) -> Parsed<char> {
    let c = source.chars().next().ok_or("unterminated literal")?;
    *source = &source[c.len_utf8()..];
    Ok(c)
}

pub fn identifier(c: char) -> bool {
    c == '_' || c == '$' || c.is_alphabetic()
}

pub fn decode(mut text: &str) -> Parsed<String> {
    let mut out = String::new();
    while !text.is_empty() {
        let c = take(&mut text)?;
        if c != '\\' {
            out.push(c);
            continue;
        }
        out.push(match take(&mut text)? {
            'n' => '\n',
            't' => '\t',
            'r' => '\r',
            'b' => '\x08',
            'f' => '\x0c',
            'v' => '\x0b',
            '\n' => continue,
            '0' if !text.starts_with(|x: char| x.is_ascii_digit()) => '\0',
            '0'..='9' => return Err("legacy escapes are not supported".into()),
            c @ ('x' | 'u') => {
                let digits = if c == 'u' && text.starts_with('{') {
                    let (digits, rest) = text[1..].split_once('}').ok_or("invalid escape")?;
                    text = rest;
                    digits
                } else {
                    let (digits, rest) = text
                        .split_at_checked(if c == 'x' { 2 } else { 4 })
                        .ok_or("invalid escape")?;
                    text = rest;
                    digits
                };
                let code = u32::from_str_radix(digits, 16).map_err(|_| "invalid escape")?;
                char::from_u32(code).ok_or("invalid Unicode scalar")?
            }
            other => other,
        });
    }
    Ok(out)
}
