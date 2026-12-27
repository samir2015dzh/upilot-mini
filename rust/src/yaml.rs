//! 按 PyYAML（YAML 1.1）的规则读写配置。
//!
//! 现成的 Rust YAML 库都按 1.2 解析：`enabled: yes` 会变成文字 "yes"、`010` 会变成 10。
//! 老用户的 config.yaml 是给 PyYAML 写的，换版后同一份文件必须读出同样的值，
//! 所以这里只借用事件解析器，标量类型自己按 PyYAML 的正则判定。

use std::collections::HashMap;
use std::sync::LazyLock;

use fancy_regex::Regex;
use saphyr_parser::{Event, Parser, ScalarStyle, Tag};

use crate::value::{Map, Value};

static FLOAT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:[-+]?[0-9][0-9_]*\.[0-9_]*(?:[eE][-+][0-9]+)?|\.[0-9][0-9_]*(?:[eE][-+][0-9]+)?|[-+]?[0-9][0-9_]*(?::[0-5]?[0-9])+\.[0-9_]*|[-+]?\.(?:inf|Inf|INF)|\.(?:nan|NaN|NAN))$",
    )
    .unwrap()
});
static INT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:[-+]?0b[0-1_]+|[-+]?0[0-7_]+|[-+]?(?:0|[1-9][0-9_]*)|[-+]?0x[0-9a-fA-F_]+|[-+]?[1-9][0-9_]*(?::[0-5]?[0-9])+)$",
    )
    .unwrap()
});

/// 读单个文档。空文件返回 Null；语法错误、多个文档都返回说明文字。
pub fn parse(text: &str) -> Result<Value, String> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut b = Builder {
        parser: Parser::new_from_str(text),
        anchors: HashMap::new(),
    };
    let mut doc = None;
    loop {
        match b.next()? {
            Event::StreamEnd => return Ok(doc.unwrap_or(Value::Null)),
            Event::DocumentStart(_) => {
                if doc.is_some() {
                    return Err("文件里有多个 YAML 文档（多余的 ---），只能有一个".into());
                }
                let ev = b.next()?;
                doc = Some(b.node(ev)?);
            }
            _ => {}
        }
    }
}

struct Builder<'a> {
    parser: Parser<'a, saphyr_parser::StrInput<'a>>,
    anchors: HashMap<usize, Value>,
}

impl<'a> Builder<'a> {
    fn next(&mut self) -> Result<Event<'a>, String> {
        match self.parser.next_event() {
            Some(Ok((ev, _))) => Ok(ev),
            Some(Err(e)) => Err(e.to_string()),
            None => Ok(Event::StreamEnd),
        }
    }

    fn node(&mut self, ev: Event<'a>) -> Result<Value, String> {
        let (anchor, value) = match ev {
            Event::Alias(id) => {
                return self
                    .anchors
                    .get(&id)
                    .cloned()
                    .ok_or_else(|| "引用了还没定义完的锚点".to_string());
            }
            Event::Scalar(text, style, anchor, tag) => {
                (anchor, scalar(&text, style, tag.as_deref())?)
            }
            Event::SequenceStart(anchor, _) => {
                let mut items = Vec::new();
                loop {
                    match self.next()? {
                        Event::SequenceEnd => break,
                        ev => items.push(self.node(ev)?),
                    }
                }
                (anchor, Value::List(items))
            }
            Event::MappingStart(anchor, _) => (anchor, Value::Map(self.mapping()?)),
            other => return Err(format!("不认识的 YAML 结构：{other:?}")),
        };
        if anchor != 0 {
            self.anchors.insert(anchor, value.clone());
        }
        Ok(value)
    }

    fn mapping(&mut self) -> Result<Map, String> {
        let mut own = Map::default();
        let mut merged: Vec<Map> = Vec::new();
        loop {
            let key = match self.next()? {
                Event::MappingEnd => break,
                Event::Scalar(t, ScalarStyle::Plain, _, None) if t == "<<" => {
                    let ev = self.next()?;
                    match self.node(ev)? {
                        Value::Map(m) => merged.push(m),
                        // 列表里靠前的优先，所以倒着并入
                        Value::List(l) => {
                            for v in l.into_iter().rev() {
                                match v {
                                    Value::Map(m) => merged.push(m),
                                    _ => return Err("<< 后面应该是一组键值".into()),
                                }
                            }
                        }
                        _ => return Err("<< 后面应该是一组键值".into()),
                    }
                    continue;
                }
                ev => self.node(ev)?,
            };
            if matches!(key, Value::List(_) | Value::Map(_)) {
                return Err("键不能是列表或键值表".into());
            }
            let ev = self.next()?;
            let value = self.node(ev)?;
            own.insert(key.to_string(), value);
        }
        if merged.is_empty() {
            return Ok(own);
        }
        let mut out = Map::default();
        for (k, v) in merged.into_iter().flat_map(|m| m.0).chain(own.0) {
            out.insert(k, v);
        }
        Ok(out)
    }
}

