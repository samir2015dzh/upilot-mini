//! 配置加载与启动前检查。默认值和字段表放在 `data/*.json`，由 Python 版导出，parity.py 会检查没有走样。

use std::collections::HashSet;
use std::env;
use std::fs;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use fancy_regex::Regex;

use crate::episode::TitleMatch;
use crate::notify::NotifySettings;
use crate::value::{Map, Value};
use crate::yaml;

// JSON 是 YAML 的子集，直接用同一个解析器读
static DEFAULTS: LazyLock<Map> = LazyLock::new(|| match embedded("defaults.json") {
    Value::Map(m) => m,
    _ => unreachable!("defaults.json 顶层必须是对象"),
});
/// 设置页的分组，原样来自 fields.json
static GROUPS: LazyLock<Vec<Value>> = LazyLock::new(|| match embedded("fields.json") {
    Value::List(groups) => groups,
    _ => unreachable!("fields.json 顶层必须是数组"),
});
static FIELDS: LazyLock<Vec<Field>> = LazyLock::new(load_fields);
const EXAMPLE: &str = include_str!("../../config/config.example.yaml");

const SECTIONS: [(&str, &str); 8] = [
    ("paths", "目录设置（paths）"),
    ("p115", "115 账号（p115）"),
    ("scan", "扫描（scan）"),
    ("upload", "上传（upload）"),
    ("retry", "重试（retry）"),
    ("http", "网页面板（http）"),
    ("notify", "通知（notify）"),
    ("state", "状态库（state）"),
];

fn embedded(name: &str) -> Value {
    let text = match name {
        "defaults.json" => include_str!("../data/defaults.json"),
        _ => include_str!("../data/fields.json"),
    };
    yaml::parse(text).expect("内置数据文件必须能解析")
}

/// 设置页的一个字段，启动检查和保存设置都按它来。
pub(crate) struct Field {
    pub key: String,
    pub label: String,
    pub kind: String,
    pub min: Option<f64>,
    pub max: Option<f64>,
    pub options: Vec<String>,
}

pub(crate) fn groups() -> &'static [Value] {
    &GROUPS
}

pub(crate) fn find_field(key: &str) -> Option<&'static Field> {
    FIELDS.iter().find(|f| f.key == key)
}

fn load_fields() -> Vec<Field> {
    let list = |v: Option<&Value>| match v {
        Some(Value::List(l)) => l.clone(),
        _ => Vec::new(),
    };
    let mut out = Vec::new();
    for f in GROUPS.iter().flat_map(|g| list(g.dig("fields"))) {
        let text = |k: &str| f.dig(k).map(Value::to_string).unwrap_or_default();
        out.push(Field {
            key: text("key"),
            label: text("label"),
            kind: text("type"),
            min: f.dig("min").and_then(Value::to_f64),
            max: f.dig("max").and_then(Value::to_f64),
            options: list(f.dig("options"))
                .iter()
                .filter_map(|o| Some(o.dig("value")?.to_string()))
                .collect(),
        });
    }
    out
}

fn merge(base: &Map, over: Map) -> Map {
    let mut out = base.clone();
    for (k, v) in over.0 {
        let v = match (out.get(&k), v) {
            (Some(Value::Map(b)), Value::Map(o)) => Value::Map(merge(b, o)),
            (_, v) => v,
        };
        out.insert(k, v);
    }
    out
}

pub fn config_path() -> PathBuf {
    env::var_os("UPILOT_CONFIG").map_or_else(|| "/config/config.yaml".into(), PathBuf::from)
}

/// 面板实际监听的端口记在这里，与 Python 版相同。
pub fn port_file(config: &Path) -> PathBuf {
    config.with_file_name(".http_port")
}

/// 首次启动时写一份示例配置，并把权限收紧到只有本人可读（里面有 cookie 和密码）。
fn ensure_config(path: &Path) -> std::io::Result<()> {
    if !path.exists() {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?;
        f.write_all(EXAMPLE.as_bytes())?;
    }
    // 有的挂载不支持改权限，尽力而为
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    Ok(())
}

