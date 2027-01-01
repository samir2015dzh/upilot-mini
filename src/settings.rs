//! 设置页：表单内容，以及保存时的校验。

use serde_json::json;

use crate::cloud::normalize_cloud_path;
use crate::config::{Config, find_field, groups, is_on, options, split_list};
use crate::strm::StrmSettings;
use crate::value::{Dig, Map, Value};

const MASK: &str = "••••••••";
/// 改了要重连 115
const RELOAD: [&str; 5] = ["p115.cookie", "p115.app", "notify.", "upload.", "retry."];

/// 保存的结果。
#[derive(Debug, Default)]
pub struct Applied {
    pub changed: Vec<String>,
    pub reload: bool,
    pub restart: bool,
}

/// 数字不看写法：`5` 和 `5.0` 是一回事。
fn same(a: &Value, b: &Value) -> bool {
    a == b || (a.is_number() && b.is_number() && a.num() == b.num())
}

/// 把设置页交来的值写进配置。有一项不合法就整个不改，返回给用户看的说明。
pub fn apply(cfg: &mut Config, values: &Map, clear: &[String]) -> Result<Applied, String> {
    let (mut next, mut out) = (cfg.clone(), Applied::default());
    for (key, raw) in values {
        let Some(field) = find_field(key) else {
            continue; // 只认设置页上有的
        };
        let secret = field.text("type") == "secret";
        if secret && !clear.contains(key) && raw.show().trim().is_empty() | raw.is_null() {
            continue; // 密钥留空表示不改
        }
        let new = match secret && clear.contains(key) {
            true => "".into(),
            false => coerce(field, raw).map_err(|e| format!("{}：{e}", field.text("label")))?,
        };
        if cfg.root().dig(key).is_some_and(|old| same(old, &new)) {
            continue;
        }
        next.set(key, new);
        out.reload |= RELOAD.iter().any(|p| key.starts_with(p));
        out.restart |= field.dig("restart").is_some();
        out.changed.push(key.clone());
    }
    *cfg = next;
    Ok(out)
}

/// 按字段类型转换并检查范围。
fn coerce(field: &Value, raw: &Value) -> Result<Value, String> {
    let text = raw.show();
    let text = text.trim();
    let kind = field.text("type");
    match kind.as_str() {
        "bool" => Ok(is_on(raw).into()),
        "int" | "float" => {
            let n = raw.num().filter(|_| !raw.is_boolean()).ok_or("请填数字")?;
            if !n.is_finite() {
                return Err("请填有限数字".into());
            }
            let limit = |k: &str| field.dig(k).and_then(Dig::num);
            let n = if kind == "int" { n.trunc() } else { n };
            if let Some(lo) = limit("min").filter(|lo| n < *lo) {
                return Err(format!("最小 {lo}"));
            }
            if let Some(hi) = limit("max").filter(|hi| n > *hi) {
                return Err(format!("最大 {hi}"));
            }
            Ok(if kind == "int" {
                json!(n as i64)
            } else {
                json!(n)
            })
        }
        "list" => Ok(split_list(raw).into()),
        "map" => {
            let text = match raw {
                Value::Array(l) => l.iter().map(Dig::show).collect::<Vec<_>>().join("\n"),
                _ => text.into(),
            };
            let lines = text.lines().map(str::trim);
            let lines = lines.filter(|s| !s.is_empty() && !s.starts_with('#'));
            lines.map(map_line).collect()
        }
        "select" if options(field).all(|o| o != text) => {
            let options: Vec<_> = options(field).map(String::as_str).collect();
            Err(format!("只能是 {}", options.join("/")))
        }
        _ => Ok(text.into()),
    }
}

