//! 配置：加载、启动前检查、保存，以及整理成各模块直接能用的设置。
//! 默认值和字段表都在 `data/settings.yaml`。

use std::collections::HashSet;
use std::env;
use std::fs::{self, OpenOptions, Permissions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use fancy_regex::Regex;

use crate::episode::TitleMatch;
use crate::notify::NotifySettings;
use crate::strm::StrmSettings;
use crate::value::{Dig, Map, Value};
use crate::yaml;

static SETTINGS: LazyLock<Value> = LazyLock::new(|| {
    yaml::parse(include_str!("../data/settings.yaml")).expect("内置的设置表必须能解析")
});
const EXAMPLE: &str = include_str!("../config/config.example.yaml");

/// 设置页的分组，每组有 title 和 fields。
pub(crate) fn groups() -> &'static [Value] {
    SETTINGS.items("groups")
}

/// 设置页上的全部字段：key、label、type，有的还有 min、max、options 等。
pub(crate) fn fields() -> impl Iterator<Item = &'static Value> {
    groups().iter().flat_map(|g| g.items("fields"))
}

pub(crate) fn find_field(key: &str) -> Option<&'static Value> {
    fields().find(|f| f.text("key") == key)
}

/// 下拉框能选的值。不是下拉框就是空的。
pub(crate) fn options(field: &Value) -> impl Iterator<Item = &String> {
    let options = field.dig("options").and_then(Value::as_object);
    options.into_iter().flat_map(Map::keys)
}

/// 用 `over` 里有的盖住 `base`。
fn merge(base: &mut Map, over: Map) {
    for (k, v) in over {
        match (base.get_mut(&k), v) {
            (Some(Value::Object(b)), Value::Object(o)) => merge(b, o),
            (_, v) => drop(base.insert(k, v)),
        }
    }
}

pub fn config_path() -> PathBuf {
    env::var_os("UPILOT_CONFIG").map_or_else(|| "/config/config.yaml".into(), PathBuf::from)
}

/// 面板实际监听的端口记在这里，健康检查要用。
pub fn port_file(config: &Path) -> PathBuf {
    config.with_file_name(".http_port")
}

/// 新建一个只有本人可读的文件：里面有 cookie 和密码。
fn create_private(path: &Path, text: &str) -> std::io::Result<()> {
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(text.as_bytes())?;
    f.sync_all()
}

/// 首次启动时写一份示例配置，并收紧权限。
fn ensure_config(path: &Path) -> std::io::Result<()> {
    if !path.exists() {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        create_private(path, EXAMPLE)?;
    }
    // 有的挂载不支持改权限，尽力而为
    let _ = fs::set_permissions(path, Permissions::from_mode(0o600));
    Ok(())
}

/// 换掉配置文件的内容，原来的留一份 `.bak`。先写临时文件再替换，中途断电也不会剩下半截。
fn replace_file(path: &Path, text: &str) -> std::io::Result<()> {
    ensure_config(path)?;
    let beside = |suffix: &str| PathBuf::from(format!("{}{suffix}", path.display()));
    let tmp = beside(&format!(".{:016x}.tmp", fastrand::u64(..)));
    create_private(&tmp, text)
        .and_then(|()| fs::copy(path, beside(".bak"))) // 权限跟着原文件，已经是 600
        .and_then(|_| fs::rename(&tmp, path))
        .inspect_err(|_| drop(fs::remove_file(&tmp)))
}

/// 只换掉配置文件里的 cookie，注释和排版不动。环境变量覆盖过的值不会被写进去。
pub fn save_cookie(path: &Path, cookie: &str) -> std::io::Result<()> {
    ensure_config(path)?;
    let text = fs::read_to_string(path)?;
    // YAML 认得 JSON 写法的字符串，引号和反斜杠都会转义好
    let line = format!("  cookie: {}", Value::from(cookie));
    let mut lines: Vec<&str> = text.lines().collect();
    if let Some(old) = lines
        .iter_mut()
        .find(|l| l.trim_start().starts_with("cookie:"))
    {
        *old = &line;
    }
    let edited = lines.join("\n") + "\n";
    if yaml::parse(&edited).is_ok_and(|v| v.text("p115.cookie") == cookie) {
        return replace_file(path, &edited);
    }
    // 写成一行的 `p115: {cookie: …}`、没有这一项等情况，逐行改不对，整个重写
    let root = yaml::parse(&text).unwrap_or_default();
    let mut cfg = Config {
        root,
        path: path.into(),
    };
    cfg.set("p115.cookie", cookie.into());
    cfg.save()
}