/// 换掉配置文件的内容，原来的留一份 `.bak`。先写临时文件再替换，中途断电也不会剩下半截。
fn replace_file(path: &Path, text: &str) -> std::io::Result<()> {
    ensure_config(path)?;
    let beside = |suffix: &str| {
        let mut name = path.to_path_buf().into_os_string();
        name.push(suffix);
        PathBuf::from(name)
    };
    let tmp = beside(&format!(".{:016x}.tmp", fastrand::u64(..)));
    let write = || {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        fs::copy(path, beside(".bak"))?; // 权限跟着原文件，已经是 600
        fs::rename(&tmp, path)
    };
    write().inspect_err(|_| {
        let _ = fs::remove_file(&tmp); // 里面有完整的凭据
    })
}

/// 只换掉配置文件里的 cookie，注释和排版不动。环境变量覆盖过的值不会被写进去。
pub fn save_cookie(path: &Path, cookie: &str) -> std::io::Result<()> {
    ensure_config(path)?;
    let text = fs::read_to_string(path)?;
    // YAML 认得 JSON 写法的字符串，引号和反斜杠都会转义好
    let line = format!("  cookie: {}", serde_json::Value::from(cookie));
    let mut found = false;
    let mut lines: Vec<&str> = Vec::new();
    for old in text.lines() {
        let hit = old.trim_start().starts_with("cookie:");
        found |= hit;
        lines.push(if hit { &line } else { old });
    }
    let text = lines.join("\n") + "\n";
    let saved = |v: &Value| v.dig("p115.cookie").and_then(Value::as_str) == Some(cookie);
    if found && yaml::parse(&text).is_ok_and(|v| saved(&v)) {
        return replace_file(path, &text);
    }
    // 写成一行的 `p115: {cookie: …}`、没有这一项等情况，逐行改不对，整个重写
    let old = yaml::parse(&fs::read_to_string(path)?).unwrap_or(Value::Null);
    let mut cfg = Config {
        root: if old.as_map().is_some() {
            old
        } else {
            Value::Map(Map::default())
        },
        path: path.into(),
    };
    cfg.set("p115.cookie", Value::Str(cookie.into()));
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
                std::io::ErrorKind::PermissionDenied => {
                    "\n没有权限。在容器里运行的话，把宿主机上的配置目录交给 uid 1000：\
                     sudo chown -R 1000:1000 <配置目录>"
                }
                _ => "",
            };
            format!("读不了配置文件 {shown}：{e}{hint}")
        };
        ensure_config(path).map_err(cannot_read)?;
        let text = fs::read_to_string(path).map_err(cannot_read)?;
        let user = yaml::parse(&text).map_err(|e| {
            format!("配置文件 {shown} 不是合法的 YAML，请检查缩进和标点。\n细节：{e}")
        })?;
        let mut user = match user {
            Value::Null => Map::default(),
            Value::Map(m) => m,
            other => {
                return Err(format!(
                    "配置文件 {shown} 的顶层应该是一组键值，现在是 {}。",
                    other.type_name()
                ));
            }
        };
        fix_yaml_on(&mut user);
        let mut root = merge(&DEFAULTS, user);
        for (key, label) in SECTIONS {
            if root.get(key).and_then(Value::as_map).is_none() {
                return Err(format!("{label} 应该是一组设置，请检查 {shown}。"));
            }
        }
        for (var, section, key) in [
            ("P115_COOKIE", "p115", "cookie"),
            ("UPILOT_SOURCE", "paths", "source"),
            ("UPILOT_TARGET_ROOT", "paths", "target_root"),
        ] {
            let val = env::var(var).unwrap_or_default();
            if !val.trim().is_empty()
                && let Some(m) = root.get_mut(section).and_then(Value::as_map_mut)
            {
                m.insert(key, Value::Str(val.trim().into()));
            }
        }
        let cfg = Self {
            root: Value::Map(root),
            path: path.into(),
        };
        let (errors, _) = cfg.inspect();
        if !errors.is_empty() {
            let lines: Vec<_> = errors.iter().map(|e| format!("- {e}")).collect();
            return Err(format!(
                "配置有问题，没法启动：\n{}\n请检查 {shown}。",
                lines.join("\n")
            ));
        }
        Ok(cfg)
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
            if cur.as_map().is_none() {
                *cur = Value::Map(Map::default());
            }
            let Value::Map(m) = cur else { return };
            if !m.contains(part) {
                m.insert(part, Value::Null);
            }
            let Some(next) = m.get_mut(part) else { return };
            cur = next;
        }
        *cur = value;
    }

    /// 写回配置文件。
    pub fn save(&self) -> std::io::Result<()> {
        let body = self.root.as_map().map(yaml::dump).unwrap_or_default();
        let head = "# 本文件由界面保存生成（字段说明见 config.example.yaml）\n";
        replace_file(&self.path, &format!("{head}{body}"))
    }

    /// 文字类设置：没写、写成空都返回空串。
    pub fn text(&self, key: &str) -> String {
        match self.root.dig(key) {
            Some(v) if v.truthy() => v.to_string(),
            _ => String::new(),
        }
    }

    /// 数字类设置：没写或写成 null 时用默认值。
    pub fn number(&self, key: &str) -> f64 {
        let default = || {
            let section = key.split_once('.')?;
            DEFAULTS.get(section.0)?.dig(section.1)?.to_f64()
        };
        self.root
            .dig(key)
            .and_then(Value::to_f64)
            .or_else(default)
            .unwrap_or(0.0)
    }

    /// 整数类设置，小数部分舍去。
    pub fn integer(&self, key: &str) -> i64 {
        self.number(key) as i64
    }

    /// 开关类设置。带引号的 "false"、"no" 也算关：Python 版会当成开，而有的开关会删文件。
    pub fn flag(&self, key: &str) -> bool {
        match self.root.dig(key) {
            Some(Value::Str(s)) => {
                ["1", "true", "on", "yes"].contains(&s.trim().to_lowercase().as_str())
            }
            Some(v) => v.truthy(),
            None => false,
        }
    }

    /// 是不是「秒传优先，超时后普通上传」。空着、写错的都按「仅秒传」：普通上传要花上行流量。
    pub fn allow_upload(&self) -> bool {
        self.text("upload.mode").trim().to_lowercase() == "rapid_then_upload"
    }

    /// 列表类设置。面板和启动检查都允许写成一行「.mkv, .mp4」，这里一并拆开。
    pub fn list(&self, key: &str) -> Vec<String> {
        let items: Vec<String> = match self.root.dig(key) {
            Some(Value::List(l)) => l.iter().map(Value::to_string).collect(),
            Some(Value::Str(s)) => s
                .split(|c: char| c.is_whitespace() || ",，;；".contains(c))
                .map(String::from)
                .collect(),
            _ => Vec::new(),
        };
        items.into_iter().filter(|s| !s.trim().is_empty()).collect()
    }

    /// 启动时要打出来的提醒（监控目录还不在、还没填 cookie 等）。
    pub fn warnings(&self) -> Vec<String> {
        self.inspect().1
    }

    /// 检查配置，返回 (错误, 警告)。有错误就不该启动。
    fn inspect(&self) -> (Vec<String>, Vec<String>) {
        let mut errors = Vec::new();
        let mut warnings = Vec::new();
        for f in FIELDS.iter() {
            match self.root.dig(&f.key) {
                None | Some(Value::Null) => {}
                Some(raw) => check_field(f, raw, &mut errors, &mut warnings),
            }
        }

        let src = self.text("paths.source");
        let src = src.trim();
        if src.is_empty() {
            errors.push(
                "没有指定监控目录（paths.source）。请在配置里填，或设环境变量 UPILOT_SOURCE。"
                    .into(),
            );
        } else if !Path::new(src).is_dir() {
            warnings.push(format!(
                "监控目录还不存在：{src}。目录挂上来之前不会处理文件。"
            ));
        }
        match self.root.dig("state.db") {
            None | Some(Value::Null | Value::Str(_)) => {}
            Some(v) => errors.push(format!(
                "状态库路径（state.db）应该是文字路径，现在是 {}。",
                v.type_name()
            )),
        }
        if self.text("p115.cookie").trim().is_empty()
            && self.text("p115.cookie_from").trim().is_empty()
        {
            warnings.push(
                "还没有 115 登录凭证（p115.cookie 为空）。可以在面板里粘贴，或设置环境变量 P115_COOKIE。"
                    .into(),
            );
        }
        (errors, warnings)
    }
}

