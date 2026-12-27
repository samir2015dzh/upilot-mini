//! 给 `tests/parity.py` 用的小工具：从标准输入读样本，把 Rust 版的结果按行打出来。

use std::io::{BufWriter, Read, Write, stdin, stdout};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use upilot_mini::cipher::{UploadInit, decrypt, hex};
use upilot_mini::client::Client;
use upilot_mini::cloud::upload_target;
use upilot_mini::config::{Config, UploadSettings, find_cookie};
use upilot_mini::episode::{
    TitleMatch, group_same_episode, parse_episode, titles_compatible, version_score,
};
use upilot_mini::store::Store;
use upilot_mini::uploader::wait_text;
use upilot_mini::value::Value;
use upilot_mini::{error, logging, service, yaml};

fn json(line: &str) -> Value {
    serde_json::from_str::<serde_json::Value>(line)
        .unwrap()
        .into()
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
            let map = match v.dig("map") {
                Some(Value::List(l)) => l.as_slice(),
                _ => &[],
            };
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
    service::run(&cfg, store, false, &stop, |cookie| {
        Client::new(cookie).with_gateway(gateway)
    });
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let cmd = args.get(1).map_or("", String::as_str);
    if cmd == "run" {
        return run_service(&args[2]);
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