#[derive(Clone, Debug)]
pub struct Config {
    root: Value,
    path: PathBuf,
}

impl Config {
    /// 读配置。出错时返回给用户看的中文说明，可能有多行。
    pub fn load() -> Result<Self, String> {
        Self::load_from(&config_path())
    }

    pub fn load_from(path: &Path) -> Result<Self, String> {
        let shown = path.display();
        let cannot_read = |e: std::io::Error| {
            let hint = match e.kind() {
                ErrorKind::PermissionDenied => {
                    "\n没有权限。在容器里运行的话，把宿主机上的配置目录交给 uid 1000：\
                     sudo chown -R 1000:1000 <配置目录>"
                }
                _ => "",
            };
            format!("读不了配置文件 {shown}：{e}{hint}")
        };
        ensure_config(path).map_err(cannot_read)?;
        let text = fs::read_to_string(path).map_err(cannot_read)?;
        let mut user = match yaml::parse(&text) {
            Ok(Value::Null) => Map::new(),
            Ok(Value::Object(m)) => m,
            Ok(_) => return Err(format!("配置文件 {shown} 的顶层应该是一组键值。")),
            Err(e) => {
                return Err(format!(
                    "配置文件 {shown} 不是合法的 YAML，请检查缩进和标点。\n细节：{e}"
                ));
            }
        };
        // Python 版的面板保存过的文件，`notify.on` 可能落在键 true 上
        if let Some(Value::Object(notify)) = user.get_mut("notify")
            && let Some(v) = notify.shift_remove("true")
        {
            notify.entry("on").or_insert(v);
        }
        let mut root = SETTINGS.dig("defaults").and_then(Value::as_object).cloned();
        let mut root = root.take().unwrap_or_default();
        let sections: Vec<String> = root
            .iter()
            .filter(|(_, v)| v.is_object())
            .map(|(k, _)| k.clone())
            .collect();
        merge(&mut root, user);
        if let Some(key) = sections.iter().find(|k| !root[*k].is_object()) {
            return Err(format!("{key} 应该是一组设置，请检查 {shown}。"));
        }
        let mut cfg = Self {
            root: root.into(),
            path: path.into(),
        };
        for (var, key) in [
            ("P115_COOKIE", "p115.cookie"),
            ("UPILOT_SOURCE", "paths.source"),
            ("UPILOT_TARGET_ROOT", "paths.target_root"),
        ] {
            let val = env::var(var).unwrap_or_default();
            if !val.trim().is_empty() {
                cfg.set(key, val.trim().into());
            }
        }
        let (errors, _) = cfg.inspect();
        if errors.is_empty() {
            return Ok(cfg);
        }
        Err(format!(
            "配置有问题，没法启动：\n- {}\n请检查 {shown}。",
            errors.join("\n- ")
        ))
    }