/// 目录映射的一行：`本地子目录 => 115 目录`。
fn map_line(line: &str) -> Result<Value, String> {
    let pair = line.split_once("=>").or_else(|| line.split_once("->"));
    let (from, to) =
        pair.ok_or_else(|| format!("每行要写成「本机相对路径 => 115 目录」，收到：{line}"))?;
    let from = from.trim().trim_matches(['/', '\\']);
    let to = to.trim();
    if to.is_empty() {
        return Err(format!("缺少 115 目录 —— {line}"));
    }
    // 115 不认识 `..`，会建出一个就叫这个名字的目录
    if format!("{from}/{to}").split('/').any(|seg| seg == "..") {
        return Err(format!(
            "路径里不能出现 ..（会原样传到云端、建出对不上的目录）—— {line}"
        ));
    }
    let to = format!("{}{to}", if to.starts_with('/') { "" } else { "/" });
    Ok(json!({"from": from, "to": to}))
}

/// 设置页的表单。密钥只说设没设、多长，不给出任何内容。
pub fn form(cfg: &Config) -> Value {
    let groups = groups().iter().map(|g| {
        let fields: Vec<_> = g
            .items("fields")
            .iter()
            .map(|f| form_field(cfg, f))
            .collect();
        json!({"title": g["title"], "fields": fields})
    });
    json!({"ok": true, "groups": groups.collect::<Vec<_>>(), "path": cfg.path().to_string_lossy()})
}

fn form_field(cfg: &Config, field: &Value) -> Value {
    let key = field.text("key");
    let mut item = field.clone();
    if let Some(Value::Object(options)) = field.dig("options") {
        let options = options
            .iter()
            .map(|(v, label)| json!({"value": v, "label": label}));
        item["options"] = options.collect();
    }
    item["value"] = match field.text("type").as_str() {
        "secret" => {
            let length = cfg.text(&key).chars().count();
            item["set"] = (length > 0).into();
            item["length"] = length.into();
            item["mask"] = if length > 0 { MASK } else { "" }.into();
            "".into()
        }
        "bool" => cfg.flag(&key).into(),
        "list" => cfg.list(&key).join(", ").into(),
        "map" => {
            let lines = cfg.root().items(&key).iter().filter(|m| m.is_object());
            let lines = lines.map(|m| format!("{} => {}", m.text("from"), m.text("to")));
            lines.collect::<Vec<_>>().join("\n").into()
        }
        _ => cfg.root().dig(&key).cloned().unwrap_or_else(|| "".into()),
    };
    // 按当前情况补一句说明，免得在不起作用的项上白折腾
    let rapid_only = !cfg.allow_upload();
    let note = match key.as_str() {
        "upload.small_file_mb" | "retry.max_hours" if rapid_only => {
            item["inactive"] = true.into();
            "当前为「仅秒传」模式，此项不生效"
        }
        "notify.on" if rapid_only && cfg.text(&key) == "uploaded" => {
            "「仅秒传」模式不会普通上传，选此项将收不到通知"
        }
        "notify.url" if cfg.flag("notify.enabled") && cfg.text(&key).is_empty() => {
            "通知已启用但未填写地址，目前不会发送"
        }
        "strm.enabled" => match StrmSettings::new(cfg).problem() {
            Some(why) => return noted(item, &why),
            None => return item,
        },
        "strm.url" if !cfg.text(&key).is_empty() => {
            let (strm, root) = (StrmSettings::new(cfg), cfg.text("paths.target_root"));
            let example = normalize_cloud_path(&format!("{root}/剧名/S01E01.mkv"));
            return noted(item, &format!("生成的内容示例：{}", strm.link(&example)));
        }
        _ => return item,
    };
    noted(item, note)
}

fn noted(mut item: Value, note: &str) -> Value {
    item["note"] = note.into();
    item
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn bad_value_changes_nothing_and_saved_file_is_private() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        std::fs::write(&path, "p115: {cookie: old}\nmine: [1, {a: yes}]\n").unwrap();
        let mut cfg = Config::load_from(&path).unwrap();
        let values = json!({"p115.cookie": " new ", "scan.interval_seconds": "1"});
        let mut values = values.as_object().unwrap().clone();
        let before = cfg.root().clone();
        assert_eq!(
            apply(&mut cfg, &values, &[]).unwrap_err(),
            "扫描间隔：最小 2"
        );
        assert_eq!(cfg.root(), &before);

        values.shift_remove("scan.interval_seconds");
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
