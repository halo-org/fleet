use super::{arg, number};
use crate::{Fault, Kind, MAX_ITEMS, MAX_STRING, Machine, Value, VmResult};
use regex_lite::{Regex, RegexBuilder};

fn compile(pattern: &str, flags: &str) -> VmResult<Regex> {
    if pattern.len() > 512
        || flags.len() > 5
        || flags
            .chars()
            .any(|c| !"gimsu".contains(c) || flags.matches(c).count() > 1)
        || pattern.contains(['{', '}'])
        || pattern.contains("(?")
        || ["+)", "*)", "?)"]
            .iter()
            .any(|p| pattern.contains(&format!("{p}+")) || pattern.contains(&format!("{p}*")))
    {
        return Err(Fault::Exception(
            "SyntaxError",
            "unsupported regular expression".into(),
        ));
    }
    RegexBuilder::new(&pattern.replace("\\/", "/"))
        .nest_limit(12)
        .size_limit(64 * 1024)
        .case_insensitive(flags.contains('i'))
        .multi_line(flags.contains('m'))
        .dot_matches_new_line(flags.contains('s'))
        .build()
        .map_err(|e| Fault::Exception("SyntaxError", e.to_string()))
}

impl Machine<'_> {
    pub(crate) fn regex(&mut self, pattern: String, flags: String) -> VmResult<Value> {
        self.charge(pattern.len() * 16 + 256)?;
        compile(&pattern, &flags)?;
        self.reserve(pattern.len())?;
        self.alloc(Kind::Regex(pattern, flags))
    }

    pub(super) fn string_method(
        &mut self,
        name: &str,
        this: &Value,
        args: &[Value],
    ) -> VmResult<Value> {
        let a = arg(args, 0);
        let b = arg(args, 1);
        if matches!(name, "String.fromCharCode" | "String.fromCodePoint") {
            let mut data = Vec::new();
            for v in args {
                let n = self.number(v)?;
                if name == "String.fromCharCode" {
                    data.push(crate::data::integer(n) as u16);
                } else {
                    let c = char::from_u32(n as u32)
                        .ok_or_else(|| Fault::range("invalid code point"))?;
                    data.extend_from_slice(c.encode_utf16(&mut [0; 2]));
                }
            }
            return Ok(Value::String(data.into()));
        }
        if name.starts_with("RegExp.") {
            let text = self.text(a)?;
            return self.match_text(name, &text, this, b);
        }
        if matches!(
            name,
            "String.charAt" | "String.at" | "String.charCodeAt" | "String.codePointAt"
        ) {
            let data = match this {
                Value::String(s) => s.clone(),
                _ => self.text(this)?.encode_utf16().collect(),
            };
            let mut i = self.number(a)?.trunc();
            if i < 0.0 && name == "String.at" {
                i += data.len() as f64;
            }
            if data.is_empty() || i < 0.0 || i >= data.len() as f64 {
                return Ok(match name {
                    "String.charAt" => Value::from(""),
                    "String.charCodeAt" => Value::Number(f64::NAN),
                    _ => Value::Undefined,
                });
            }
            let tail = &data[i as usize..];
            let unit = tail[0];
            return Ok(match name {
                "String.charCodeAt" => Value::Number(f64::from(unit)),
                "String.codePointAt" => {
                    let c = char::decode_utf16(tail.iter().copied())
                        .next()
                        .and_then(Result::ok)
                        .map_or_else(|| u32::from(unit), u32::from);
                    Value::Number(f64::from(c))
                }
                _ => Value::unit(unit),
            });
        }
        let text = self.text(this)?;
        if matches!(
            name,
            "String.replace" | "String.replaceAll" | "String.search" | "String.match"
        ) || name == "String.split" && matches!(self.kind(a), Some(Kind::Regex(..)))
        {
            return self.match_text(name, &text, a, b);
        }
        let out = match name {
            "String.trim" => text.trim().into(),
            "String.trimStart" => text.trim_start().into(),
            "String.trimEnd" => text.trim_end().into(),
            "String.toLowerCase" => text.to_lowercase(),
            "String.toUpperCase" => text.to_uppercase(),
            "String.repeat" => {
                let n = self.number(a)?.trunc();
                if n < 0.0 || n.is_infinite() {
                    return Err(Fault::range("invalid count"));
                }
                let size = text.len().saturating_mul(n as usize);
                if size > MAX_STRING {
                    return Err(Fault::Memory);
                }
                self.charge(size)?;
                if text.is_empty() {
                    String::new()
                } else {
                    text.repeat(n as usize)
                }
            }
            "String.concat" => {
                let mut s = text;
                for arg in args {
                    s += &self.text(arg)?;
                    if s.len() > MAX_STRING {
                        return Err(Fault::Memory);
                    }
                }
                s
            }
            "String.padStart" | "String.padEnd" => {
                let len = self.number(a)? as usize;
                if len > MAX_STRING {
                    return Err(Fault::Memory);
                }
                self.charge(len)?;
                let fill = if b == &Value::Undefined {
                    " ".into()
                } else {
                    self.text(b)?
                };
                let n = len.saturating_sub(text.encode_utf16().count());
                let pad = fill.encode_utf16().cycle().take(n).collect::<Vec<_>>();
                let Ok(pad) = String::from_utf16(&pad) else {
                    return Ok(Value::Invalid);
                };
                if name == "String.padStart" {
                    pad + &text
                } else {
                    text + &pad
                }
            }
            "String.split" => {
                let limit = self.split_limit(b)?;
                if a == &Value::Undefined {
                    return self.array(vec![Value::from(text)].into_iter().take(limit).collect());
                }
                let sep = self.text(a)?;
                let parts = if sep.is_empty() {
                    text.encode_utf16().take(limit).map(Value::unit).collect()
                } else {
                    text.split(&sep).take(limit).map(Value::from).collect()
                };
                return self.array(parts);
            }
            "String.slice" | "String.substring" => {
                let data = text.encode_utf16().collect::<Vec<_>>();
                let len = data.len();
                let (start, end) = if name == "String.slice" {
                    let i = self.offset(a, len, 0)?;
                    (i, self.offset(b, len, len)?.max(i))
                } else {
                    let i = (self.number(a)? as usize).min(len);
                    let j = if b == &Value::Undefined {
                        len
                    } else {
                        (self.number(b)? as usize).min(len)
                    };
                    (i.min(j), i.max(j))
                };
                return Ok(Value::String(data[start..end].into()));
            }
            _ => {
                if matches!(self.kind(a), Some(Kind::Regex(..))) {
                    return Err(Fault::type_error("expected a string"));
                }
                let needle = self.text(a)?;
                let len = text.encode_utf16().count();
                let pos = if b == &Value::Undefined
                    && matches!(name, "String.lastIndexOf" | "String.endsWith")
                {
                    len
                } else {
                    (self.number(b)? as usize).min(len)
                };
                let data = text.encode_utf16().collect::<Vec<_>>();
                let pattern = needle.encode_utf16().collect::<Vec<_>>();
                return Ok(match name {
                    "String.startsWith" => Value::Bool(data[pos..].starts_with(&pattern)),
                    "String.endsWith" => Value::Bool(data[..pos].ends_with(&pattern)),
                    "String.localeCompare" => Value::Number(f64::from(data.cmp(&pattern) as i8)),
                    _ => {
                        let found = if pattern.is_empty() {
                            Some(pos)
                        } else {
                            self.charge(len.saturating_mul(pattern.len()))?;
                            if name == "String.lastIndexOf" {
                                data[..len.min(pos + pattern.len())]
                                    .windows(pattern.len())
                                    .rposition(|v| v == pattern)
                            } else {
                                data[pos..]
                                    .windows(pattern.len())
                                    .position(|v| v == pattern)
                                    .map(|i| i + pos)
                            }
                        };
                        if name == "String.includes" {
                            Value::Bool(found.is_some())
                        } else {
                            found.map_or_else(|| Value::Number(-1.0), number)
                        }
                    }
                });
            }
        };
        self.checked_string(out)
    }

    fn split_limit(&mut self, b: &Value) -> VmResult<usize> {
        Ok(if b == &Value::Undefined {
            MAX_ITEMS + 1
        } else {
            (crate::data::integer(self.number(b)?) as usize).min(MAX_ITEMS + 1)
        })
    }

    fn match_text(
        &mut self,
        name: &str,
        text: &str,
        pattern: &Value,
        b: &Value,
    ) -> VmResult<Value> {
        let replace = matches!(name, "String.replace" | "String.replaceAll");
        let (source, flags) = if let Some(Kind::Regex(p, f)) = self.kind(pattern) {
            (p.clone(), f.clone())
        } else {
            let s = self.text(pattern)?;
            if replace {
                let mut escaped = String::new();
                for c in s.chars() {
                    if "^$.|*+?()[]\\".contains(c) {
                        escaped.push('\\');
                    }
                    escaped.push(c);
                }
                (
                    escaped,
                    if name == "String.replaceAll" {
                        "g".into()
                    } else {
                        String::new()
                    },
                )
            } else {
                (s, String::new())
            }
        };
        let global = flags.contains('g');
        self.charge((source.len() + 1).saturating_mul(text.len() + 256))?;
        let re = compile(&source, &flags)?;
        if name == "RegExp.test" && !global {
            return Ok(Value::Bool(re.is_match(text)));
        }
        if name == "String.search" {
            return Ok(re.find(text).map_or_else(
                || Value::Number(-1.0),
                |m| number(text[..m.start()].encode_utf16().count()),
            ));
        }
        if name.starts_with("RegExp.") && global {
            return Err(Fault::type_error(
                "stateful regex methods are not supported",
            ));
        }
        if name == "String.match" && !global || name == "RegExp.exec" {
            let Some(captures) = re.captures(text) else {
                return Ok(Value::Null);
            };
            let index = captures.get(0).ok_or(Fault::Invalid)?.start();
            let items = captures
                .iter()
                .map(|m| m.map(|s| Value::from(s.as_str())).unwrap_or_default())
                .collect();
            let obj = self.array(items)?;
            self.set(&obj, "index", number(text[..index].encode_utf16().count()))?;
            self.set(&obj, "input", Value::from(text))?;
            return Ok(obj);
        }
        if name == "String.replaceAll" && !global || replace && self.callable(b) {
            return Err(Fault::type_error(
                "unsupported replacement or missing g flag",
            ));
        }
        let replacement = if replace {
            self.text(b)?
        } else {
            String::new()
        };
        if replacement.contains('$') {
            return Err(Fault::type_error("replacement patterns are not supported"));
        }
        if name == "String.split" && (re.captures_len() > 1 || re.is_match("")) {
            return Err(Fault::type_error(
                "split needs a nonempty pattern without captures",
            ));
        }
        let limit = if name == "String.split" {
            self.split_limit(b)?
        } else {
            MAX_ITEMS + 1
        };
        let mut out = String::new();
        let mut items = vec![];
        let mut end = 0;
        for m in re.find_iter(text) {
            self.charge((text.len() - end).saturating_mul(source.len() + 1))?;
            if replace {
                out += &text[end..m.start()];
                out += &replacement;
                if out.len() > MAX_STRING {
                    return Err(Fault::Memory);
                }
            } else if items.len() < limit {
                items.push(Value::from(if name == "String.split" {
                    &text[end..m.start()]
                } else {
                    m.as_str()
                }));
            } else {
                break;
            }
            end = m.end();
            if replace && !global {
                break;
            }
        }
        if replace {
            out += &text[end..];
            return self.checked_string(out);
        }
        if name == "String.split" && items.len() < limit {
            items.push(Value::from(&text[end..]));
        }
        if items.is_empty() && name == "String.match" {
            Ok(Value::Null)
        } else {
            self.array(items)
        }
    }
}
