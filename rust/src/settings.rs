//! 设置页：表单内容，以及保存时的校验。对应 `app/config.py` 的 `form_payload` 和 `apply_values`。

use serde_json::{Map as JsonMap, Value as Json, json};

use crate::config::{Config, Field, find_field, groups};
use crate::value::{Map, Value};

const MASK: &str = "••••••••";
/// 改了要重连 115
const RELOAD: [&str; 2] = ["p115.cookie", "p115.app"];
const RELOAD_SECTIONS: [&str; 3] = ["notify.", "upload.", "retry."];
/// 改了要重启才生效
const RESTART: [&str; 4] = ["http.enabled", "http.host", "http.port", "log_level"];
pub const NO_UPLOAD: &str = "Rust 版还不支持普通上传，上传模式只能选「仅秒传」";

/// 保存的结果。
#[derive(Debug, Default)]
pub struct Applied {
    pub changed: Vec<String>,
    pub reload: bool,
    pub restart: bool,
}

/// 把设置页交来的值写进配置。有一项不合法就整个不改，返回给用户看的说明。
pub fn apply(cfg: &mut Config, values: &Map, clear: &[String]) -> Result<Applied, String> {
    let mut staged = Vec::new();
    for (key, raw) in &values.0 {
        let Some(field) = find_field(key) else {
            continue; // 只认设置页上有的
        };
        let new = if field.kind != "secret" {
            coerce(field, raw)?
        } else if clear.contains(key) {
            Value::Str(String::new())
        } else {
            match raw {
                v if v.truthy() && !v.to_string().trim().is_empty() => {
                    Value::Str(v.to_string().trim().into())
                }
                _ => continue, // 密钥留空表示不改
            }
        };
        if key == "upload.mode" && new.as_str() == Some("rapid_then_upload") {
            return Err(NO_UPLOAD.into()); // 存下去的话，下次就启动不了了
        }
        staged.push((key, new));
    }
    let mut out = Applied::default();
    for (key, new) in staged {
        if cfg.root().dig(key).is_some_and(|old| old.py_eq(&new)) {
            continue;
        }
        cfg.set(key, new);
        let key = key.as_str();
        out.reload |= RELOAD.contains(&key) || RELOAD_SECTIONS.iter().any(|s| key.starts_with(s));
        out.restart |= RESTART.contains(&key);
        out.changed.push(key.into());
    }
    Ok(out)
}

/// 按字段类型转换并检查范围。
fn coerce(field: &Field, raw: &Value) -> Result<Value, String> {
    let label = &field.label;
    let text = raw.to_string();
    let text = text.trim();
    match field.kind.as_str() {
        "bool" => Ok(Value::Bool(match raw {
            Value::Bool(b) => *b,
            _ => ["1", "true", "on", "yes", "是"].contains(&text.to_lowercase().as_str()),
        })),
        "int" | "float" => {
            let number = Value::Str(text.into()).to_f64();
            let mut n = number.ok_or_else(|| format!("{label}：请填数字"))?;
            if !n.is_finite() {
                return Err(format!("{label}：请填有限数字"));
            }
            if field.kind == "int" {
                n = n.trunc();
            }
            if let Some(lo) = field.min.filter(|lo| n < *lo) {
                return Err(format!("{label}：最小 {lo}"));
            }
            if let Some(hi) = field.max.filter(|hi| n > *hi) {
                return Err(format!("{label}：最大 {hi}"));
            }
            Ok(match field.kind.as_str() {
                "int" => Value::Int(n as i64),
                _ => Value::Float(n),
            })
        }
        "list" => {
            let items: Vec<String> = match raw {
                Value::List(l) => l.iter().map(Value::to_string).collect(),
                _ => text
                    .split(|c: char| c.is_whitespace() || ",，;；".contains(c))
                    .map(String::from)
                    .collect(),
            };
            let items = items.iter().map(|s| s.trim()).filter(|s| !s.is_empty());
            Ok(Value::List(items.map(|s| Value::Str(s.into())).collect()))
        }
        "map" => {
            let lines: Vec<String> = match raw {
                Value::List(l) => l.iter().map(Value::to_string).collect(),
                v if v.truthy() => text.split(['\r', '\n']).map(String::from).collect(),
                _ => Vec::new(),
            };
            let lines = lines.iter().map(|s| s.trim());
            lines
                .filter(|s| !s.is_empty() && !s.starts_with('#'))
                .map(|line| map_line(label, line))
                .collect::<Result<_, _>>()
                .map(Value::List)
        }
        "select" if !field.options.is_empty() && !field.options.iter().any(|o| o == text) => {
            Err(format!("{label}：只能是 {}", field.options.join("/")))
        }
        _ => Ok(Value::Str(text.into())),
    }
}