fn scalar(text: &str, style: ScalarStyle, tag: Option<&Tag>) -> Result<Value, String> {
    if let Some(tag) = tag {
        if tag.handle == "tag:yaml.org,2002:" {
            return match tag.suffix.as_str() {
                "str" => Ok(Value::Str(text.into())),
                "int" | "float" | "bool" | "null" => Ok(resolve_plain(text)),
                other => Err(format!("不支持的标签 !!{other}")),
            };
        }
        if !(tag.handle.is_empty() && tag.suffix == "!") {
            return Err(format!("不支持的标签 {}{}", tag.handle, tag.suffix));
        }
        return Ok(Value::Str(text.into()));
    }
    Ok(match style {
        ScalarStyle::Plain => resolve_plain(text),
        _ => Value::Str(text.into()),
    })
}

fn resolve_plain(s: &str) -> Value {
    match s {
        "" | "~" | "null" | "Null" | "NULL" => return Value::Null,
        "yes" | "Yes" | "YES" | "true" | "True" | "TRUE" | "on" | "On" | "ON" => {
            return Value::Bool(true);
        }
        "no" | "No" | "NO" | "false" | "False" | "FALSE" | "off" | "Off" | "OFF" => {
            return Value::Bool(false);
        }
        _ => {}
    }
    if FLOAT.is_match(s).unwrap_or(false) {
        return parse_float(s).map_or_else(|| Value::Str(s.into()), Value::Float);
    }
    if INT.is_match(s).unwrap_or(false) {
        return parse_int(s);
    }
    Value::Str(s.into())
}

/// 写成 PyYAML 能原样读回来的 YAML，排版也与它的默认样式相同。
pub fn dump(m: &Map) -> String {
    let mut out = String::new();
    dump_map(&mut out, m, 0);
    out
}

fn dump_map(out: &mut String, m: &Map, indent: usize) {
    for (k, v) in &m.0 {
        *out += &format!("{:indent$}{}:", "", quoted(k));
        match v {
            Value::Map(m) if !m.0.is_empty() => {
                out.push('\n');
                dump_map(out, m, indent + 2);
            }
            Value::List(l) if !l.is_empty() => {
                out.push('\n');
                dump_list(out, l, indent);
            }
            v => *out += &format!(" {}\n", flat(v)),
        }
    }
}

fn dump_list(out: &mut String, items: &[Value], indent: usize) {
    for v in items {
        // 第一行接在「- 」后面，其余各行缩进两格
        let mut inner = String::new();
        match v {
            Value::Map(m) if !m.0.is_empty() => dump_map(&mut inner, m, indent + 2),
            Value::List(l) if !l.is_empty() => dump_list(&mut inner, l, indent + 2),
            v => inner = format!("{}\n", flat(v)),
        }
        *out += &format!("{:indent$}- {}", "", inner.trim_start_matches(' '));
    }
}

/// 一行写得下的值。
fn flat(v: &Value) -> String {
    match v {
        Value::Null => "null".into(),
        Value::Bool(b) => b.to_string(),
        Value::Int(i) => i.to_string(),
        Value::Float(f) if f.is_nan() => ".nan".into(),
        Value::Float(f) if f.is_infinite() => if *f > 0.0 { ".inf" } else { "-.inf" }.into(),
        Value::Float(_) => {
            let s = v.py_repr();
            // YAML 1.1 的浮点数必须带小数点，1e+16 会被当成文字
            if s.contains('.') {
                s
            } else {
                s.replacen('e', ".0e", 1)
            }
        }
        Value::Str(s) => quoted(s),
        Value::List(_) => "[]".into(),
        Value::Map(_) => "{}".into(),
    }
}

