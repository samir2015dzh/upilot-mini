//! 读写配置用的 YAML。
//!
//! 现成的 Rust 库都按 YAML 1.2 解析，`enabled: yes` 会变成文字；老用户的配置是照 1.1 写的，
//! 所以只借用事件解析器，自己判定类型。

use std::collections::HashMap;

use saphyr_parser::{Event, Parser, ScalarStyle, StrInput};

use crate::value::{Map, Value};

type Result<T> = std::result::Result<T, String>;

/// 读单个文档。空文件返回 Null；语法错误、多个文档都返回说明文字。
pub fn parse(text: &str) -> Result<Value> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut b = Builder {
        parser: Parser::new_from_str(text),
        anchors: HashMap::new(),
    };
    let mut doc = None;
    loop {
        match b.next()? {
            Event::StreamEnd => return Ok(doc.unwrap_or(Value::Null)),
            Event::DocumentStart(_) if doc.is_some() => {
                return Err("文件里有多个 YAML 文档（多余的 ---），只能有一个".into());
            }
            Event::DocumentStart(_) => doc = Some(b.value()?),
            _ => {}
        }
    }
}

struct Builder<'a> {
    parser: Parser<'a, StrInput<'a>>,
    anchors: HashMap<usize, Value>,
}

impl<'a> Builder<'a> {
    fn next(&mut self) -> Result<Event<'a>> {
        match self.parser.next_event() {
            Some(Ok((ev, _))) => Ok(ev),
            Some(Err(e)) => Err(e.to_string()),
            None => Ok(Event::StreamEnd),
        }
    }

    fn value(&mut self) -> Result<Value> {
        let ev = self.next()?;
        self.node(ev)
    }

    fn node(&mut self, ev: Event<'a>) -> Result<Value> {
        let (anchor, value) = match ev {
            Event::Alias(id) => {
                let known = self.anchors.get(&id).cloned();
                return known.ok_or_else(|| "引用了还没定义完的锚点".into());
            }
            Event::Scalar(text, style, anchor, tag) => {
                let plain = tag.map_or(style == ScalarStyle::Plain, |t| t.suffix != "str");
                let value = if plain { scalar(&text) } else { text.into() };
                (anchor, value)
            }
            Event::SequenceStart(anchor, _) => {
                let mut items = Vec::new();
                loop {
                    match self.next()? {
                        Event::SequenceEnd => break (anchor, items.into()),
                        ev => items.push(self.node(ev)?),
                    }
                }
            }
            Event::MappingStart(anchor, _) => (anchor, self.mapping()?.into()),
            other => return Err(format!("不认识的 YAML 结构：{other:?}")),
        };
        if anchor != 0 {
            self.anchors.insert(anchor, value.clone());
        }
        Ok(value)
    }

    fn mapping(&mut self) -> Result<Map> {
        let (mut out, mut merged) = (Map::new(), Vec::new());
        loop {
            // 键一律当文字：YAML 1.1 会把不带引号的 `on:` 读成布尔值
            let key = match self.next()? {
                Event::MappingEnd => break,
                Event::Scalar(text, ..) => text.into_owned(),
                _ => return Err("键只能是文字".into()),
            };
            match (key.as_str(), self.value()?) {
                ("<<", Value::Array(l)) => merged.extend(l),
                ("<<", v) => merged.push(v),
                (_, v) => drop(out.insert(key, v)),
            }
        }
        for m in merged {
            let Value::Object(m) = m else {
                return Err("<< 后面应该是一组键值".into());
            };
            for (k, v) in m {
                out.entry(k).or_insert(v);
            }
        }
        Ok(out)
    }
}