/// 目录映射的一行：`本地子目录 => 115 目录`。
fn map_line(label: &str, line: &str) -> Result<Value, String> {
    let (from, to) = line
        .split_once("=>")
        .or_else(|| line.split_once("->"))
        .ok_or_else(|| format!("{label}：每行要写成「本机相对路径 => 115 目录」，收到：{line}"))?;
    let from = from.trim().trim_matches('/').trim_matches('\\');
    let mut to = to.trim().to_string();
    if to.is_empty() {
        return Err(format!("{label}：缺少 115 目录 —— {line}"));
    }
    if !to.starts_with('/') {
        to.insert(0, '/');
    }
    // 115 不认识 `..`，会建出一个就叫这个名字的目录
    if format!("{from}/{to}").split('/').any(|seg| seg == "..") {
        return Err(format!(
            "{label}：路径里不能出现 ..（会原样传到云端、建出对不上的目录）—— {line}"
        ));
    }
    let pair = [("from", from), ("to", &to)];
    let pair = pair.map(|(k, v)| (k.to_string(), Value::Str(v.into())));
    Ok(Value::Map(Map(pair.into())))
}

/// 设置页的表单。密钥只说设没设、多长，不给出任何内容。
pub fn form(cfg: &Config) -> Json {
    let groups = groups().iter().map(|g| {
        let fields = match g.dig("fields") {
            Some(Value::List(l)) => l.iter().map(|f| form_field(cfg, f)).collect(),
            _ => Vec::new(),
        };
        json!({"title": g.dig("title").map(Value::to_json), "fields": fields})
    });
    json!({"groups": groups.collect::<Vec<_>>(), "path": cfg.path().to_string_lossy()})
}

fn form_field(cfg: &Config, field: &Value) -> Json {
    let Json::Object(mut item) = field.to_json() else {
        return Json::Null;
    };
    let text = |k: &str| field.dig(k).map(Value::to_string).unwrap_or_default();
    let (key, kind) = (text("key"), text("type"));
    let value = match kind.as_str() {
        "secret" => {
            let secret = cfg.text(&key);
            let set = !secret.is_empty();
            item.insert("set".into(), set.into());
            item.insert("length".into(), secret.chars().count().into());
            item.insert("mask".into(), if set { MASK } else { "" }.into());
            "".into()
        }
        "bool" => cfg.flag(&key).into(),
        "list" => cfg.list(&key).join(", ").into(),
        "map" => map_text(cfg, &key).into(),
        _ => cfg
            .root()
            .dig(&key)
            .map_or_else(|| "".into(), Value::to_json),
    };
    item.insert("value".into(), value);
    add_note(cfg, &key, &mut item);
    Json::Object(item)
}

fn map_text(cfg: &Config, key: &str) -> String {
    let Some(Value::List(items)) = cfg.root().dig(key) else {
        return String::new();
    };
    let part = |m: &Value, k| match m.dig(k) {
        Some(v) if v.truthy() => v.to_string(),
        _ => String::new(),
    };
    let lines = items.iter().filter(|m| m.as_map().is_some());
    let lines = lines.map(|m| format!("{} => {}", part(m, "from"), part(m, "to")));
    lines.collect::<Vec<_>>().join("\n")
}

/// 按当前情况补一句说明，免得在不起作用的项上白折腾。
fn add_note(cfg: &Config, key: &str, item: &mut JsonMap<String, Json>) {
    let note = match key {
        "upload.small_file_mb" | "retry.max_hours" => {
            item.insert("inactive".into(), true.into());
            "当前为「仅秒传」模式，此项不生效"
        }
        "upload.mode" => "Rust 版目前只支持「仅秒传」",
        "upload.cleanup_previous_versions" => "Rust 版目前只演练：记下本该清掉哪些，不会真的删除",
        "notify.enabled" if cfg.flag(key) => "Rust 版还没有通知，目前不会发送",
        "notify.on" if cfg.text(key) == "uploaded" => {
            "「仅秒传」模式不会普通上传，选此项将收不到通知"
        }
        "notify.url" if cfg.flag("notify.enabled") && cfg.text(key).is_empty() => {
            "通知已启用但未填写地址，目前不会发送"
        }
        _ => return,
    };
    item.insert("note".into(), note.into());
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn bad_value_changes_nothing_and_saved_file_is_private() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        std::fs::write(&path, "p115: {cookie: old}\nmine: [1, {a: yes}]\n").unwrap();
        let mut cfg = Config::load_from(&path).unwrap();
        let s = |v: &str| Value::Str(v.into());
        let values = Map(vec![
            ("p115.cookie".into(), s(" new ")),
            ("scan.interval_seconds".into(), s("1")),
        ]);
        let before = cfg.root().clone();
        assert_eq!(
            apply(&mut cfg, &values, &[]).unwrap_err(),
            "扫描间隔：最小 2"
        );
        assert_eq!(cfg.root(), &before);

        let mode = Map(vec![("upload.mode".into(), s("rapid_then_upload"))]);
        assert_eq!(apply(&mut cfg, &mode, &[]).unwrap_err(), NO_UPLOAD);

        let values = Map(values.0[..1].to_vec());
        let done = apply(&mut cfg, &values, &[]).unwrap();
        assert!(done.reload && !done.restart);
        cfg.save().unwrap();
        let again = Config::load_from(&path).unwrap();
        assert_eq!(again.root(), cfg.root(), "不认识的键也要保留");
        assert_eq!(again.text("p115.cookie"), "new");
        for name in ["config.yaml", "config.yaml.bak"] {
            let mode = std::fs::metadata(dir.path().join(name)).unwrap();
            assert_eq!(mode.permissions().mode() & 0o777, 0o600, "{name}");
        }
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }
}