    pub fn root(&self) -> &Value {
        &self.root
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 按 `a.b.c` 改一项，中途缺的层补上。
    pub fn set(&mut self, key: &str, value: Value) {
        let mut cur = &mut self.root;
        for part in key.split('.') {
            if !cur.is_object() {
                *cur = Map::new().into();
            }
            cur = &mut cur[part];
        }
        *cur = value;
    }

    /// 写回配置文件。
    pub fn save(&self) -> std::io::Result<()> {
        let body = self.root.as_object().map(yaml::dump).unwrap_or_default();
        let head = "# 本文件由界面保存生成（字段说明见 config.example.yaml）\n";
        replace_file(&self.path, &format!("{head}{body}"))
    }

    /// 文字类设置：没写、写成空都返回空串，两头的空白去掉。
    pub fn text(&self, key: &str) -> String {
        self.root.text(key).trim().into()
    }

    /// 数字类设置：没写或写成 null 时用默认值。
    pub fn number(&self, key: &str) -> f64 {
        let default = || SETTINGS.dig("defaults")?.dig(key)?.num();
        self.root
            .dig(key)
            .and_then(Dig::num)
            .or_else(default)
            .unwrap_or(0.0)
    }

    /// 整数类设置，小数部分舍去。
    pub fn integer(&self, key: &str) -> i64 {
        self.number(key) as i64
    }

    /// 开关类设置。带引号的 "false"、"no" 也算关：有的开关会删文件。
    pub fn flag(&self, key: &str) -> bool {
        self.root.dig(key).is_some_and(is_on)
    }

    /// 是不是「秒传优先，超时后普通上传」。空着、写错的都按「仅秒传」：普通上传要花上行流量。
    pub fn allow_upload(&self) -> bool {
        self.text("upload.mode").to_lowercase() == "rapid_then_upload"
    }

    pub fn list(&self, key: &str) -> Vec<String> {
        self.root.dig(key).map(split_list).unwrap_or_default()
    }

    /// 列表类设置的默认值，不管用户改成了什么。
    pub(crate) fn default_list(key: &str) -> Vec<String> {
        let list = SETTINGS.dig("defaults").and_then(|d| d.dig(key));
        list.map(split_list).unwrap_or_default()
    }

    /// 启动时要打出来的提醒（监控目录还不在、还没填 cookie 等）。
    pub fn warnings(&self) -> Vec<String> {
        self.inspect().1
    }

    /// 检查配置，返回 (错误, 警告)。有错误就不该启动。
    fn inspect(&self) -> (Vec<String>, Vec<String>) {
        let (mut errors, mut warnings) = (Vec::new(), Vec::new());
        for f in fields() {
            let raw = self.root.dig(&f.text("key"));
            if let Some(raw) = raw.filter(|v| !v.is_null()) {
                let name = format!("{}（{}）", f.text("label"), f.text("key"));
                match check_field(f, raw) {
                    Ok(Some(hint)) => warnings.push(format!("{name} {hint}")),
                    Err(why) => errors.push(format!("{name} {why}")),
                    Ok(None) => {}
                }
            }
        }
        let src = self.text("paths.source");
        if src.is_empty() {
            errors.push(
                "没有指定监控目录（paths.source）。请在配置里填，或设环境变量 UPILOT_SOURCE。"
                    .into(),
            );
        } else if !Path::new(&src).is_dir() {
            warnings.push(format!(
                "监控目录还不存在：{src}。目录挂上来之前不会处理文件。"
            ));
        }
        if self
            .root
            .dig("state.db")
            .is_some_and(|v| !v.is_string() && !v.is_null())
        {
            errors.push("状态库路径（state.db）应该是文字路径。".into());
        }
        if self.text("p115.cookie").is_empty() && self.text("p115.cookie_from").is_empty() {
            warnings.push(
                "还没有 115 登录凭证（p115.cookie 为空）。可以在面板里粘贴，或设置环境变量 P115_COOKIE。".into(),
            );
        }
        if let Some(why) = StrmSettings::new(self).problem() {
            warnings.push(format!("生成 strm 已开启，但{why}"));
        }
        (errors, warnings)
    }
}

pub(crate) fn is_on(v: &Value) -> bool {
    match v {
        Value::String(s) => {
            ["1", "true", "on", "yes", "是"].contains(&s.trim().to_lowercase().as_str())
        }
        v => v.truthy(),
    }
}

/// 列表也允许写成一行「.mkv, .mp4」。
pub(crate) fn split_list(v: &Value) -> Vec<String> {
    let items: Vec<String> = match v {
        Value::Array(l) => l.iter().map(Dig::show).collect(),
        Value::String(s) => s
            .split(|c: char| c.is_whitespace() || ",，;；".contains(c))
            .map(String::from)
            .collect(),
        _ => Vec::new(),
    };
    items
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect()
}

/// 启动前看一项设置。Err 是没法用，Ok 里是提醒：超出设置页的范围只提醒，真会跑不起来的才拦。
fn check_field(f: &Value, raw: &Value) -> Result<Option<String>, String> {
    let kind = f.text("type");
    let ok = match kind.as_str() {
        "int" | "float" => {
            let num = raw.num().filter(|n| n.is_finite());
            let num = num.ok_or_else(|| format!("应该是数字，现在是 {raw}。"))?;
            if kind == "int" && num.fract().abs() > 1e-9 {
                return Err(format!("应该是整数，现在是 {raw}。"));
            }
            let hard = match f.text("key").as_str() {
                "scan.interval_seconds" if num < 1.0 => "至少是 1 秒",
                "scan.stable_rounds" | "upload.concurrency" if num < 1.0 => "至少是 1",
                "http.port" if !(1.0..=65535.0).contains(&num) => "应在 1 到 65535 之间",
                "scan.min_size_mb" if num < 0.0 => "不能是负数",
                _ => "",
            };
            if !hard.is_empty() {
                return Err(format!("{hard}，现在是 {raw}。"));
            }
            let limit = |k: &str| f.dig(k).and_then(Dig::num);
            if let Some(lo) = limit("min").filter(|lo| num < *lo) {
                return Ok(Some(format!("建议至少是 {lo}，现在是 {raw}，仍会启动。")));
            }
            if let Some(hi) = limit("max").filter(|hi| num > *hi) {
                return Ok(Some(format!("建议不超过 {hi}，现在是 {raw}，仍会启动。")));
            }
            true
        }
        "bool" => match raw {
            Value::Bool(_) => true,
            Value::Number(_) => matches!(raw.num(), Some(0.0 | 1.0)),
            Value::String(s) => ["true", "false", "yes", "no", "on", "off", "1", "0"]
                .contains(&s.trim().to_lowercase().as_str()),
            _ => false,
        },
        "list" => match raw {
            Value::Array(l) => !l.iter().any(|x| x.is_array() || x.is_object()),
            v => v.is_string(),
        },
        "map" => match raw {
            Value::Array(l) => l
                .iter()
                .all(|x| x.dig("from").is_some() && x.dig("to").is_some()),
            _ => false,
        },
        "select" if options(f).all(|o| *o != raw.show().trim()) => {
            let options: Vec<_> = options(f).map(String::as_str).collect();
            let options = options.join(" / ");
            return Ok(Some(format!(
                "的值 {raw} 不在可选范围（{options}），程序会按默认值处理。"
            )));
        }
        _ => true,
    };
    match kind.as_str() {
        _ if ok => Ok(None),
        "bool" => Err(format!("应该是 true 或 false，现在是 {raw}。")),
        "list" => Err("应该是一串文字（列表或逗号分隔），现在格式不对。".into()),
        _ => Err("应该是列表，每一项都要有 from 和 to。".into()),
    }
}

/// 扫描要用的设置，已经规整成可以直接比较的形式。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ScanSettings {
    pub source: String,
    pub ignore_suffixes: HashSet<String>,
    /// 空 = 不过滤
    pub include_suffixes: HashSet<String>,
    pub exclude_dirs: Vec<String>,
    /// 不上传、但要复制到 strm 目录的字幕、图片、nfo
    pub extra_suffixes: HashSet<String>,
    pub stable_rounds: i64,
    pub min_bytes: f64,
    pub interval_seconds: u64,
}