/// 只有确定不会被认成别的东西时才不加引号。
fn quoted(s: &str) -> String {
    static DATE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\d{4}-\d").unwrap());
    let safe = |c: char| c.is_alphanumeric() || " /._-+".contains(c);
    let plain = s.starts_with(|c: char| c.is_alphanumeric() || "/._".contains(c))
        && s.chars().all(safe)
        && s.contains(char::is_alphanumeric)
        && !s.starts_with("...")
        && !s.ends_with(' ')
        && !DATE.is_match(s).unwrap_or(true)
        && matches!(resolve_plain(s), Value::Str(_));
    if plain {
        return s.into();
    }
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out += "\\\"",
            '\\' => out += "\\\\",
            '\n' => out += "\\n",
            '\t' => out += "\\t",
            '\0'..=' ' | '\u{7f}'..='\u{a0}' if c != ' ' => out += &format!("\\x{:02x}", c as u32),
            '\u{2028}' | '\u{2029}' | '\u{feff}' | '\u{fffe}' | '\u{ffff}' => {
                out += &format!("\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn split_sign(s: &str) -> (f64, &str) {
    match s.as_bytes().first() {
        Some(b'-') => (-1.0, &s[1..]),
        Some(b'+') => (1.0, &s[1..]),
        _ => (1.0, s),
    }
}

fn parse_float(s: &str) -> Option<f64> {
    let s = s.replace('_', "").to_lowercase();
    let (sign, body) = split_sign(&s);
    let v = match body {
        ".inf" => f64::INFINITY,
        ".nan" => f64::NAN,
        _ if body.contains(':') => sexagesimal(body)?,
        _ => body.parse().ok()?,
    };
    Some(sign * v)
}

/// `1:30` 是 60 进制的 90（YAML 1.1 的老规矩）。
fn sexagesimal(body: &str) -> Option<f64> {
    body.split(':')
        .try_fold(0.0, |acc, p| Some(acc * 60.0 + p.parse::<f64>().ok()?))
}

fn parse_int(s: &str) -> Value {
    let clean = s.replace('_', "");
    let (sign, body) = split_sign(&clean);
    let parsed = if let Some(b) = body.strip_prefix("0b") {
        i64::from_str_radix(b, 2).ok()
    } else if let Some(h) = body.strip_prefix("0x") {
        i64::from_str_radix(h, 16).ok()
    } else if body.contains(':') {
        sexagesimal(body).map(|v| v as i64)
    } else if body.len() > 1 && body.starts_with('0') {
        i64::from_str_radix(body, 8).ok()
    } else {
        body.parse().ok()
    };
    match parsed {
        Some(v) if sign < 0.0 => Value::Int(-v),
        Some(v) => Value::Int(v),
        // 超出 i64 的整数在配置里没有意义，按浮点保留大小即可
        None => body
            .parse::<f64>()
            .map_or_else(|_| Value::Str(s.into()), |v| Value::Float(sign * v)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repr(s: &str) -> String {
        parse(s).map_or_else(|e| format!("ERR {e}"), |v| v.py_repr())
    }

    #[test]
    fn yaml_1_1_scalars() {
        assert_eq!(repr("[yes, No, on, OFF]"), "[True, False, True, False]");
        assert_eq!(repr("['yes', \"on\", y, n]"), "['yes', 'on', 'y', 'n']");
        assert_eq!(
            repr("[010, 0x1F, 0b11, 1_000, 1:30]"),
            "[8, 31, 3, 1000, 90]"
        );
        assert_eq!(
            repr("[1e3, 1.5, .5, 1.0e+3, .inf]"),
            "['1e3', 1.5, 0.5, 1000.0, inf]"
        );
        assert_eq!(repr("[~, null, '', ]"), "[None, None, '']");
    }

    #[test]
    fn structure() {
        assert_eq!(repr(""), "None");
        assert_eq!(repr("a: 1\na: 2\n"), "{'a': 2}");
        assert_eq!(
            repr("b: &x {p: 1, q: 2}\nc: {<<: *x, q: 3}\n"),
            "{'b': {'p': 1, 'q': 2}, 'c': {'p': 1, 'q': 3}}"
        );
        assert!(repr("a: 1\n---\nb: 2\n").starts_with("ERR"));
        assert!(repr("a: [1, 2\n").starts_with("ERR"));
        assert!(repr("a: !!python/object:os.system x\n").starts_with("ERR"));
    }
}