/// YAML 1.1 把不带引号的键 `on` 读成布尔 True，手写的 `on: both` 会落到键 "True" 上。
/// 两个键都在时（旧版面板保存过的文件）以 'on' 为准，那才是一直实际生效的值。
fn fix_yaml_on(user: &mut Map) {
    if let Some(notify) = user.get_mut("notify").and_then(Value::as_map_mut)
        && let Some(v) = notify.remove("True")
        && !notify.contains("on")
    {
        notify.insert("on", v);
    }
}

fn check_field(f: &Field, raw: &Value, errors: &mut Vec<String>, warnings: &mut Vec<String>) {
    let name = format!("{}（{}）", f.label, f.key);
    let shown = raw.py_repr();
    match f.kind.as_str() {
        "int" | "float" => {
            let Some(num) = raw.to_f64() else {
                errors.push(format!("{name} 应该是数字，现在是 {shown}。"));
                return;
            };
            if !num.is_finite() {
                errors.push(format!("{name} 不能是无穷大或非数字。"));
                return;
            }
            if f.kind == "int" && num.fract().abs() > 1e-9 {
                errors.push(format!("{name} 应该是整数，现在是 {shown}。"));
                return;
            }
            // 超出设置页范围只警告；真会跑不起来的值才拦（比如并发 0 会卡住）
            let hard = match f.key.as_str() {
                "scan.interval_seconds" if num < 1.0 => Some("至少是 1 秒"),
                "scan.stable_rounds" | "upload.concurrency" if num < 1.0 => Some("至少是 1"),
                "http.port" if !(1.0..=65535.0).contains(&num) => Some("应在 1 到 65535 之间"),
                "scan.min_size_mb" if num < 0.0 => Some("不能是负数"),
                _ => None,
            };
            if let Some(rule) = hard {
                errors.push(format!("{name} {rule}，现在是 {raw}。"));
                return;
            }
            if let Some(lo) = f.min.filter(|lo| num < *lo) {
                warnings.push(format!("{name} 建议至少是 {lo}，现在是 {raw}，仍会启动。"));
            }
            if let Some(hi) = f.max.filter(|hi| num > *hi) {
                warnings.push(format!("{name} 建议不超过 {hi}，现在是 {raw}，仍会启动。"));
            }
        }
        "bool" => {
            let ok = match raw {
                Value::Bool(_) => true,
                Value::Int(_) | Value::Float(_) => matches!(raw.to_f64(), Some(0.0 | 1.0)),
                Value::Str(s) => ["true", "false", "yes", "no", "on", "off", "1", "0"]
                    .contains(&s.trim().to_lowercase().as_str()),
                _ => false,
            };
            if !ok {
                errors.push(format!("{name} 应该是 true 或 false，现在是 {shown}。"));
            }
        }
        "list" => {
            let ok = match raw {
                Value::Str(_) => true,
                Value::List(l) => !l
                    .iter()
                    .any(|x| matches!(x, Value::List(_) | Value::Map(_))),
                _ => false,
            };
            if !ok {
                errors.push(format!(
                    "{name} 应该是一串文字（列表或逗号分隔），现在格式不对。"
                ));
            }
        }
        "select" => {
            if !f.options.is_empty() && !f.options.contains(&raw.to_string().trim().to_string()) {
                warnings.push(format!(
                    "{name} 的值 {shown} 不在可选范围（{}），程序会按默认值处理。",
                    f.options.join(" / ")
                ));
            }
        }
        "map" => {
            let Value::List(items) = raw else {
                errors.push(format!("{name} 应该是列表，每一项包含 from 和 to。"));
                return;
            };
            for (i, item) in items.iter().enumerate() {
                if item.dig("from").is_none() || item.dig("to").is_none() {
                    errors.push(format!(
                        "{name} 第 {} 条格式不对，需要同时有 from 和 to。",
                        i + 1
                    ));
                }
            }
        }
        _ => {}
    }
}