impl ScanSettings {
    pub fn new(cfg: &Config) -> Self {
        let lower = |key| cfg.list(key).iter().map(|s| s.to_lowercase()).collect();
        let dirs = cfg.list("scan.exclude_dirs").into_iter();
        let dirs = dirs.map(|d| d.trim_matches(['/', '\\']).replace('\\', "/"));
        Self {
            source: cfg.text("paths.source"),
            ignore_suffixes: lower("scan.ignore_suffixes"),
            include_suffixes: lower("scan.include_suffixes"),
            exclude_dirs: dirs.filter(|d| !d.is_empty()).collect(),
            extra_suffixes: StrmSettings::new(cfg).extras(),
            stable_rounds: cfg.integer("scan.stable_rounds"),
            min_bytes: cfg.number("scan.min_size_mb") * MIB,
            interval_seconds: cfg.integer("scan.interval_seconds").max(2) as u64,
        }
    }
}

pub(crate) const MIB: f64 = 1024.0 * 1024.0;
pub(crate) const GIB: f64 = 1024.0 * MIB;
/// 上传要用的设置。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct UploadSettings {
    pub source: String,
    pub target_root: String,
    /// 目录映射：(本地相对目录, 云端目录)
    pub map: Vec<(String, String)>,
    pub stable_rounds: i64,
    pub concurrency: usize,
    pub min_interval: f64,
    pub transient_retries: u32,
    pub delete_after: bool,
    /// 洗版：同一集只留最新的，旧版移进 115 回收站
    pub cleanup: bool,
    /// 洗版只记录，不删除
    pub cleanup_dry: bool,
    /// 一次要清的旧版超过这么多就不动手，0 以下是不限
    pub cleanup_max: i64,
    pub title_match: TitleMatch,
    pub retry_interval: i64,
    pub retry_max_count: i64,
    pub long_interval: i64,
    /// 等得越久问得越慢：(第一次没命中之后多少秒, 间隔秒数)，按时间升序
    pub long_backoff: Vec<(f64, i64)>,
    /// 允许普通上传
    pub allow_upload: bool,
    /// 没命中就直接上传的小文件（字节）
    pub small_bytes: f64,
    /// 等了这么多小时还没命中就转普通上传
    pub retry_max_hours: f64,
    /// 普通上传的单文件上限（字节），0 是不限
    pub max_bytes: i64,
    /// 普通上传的分块大小（字节）
    pub part_size: u64,
    pub oss_endpoint: String,
    pub notify: NotifySettings,
    pub strm: StrmSettings,
}

