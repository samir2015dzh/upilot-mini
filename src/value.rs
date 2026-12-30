//! 配置和 115 应答共用的动态值：直接用 JSON 的类型，加几个取值办法。
//! 配置里可能有程序不认识的键，读写时都要原样保留，所以不映射成固定结构体。

pub use serde_json::Value;
pub type Map = serde_json::Map<String, Value>;

pub trait Dig {
    /// 按 `a.b.c` 取值，中途任何一层不是键值表就返回 None。
    fn dig(&self, key: &str) -> Option<&Value>;
    /// 依次试几个键，取第一个有内容的。
    fn first(&self, keys: &[&str]) -> Option<&Value> {
        keys.iter().filter_map(|k| self.dig(k)).find(|v| v.truthy())
    }
    /// 取文字，没有或为空时是空串。
    fn text(&self, key: &str) -> String {
        self.first(&[key]).map(Dig::show).unwrap_or_default()
    }
    fn items(&self, key: &str) -> &[Value] {
        self.dig(key)
            .and_then(Value::as_array)
            .map_or(&[], Vec::as_slice)
    }
    /// 不是空值：null、false、0、空串、空列表都算空。
    fn truthy(&self) -> bool;
    /// 数字、布尔和写成文字的数字都行，其余返回 None。
    fn num(&self) -> Option<f64>;
    /// 115 的整数有时写成文字。
    fn int(&self) -> Option<i64>;
    /// 给人看的样子：文字不带引号。
    fn show(&self) -> String;
}

impl Dig for Value {
    fn dig(&self, key: &str) -> Option<&Value> {
        key.split('.').try_fold(self, |cur, part| cur.get(part))
    }

    fn truthy(&self) -> bool {
        match self {
            Value::Null => false,
            Value::Bool(b) => *b,
            Value::Number(n) => n.as_f64() != Some(0.0),
            Value::String(s) => !s.is_empty(),
            Value::Array(l) => !l.is_empty(),
            Value::Object(m) => !m.is_empty(),
        }
    }

    fn num(&self) -> Option<f64> {
        match self {
            Value::Bool(b) => Some(f64::from(u8::from(*b))),
            Value::Number(n) => n.as_f64(),
            Value::String(s) => s.trim().replace('_', "").parse().ok(),
            _ => None,
        }
    }

    fn int(&self) -> Option<i64> {
        match self {
            Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
            Value::String(s) => s.trim().parse().ok(),
            Value::Bool(b) => Some(i64::from(*b)),
            _ => None,
        }
    }

    fn show(&self) -> String {
        self.as_str().map_or_else(|| self.to_string(), String::from)
    }
}