/// 扫描要用的设置，已经规整成可以直接比较的形式。
#[derive(Clone, Debug)]
pub struct ScanSettings {
    pub source: String,
    pub ignore_suffixes: HashSet<String>,
    /// 空 = 不过滤
    pub include_suffixes: HashSet<String>,
    pub exclude_dirs: Vec<String>,
    pub stable_rounds: i64,
    pub min_bytes: f64,
    pub interval_seconds: u64,
}

impl ScanSettings {
    pub fn new(cfg: &Config) -> Self {
        let lower = |key| {
            cfg.list(key)
                .iter()
                .map(|s| s.to_lowercase())
                .collect::<HashSet<_>>()
        };
        Self {
            source: cfg.text("paths.source"),
            ignore_suffixes: lower("scan.ignore_suffixes"),
            include_suffixes: lower("scan.include_suffixes"),
            exclude_dirs: cfg
                .list("scan.exclude_dirs")
                .iter()
                .map(|d| d.trim_matches(['/', '\\']).replace('\\', "/"))
                .filter(|d| !d.is_empty())
                .collect(),
            stable_rounds: cfg.number("scan.stable_rounds") as i64,
            min_bytes: cfg.number("scan.min_size_mb") * 1024.0 * 1024.0,
            interval_seconds: cfg.integer("scan.interval_seconds").max(2) as u64,
        }
    }
}