impl UploadSettings {
    pub fn new(cfg: &Config) -> Self {
        // 两种写法：{after_hours: 24, interval_seconds: 3600} 或 [24, 3600]；写错的条目跳过
        let step = |item: &Value| {
            let field = |i: usize, key| item.get(i).or_else(|| item.get(key))?.num();
            let (hours, secs) = (field(0, "after_hours")?, field(1, "interval_seconds")?);
            (hours >= 0.0 && secs >= 1.0).then_some((hours * 3600.0, secs as i64))
        };
        // 写成 0 的按默认值
        let nonzero = |key, default| {
            Some(cfg.integer(key))
                .filter(|n| *n != 0)
                .unwrap_or(default)
        };
        let map = cfg.root.items("paths.map").iter();
        Self {
            source: cfg.text("paths.source"),
            target_root: cfg.text("paths.target_root"),
            map: map.map(|m| (m.text("from"), m.text("to"))).collect(),
            stable_rounds: cfg.integer("scan.stable_rounds"),
            concurrency: cfg.integer("upload.concurrency").clamp(1, 64) as usize,
            min_interval: cfg.number("upload.init_min_interval").clamp(0.0, 3600.0),
            transient_retries: cfg.integer("upload.transient_retries").clamp(0, 10) as u32,
            delete_after: cfg.flag("upload.delete_after_upload"),
            cleanup: cfg.flag("upload.cleanup_previous_versions"),
            cleanup_dry: cfg.flag("upload.cleanup_dry_run"),
            cleanup_max: nonzero("upload.cleanup_max_delete", 3),
            title_match: TitleMatch::parse(&cfg.text("upload.cleanup_title_match")),
            retry_interval: cfg.integer("retry.interval_seconds"),
            retry_max_count: cfg.integer("retry.max_count"),
            long_interval: nonzero("retry.long_interval_seconds", 900),
            long_backoff: cfg
                .root
                .items("retry.long_backoff")
                .iter()
                .filter_map(step)
                .collect(),
            allow_upload: cfg.allow_upload(),
            small_bytes: cfg.number("upload.small_file_mb") * MIB,
            retry_max_hours: cfg.number("retry.max_hours"),
            max_bytes: (cfg.number("upload.max_file_gb").max(0.0) * GIB) as i64,
            part_size: cfg.integer("upload.partsize_mb").clamp(1, 5 * 1024) as u64 * 1024 * 1024,
            oss_endpoint: cfg.text("upload.oss_endpoint"),
            notify: NotifySettings::new(cfg),
            strm: StrmSettings::new(cfg),
        }
    }

    /// 短间隔的次数用完之后，隔多久再问一次。只会比 `long_interval` 更慢。
    pub fn long_wait(&self, age: f64) -> i64 {
        let due = self.long_backoff.iter().filter(|(after, _)| age >= *after);
        due.map(|(_, secs)| *secs)
            .fold(self.long_interval, i64::max)
    }
}