/// 不带引号的内容是什么类型。
fn scalar(s: &str) -> Value {
    match s.to_lowercase().as_str() {
        "" | "~" | "null" => return Value::Null,
        "yes" | "true" | "on" => return true.into(),
        "no" | "false" | "off" => return false.into(),
        _ => {}
    }
    let digits = s.strip_prefix(['-', '+']).unwrap_or(s);
    let mut chars = digits.chars();
    // 0 开头的多半是编号或密码，当数字会丢掉前面的 0
    let number = chars.next().is_some_and(|c| c.is_ascii_digit())
        && chars.all(|c| c.is_ascii_digit() || "._eE+-".contains(c))
        && (!digits.starts_with('0') || digits == "0" || digits.starts_with("0."));
    let clean = s.replace('_', "");
    match (number, clean.parse::<i64>(), clean.parse::<f64>()) {
        (true, Ok(i), _) => i.into(),
        (true, _, Ok(f)) if f.is_finite() => f.into(),
        _ => s.into(),
    }
}

pub fn dump(m: &Map) -> String {
    let mut out = String::new();
    dump_map(&mut out, m, 0);
    out
}

fn dump_map(out: &mut String, m: &Map, indent: usize) {
    for (k, v) in m {
        let word = k.bytes().all(|b| b.is_ascii_alphabetic() || b == b'_');
        let key = match word && scalar(k).is_string() {
            true => k.clone(),
            false => quoted(&k.as_str().into()),
        };
        *out += &format!("{:indent$}{key}:", "");
        match v {
            Value::Object(m) if !m.is_empty() => {
                out.push('\n');
                dump_map(out, m, indent + 2);
            }
            Value::Array(l) if l.iter().any(Value::is_object) => {
                out.push('\n');
                for v in l {
                    *out += &format!("{:indent$}  - {}\n", "", quoted(v));
                }
            }
            v => *out += &format!(" {}\n", quoted(v)),
        }
    }
}

/// JSON 的写法也是合法的 YAML，只是换行符的种类更多，控制字符也不能直接写。
fn quoted(v: &Value) -> String {
    let special = |c: char| c.is_control() || ['\u{2028}', '\u{2029}', '\u{feff}'].contains(&c);
    let escape = |c: char| match special(c) {
        true => format!("\\u{:04x}", u32::from(c)),
        false => c.into(),
    };
    v.to_string().chars().map(escape).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::value::Dig;

    fn read(s: &str) -> String {
        parse(s).map_or_else(|e| format!("ERR {e}"), |v| v.show())
    }

    #[test]
    fn scalars_follow_yaml_1_1() {
        for (text, want) in [
            (
                "[yes, No, on, OFF, 'yes', y]",
                r#"[true,false,true,false,"yes","y"]"#,
            ),
            (
                "[1_000, +5, -0.5, 1.0e+3, 0, 0.5]",
                "[1000,5,-0.5,1000.0,0,0.5]",
            ),
            (
                "[010, 1.2.3, 12:30, .inf, 1-2]",
                r#"["010","1.2.3","12:30",".inf","1-2"]"#,
            ),
            ("[~, null, '', ]", r#"[null,null,""]"#),
            ("on: both\n2: x\n", r#"{"on":"both","2":"x"}"#),
            ("", "null"),
            ("a: 1\na: 2\n", r#"{"a":2}"#),
            ("a: !!str 123\nb: !!int '7'\n", r#"{"a":"123","b":7}"#),
            (
                "b: &x {p: 1, q: 2}\nc: {<<: *x, q: 3}\n",
                r#"{"b":{"p":1,"q":2},"c":{"q":3,"p":1}}"#,
            ),
        ] {
            assert_eq!(read(text), want);
        }
        for bad in ["a: 1\n---\nb: 2\n", "a: [1, 2\n", "a: *x\n", "? [a]\n: 1\n"] {
            assert!(read(bad).starts_with("ERR"), "{bad}");
        }
    }

    #[test]
    fn dump_reads_back_the_same() {
        let text = r#"{"on":"yes","a":{"b":[],"c":{},"d":[{"x":1},{"y":"\"\\\n中\u2028\u007f"}]},"键 #":null,"1":[1.5,"2"]}"#;
        let v: Value = serde_json::from_str(text).unwrap();
        let yaml = dump(v.as_object().unwrap());
        assert_eq!(parse(&yaml).unwrap(), v, "{yaml}");
    }
}