pub(crate) const GIB: f64 = 1024.0 * 1024.0 * 1024.0;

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
}

impl UploadSettings {
    pub fn new(cfg: &Config) -> Self {
        let items = |key| match cfg.root.dig(key) {
            Some(Value::List(l)) => l.as_slice(),
            _ => &[],
        };
        let field = |item: &Value, key| match item.dig(key) {
            Some(v) if v.truthy() => v.to_string(),
            _ => String::new(),
        };
        // 两种写法：{after_hours: 24, interval_seconds: 3600} 或 [24, 3600]；写错的条目跳过
        let step = |item: &Value| {
            let (hours, secs) = match item {
                Value::List(l) => (l.first()?, l.get(1)?),
                other => (other.dig("after_hours")?, other.dig("interval_seconds")?),
            };
            let (hours, secs) = (hours.to_f64()?, secs.to_f64()? as i64);
            (hours >= 0.0 && secs > 0).then_some((hours * 3600.0, secs))
        };
        let mut long_backoff: Vec<_> = items("retry.long_backoff")
            .iter()
            .filter_map(step)
            .collect();
        long_backoff.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
        Self {
            source: cfg.text("paths.source"),
            target_root: cfg.text("paths.target_root"),
            map: items("paths.map")
                .iter()
                .map(|i| (field(i, "from"), field(i, "to")))
                .collect(),
            stable_rounds: cfg.integer("scan.stable_rounds"),
            concurrency: cfg.integer("upload.concurrency").clamp(1, 64) as usize,
            min_interval: cfg.number("upload.init_min_interval").max(0.0),
            transient_retries: cfg.integer("upload.transient_retries").clamp(0, 10) as u32,
            delete_after: cfg.flag("upload.delete_after_upload"),
            cleanup: cfg.flag("upload.cleanup_previous_versions"),
            cleanup_dry: cfg.flag("upload.cleanup_dry_run"),
            cleanup_max: match cfg.integer("upload.cleanup_max_delete") {
                0 => 3,
                n => n,
            },
            title_match: TitleMatch::parse(&cfg.text("upload.cleanup_title_match")),
            retry_interval: cfg.integer("retry.interval_seconds"),
            retry_max_count: cfg.integer("retry.max_count"),
            long_interval: match cfg.integer("retry.long_interval_seconds") {
                0 => 900,
                n => n,
            },
            long_backoff,
            allow_upload: cfg.allow_upload(),
            small_bytes: cfg.number("upload.small_file_mb") * 1024.0 * 1024.0,
            retry_max_hours: cfg.number("retry.max_hours"),
            max_bytes: (cfg.number("upload.max_file_gb").max(0.0) * GIB) as i64,
            part_size: cfg.integer("upload.partsize_mb").clamp(1, 5 * 1024) as u64 * 1024 * 1024,
            oss_endpoint: cfg.text("upload.oss_endpoint"),
            notify: NotifySettings::new(cfg),
        }
    }