/// 从别的程序的配置文件里找出 115 cookie（如 symedia 的 config.yaml）。找不到返回 None。
pub fn find_cookie(text: &str) -> Option<String> {
    // 文件语法怪、解析不了时，直接在文本里找
    static RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"UID=[^\s"']{2,}?(?:;\s*(?:CID|KID|SEID)=[^"']+)+"#).unwrap()
    });
    let found = yaml::parse(text).ok().and_then(|d| {
        search(&d, &|v| {
            let s = v.as_str()?.trim();
            (s.contains("UID=") && (s.contains("CID=") || s.contains("SEID="))).then(|| s.into())
        })
        .or_else(|| search(&d, &cookie_fields))
    });
    found.or_else(|| Some(RE.find(text).ok()??.as_str().trim().into()))
}

/// 由外到里找第一个符合的。
fn search(v: &Value, pick: &dyn Fn(&Value) -> Option<String>) -> Option<String> {
    let inner: Vec<&Value> = match v {
        Value::Object(m) => m.values().collect(),
        Value::Array(l) => l.iter().collect(),
        _ => Vec::new(),
    };
    pick(v).or_else(|| inner.into_iter().find_map(|v| search(v, pick)))
}

/// 分成 UID / CID / SEID / KID 几项写的 cookie
fn cookie_fields(v: &Value) -> Option<String> {
    let has = |k| v.dig(k).is_some();
    let parts = ["UID", "CID", "SEID", "KID"].into_iter();
    let parts = parts.filter_map(|k| Some(format!("{k}={}", v.dig(k)?.show())));
    ((has("UID") && has("CID")) || has("SEID")).then(|| parts.collect::<Vec<_>>().join("; "))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(text: &str) -> Result<Config, String> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        fs::write(&path, text).unwrap();
        Config::load_from(&path)
    }

    #[test]
    fn first_start_writes_private_example() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub/config.yaml");
        let cfg = Config::load_from(&path).unwrap();
        assert_eq!(cfg.text("paths.target_root"), "/UPILOT-mini");
        assert_eq!(fs::read_to_string(&path).unwrap(), EXAMPLE);
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn login_only_touches_the_cookie() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        let ck = r#"UID=1_A; SEID="x\y""#;
        let old = "# 我的注释\np115:\n  cookie: \"old\"   # 旧的\n  app: ipad\nscan:\n  stable_rounds: 3\n";
        for (before, keeps) in [
            (old, true),
            (
                "p115: {cookie: old, app: ipad}\nscan: {stable_rounds: 3}\n",
                false,
            ),
            ("p115: {app: ipad}\nscan: {stable_rounds: 3}\n", false),
            ("scan: {stable_rounds: 3}\n", false),
        ] {
            fs::write(&path, before).unwrap();
            save_cookie(&path, ck).unwrap();
            let after = fs::read_to_string(&path).unwrap();
            assert_eq!(after.contains("# 我的注释"), keeps, "{after}");
            let cfg = Config::load_from(&path).unwrap();
            assert_eq!(cfg.text("p115.cookie"), ck, "{after}");
            assert_eq!(cfg.integer("scan.stable_rounds"), 3, "{after}");
            assert_eq!(
                cfg.text("p115.app") == "ipad",
                before.contains("ipad"),
                "{after}"
            );
        }
    }

    #[test]
    fn one_line_suffix_list_works() {
        let cfg = load("scan:\n  include_suffixes: .MKV, .mp4\n  min_size_mb: null\n").unwrap();
        let s = ScanSettings::new(&cfg);
        assert_eq!(
            s.include_suffixes,
            [".mkv", ".mp4"].map(String::from).into()
        );
        assert_eq!((s.stable_rounds, s.min_bytes), (2, 0.0));
    }

    #[test]
    fn bad_values_are_explained() {
        let e = load("scan:\n  stable_rounds: 0\n  interval_seconds: abc\n").unwrap_err();
        assert!(e.contains("至少是 1，现在是 0。"), "{e}");
        assert!(e.contains("应该是数字，现在是 \"abc\"。"), "{e}");
        assert!(
            load("scan: 3\n")
                .unwrap_err()
                .contains("scan 应该是一组设置")
        );
    }
}
