//! 给 `tests/parity.py` 用的小工具：从标准输入读样本，把 Rust 版的结果按行打出来。

use std::io::{BufWriter, Read, Write, stdin, stdout};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use upilot_mini::cipher::{UploadInit, decrypt, hex};
use upilot_mini::cleanup::{Entry, LocalTimes, Plan, after_upload, duplicates};
use upilot_mini::client::Client;
use upilot_mini::cloud::{Cloud, Rapid, upload_target};
use upilot_mini::config::{Config, UploadSettings, find_cookie};
use upilot_mini::episode::{
    TitleMatch, group_same_episode, parse_episode, titles_compatible, version_score,
};
use upilot_mini::store::{Record, Store, Uploaded};
use upilot_mini::uploader::{Uploader, wait_text};
use upilot_mini::value::Value;
use upilot_mini::{error, logging, login, service, yaml};

fn json(line: &str) -> Value {
    serde_json::from_str::<serde_json::Value>(line)
        .unwrap()
        .into()
}

fn list<'a>(v: &'a Value, key: &str) -> &'a [Value] {
    match v.dig(key) {
        Some(Value::List(l)) => l,
        _ => &[],
    }
}

fn show(r: Result<Plan, String>) -> String {
    match r {
        Ok(p) => {
            let id = |e: &Entry| format!("{}#{}", e.name, e.fid.as_deref().unwrap_or_default());
            let removed: Vec<_> = p.removed.iter().map(id).collect();
            format!("{} ← {} | {}", p.kept, removed.join(" + "), p.basis)
        }
        Err(note) => note,
    }
}

/// 洗版的判断：`after` 是传完一个文件之后，`dups` 是巡检一个目录。
fn cleanup_case(cmd: &str, v: &Value) -> String {
    let text = |v: &Value, k: &str| v.dig(k).map(Value::to_string).unwrap_or_default();
    let num = |v: &Value, k: &str| v.dig(k).and_then(Value::to_f64).unwrap_or(0.0);
    let records: Vec<_> = list(v, "records")
        .iter()
        .map(|r| Uploaded {
            path: text(r, "path"),
            size: num(r, "size") as i64,
            mtime: num(r, "mtime"),
            created_at: num(r, "created_at"),
            file_id: text(r, "file_id"),
        })
        .collect();
    let entries: Vec<_> = list(v, "rows").iter().map(Entry::new).collect();
    let (max, mode) = (num(v, "max") as i64, TitleMatch::parse(&text(v, "mode")));
    let local = || LocalTimes::new(&records);
    if cmd == "dups" {
        let all = duplicates(&entries, max, mode, local);
        let all = all
            .into_iter()
            .map(|(key, n, r)| format!("{key} {n} {}", show(r)));
        return all.collect::<Vec<_>>().join(" ; ");
    }
    let files: Vec<_> = entries.into_iter().filter(|e| e.fid.is_some()).collect();
    after_upload(
        &files,
        &text(v, "name"),
        &text(v, "uploaded"),
        max,
        mode,
        local,
    )
    .transpose()
    .map_or("没有旧版本".into(), show)
}

/// 用 JSON 描述的云端目录树，列不出来的目录是 null。
struct Tree(Value, Arc<Store>, Mutex<Vec<String>>);

impl Cloud for Tree {
    fn ensure_dir(&self, dir: &str) -> error::Result<i64> {
        panic!("巡检不能建目录：{dir}")
    }
    fn forget_dir(&self, _: &str) {}
    fn cached_dir(&self, dir: &str) -> error::Result<Option<i64>> {
        Ok(self.1.dir_id(dir)?)
    }
    fn list(&self, id: i64) -> error::Result<Vec<Entry>> {
        match self.0.dig(&id.to_string()) {
            Some(Value::List(rows)) => Ok(rows.iter().map(Entry::new).collect()),
            _ => Err(error::Error::Other("列不出来".into())),
        }
    }
    fn rapid(&self, _: &str, _: i64, _: &str, _: i64) -> error::Result<Rapid> {
        panic!("巡检不能上传")
    }
    fn upload(&self, _: &Record, _: &str, _: i64) -> error::Result<String> {
        panic!("巡检不能上传")
    }
    fn trash(&self, id: &str) -> error::Result<()> {
        self.2.lock().unwrap().push(id.into());
        Ok(())
    }
}

/// 在 `db` 上做一次巡检，结果写进 `replacements` 表。返回扫了多少个目录和删掉的文件 id。
fn sweep_case(v: &Value) -> String {
    let text = |k: &str| v.dig(k).map(Value::to_string).unwrap_or_default();
    let store = Arc::new(Store::open(&text("db")).unwrap());
    let cfg = UploadSettings {
        target_root: text("root"),
        cleanup: true,
        cleanup_max: v.dig("max").and_then(error::to_int).unwrap(),
        title_match: TitleMatch::parse(&text("mode")),
        ..Default::default()
    };
    let cloud = Tree(
        v.dig("tree").unwrap().clone(),
        store.clone(),
        Mutex::default(),
    );
    let since = v.dig("since").and_then(Value::to_f64);
    let up = Uploader::start(cfg, store);
    let dirs = up.sweep(&cloud, since).unwrap();
    format!("{dirs} {}", cloud.2.lock().unwrap().join(","))
}