    /// 短间隔的次数用完之后，隔多久再问一次。只会比 `long_interval` 更慢。
    pub fn long_wait(&self, age: f64) -> i64 {
        self.long_backoff
            .iter()
            .filter(|(after, _)| age >= *after)
            .map(|(_, secs)| *secs)
            .fold(self.long_interval, i64::max)
    }
}

/// 从别的程序的配置文件里找出 115 cookie（如 symedia 的 config.yaml）。找不到返回 None。
pub fn find_cookie(text: &str) -> Option<String> {
    let data = yaml::parse(text)
        .ok()
        .or_else(|| Some(serde_json::from_str::<serde_json::Value>(text).ok()?.into()));
    data.and_then(|d| cookie_text(&d).or_else(|| cookie_fields(&d)))
        .or_else(|| {
            // 文件语法怪、解析不了时，直接在文本里找
            static RE: LazyLock<Regex> = LazyLock::new(|| {
                Regex::new(r#"UID=[^\s"']{2,}?(?:;\s*(?:CID|KID|SEID)=[^"']+)+"#).unwrap()
            });
            let m = RE.find(text).ok()??;
            Some(m.as_str().trim().to_string())
        })
}

fn children(v: &Value) -> Vec<&Value> {
    match v {
        Value::Map(m) => m.0.iter().map(|(_, v)| v).collect(),
        Value::List(l) => l.iter().collect(),
        _ => Vec::new(),
    }
}

/// 一整串写在一起的 cookie
fn cookie_text(v: &Value) -> Option<String> {
    match v {
        Value::Str(s) if s.contains("UID=") && (s.contains("CID=") || s.contains("SEID=")) => {
            Some(s.trim().into())
        }
        _ => children(v).into_iter().find_map(cookie_text),
    }
}

/// 分成 UID / CID / SEID / KID 几项写的 cookie
fn cookie_fields(v: &Value) -> Option<String> {
    if let Value::Map(m) = v
        && ((m.contains("UID") && m.contains("CID")) || m.contains("SEID"))
    {
        let parts: Vec<_> = ["UID", "CID", "SEID", "KID"]
            .iter()
            .filter_map(|k| Some(format!("{k}={}", m.get(k)?)))
            .collect();
        return Some(parts.join("; "));
    }
    children(v).into_iter().find_map(cookie_fields)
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
        assert!(e.contains("应该是数字，现在是 'abc'。"), "{e}");
        assert!(load("scan: 3\n").unwrap_err().contains("扫描（scan）"));
    }
}