/// 上传流程用到的几个纯函数，一行一个 JSON 样本。
fn upload_case(cmd: &str, line: &str) -> Option<String> {
    let v = json(line);
    let text = |k: &str| v.dig(k).map(Value::to_string).unwrap_or_default();
    let int = |k: &str| v.dig(k).and_then(error::to_int).unwrap_or(0);
    Some(match cmd {
        "seal" => {
            let init = UploadInit {
                user_id: text("userid"),
                user_key: text("userkey"),
                app_version: text("appversion"),
                file_name: text("filename"),
                file_id: text("fileid"),
                file_size: int("filesize") as u64,
                target: text("target"),
                sign_key: text("sign_key"),
                sign_val: text("sign_val"),
            };
            let (token, body) = init.seal(int("t") as u32);
            format!("{token}\t{}", hex(body))
        }
        "decrypt" => {
            let raw = text("hex");
            let raw: Vec<u8> = (0..raw.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&raw[i..i + 2], 16).unwrap())
                .collect();
            decrypt(&raw).map_or("ERROR".into(), hex)
        }
        "check" => match error::check(v) {
            Ok(v) => format!("ok\t{}", error::rate_limited(&v)),
            Err(e) => format!(
                "{e}\t{}\t{}\t{}\t{}",
                e.is_auth(),
                e.is_rate_limited(),
                e.is_soft_busy(),
                e.is_transient()
            ),
        },
        "target" => {
            let map = list(&v, "map");
            let field = |m: &Value, k| m.dig(k).map(Value::to_string).unwrap_or_default();
            let cfg = UploadSettings {
                source: text("source"),
                target_root: text("root"),
                map: map
                    .iter()
                    .map(|m| (field(m, "from"), field(m, "to")))
                    .collect(),
                ..Default::default()
            };
            upload_target(&text("file"), &cfg)
        }
        "after" | "dups" => cleanup_case(cmd, &v),
        "sweep" => sweep_case(&v),
        "wait" => wait_text(v.dig("s")?.to_f64()?),
        "cookie" => find_cookie(&text("text")).unwrap_or_default(),
        _ => return None,
    })
}

/// 跑整个服务，但请求都投到 `gateway`。正式程序没有这个入口，cookie 只会发给 115。
fn run_service(gateway: &str) {
    let cfg = Config::load().unwrap();
    logging::init(&cfg.text("log_level"));
    let stop = Arc::new(AtomicBool::new(false));
    signal_hook::flag::register(signal_hook::consts::SIGTERM, stop.clone()).unwrap();
    let store = Arc::new(Store::open(&cfg.text("state.db")).unwrap());
    service::run(cfg, store, false, &stop, |cookie| {
        Client::new(cookie).with_gateway(gateway)
    })
    .unwrap();
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let cmd = args.get(1).map_or("", String::as_str);
    if cmd == "run" {
        return run_service(&args[2]);
    }
    if cmd == "login" {
        let client = Client::new("").with_gateway(&args[2]);
        if let Err(e) = login::run(&Config::load().unwrap(), &client) {
            println!("{e}");
            std::process::exit(1);
        }
        return;
    }
    let mode = TitleMatch::parse(args.get(2).map_or("", String::as_str));
    let mut out = BufWriter::new(stdout().lock());
    if cmd == "config" {
        // 路径走 UPILOT_CONFIG，与正式程序相同
        let text = match Config::load() {
            Ok(c) => format!("{}\n{}", c.root().py_repr(), c.warnings().join("\n")),
            Err(e) => format!("ERROR {e}"),
        };
        writeln!(out, "{text}").unwrap();
        return;
    }
    let mut input = String::new();
    stdin().read_to_string(&mut input).unwrap();
    if cmd == "yaml" {
        // 样本之间用 NUL 隔开
        for doc in input.split('\0') {
            let r = yaml::parse(doc).map_or_else(|_| "ERROR".into(), |v| v.py_repr());
            writeln!(out, "{r}").unwrap();
        }
        return;
    }
    if cmd == "dump" {
        // 一行一份 JSON；写出来的 YAML 之间用 NUL 隔开
        for line in input.lines() {
            let Value::Map(m) =
                Value::from(serde_json::from_str::<serde_json::Value>(line).unwrap())
            else {
                panic!("顶层应当是键值表：{line}")
            };
            write!(out, "{}\0", yaml::dump(&m)).unwrap();
        }
        return;
    }
    for line in input.lines() {
        if line.starts_with('{')
            && let Some(r) = upload_case(cmd, line)
        {
            writeln!(out, "{r}").unwrap();
            continue;
        }
        let names: Vec<&str> = line.split('\t').collect();
        let r = match cmd {
            "episode" => {
                let ep = parse_episode(line);
                let (key, title, tokens) = ep.map_or_else(Default::default, |e| {
                    let tokens: Vec<String> = e.tokens().into_iter().collect();
                    (e.key(), e.title, tokens.join("|"))
                });
                format!("{key}\t{title}\t{tokens}\t{}", version_score(line))
            }
            "titles" => match (parse_episode(names[0]), parse_episode(names[1])) {
                (Some(a), Some(b)) => titles_compatible(&a, &b, mode).to_string(),
                _ => "none".into(),
            },
            "group" => format!("{:?}", group_same_episode(&names, mode)),
            other => panic!("不认识的命令：{other}"),
        };
        writeln!(out, "{r}").unwrap();
    }
}
