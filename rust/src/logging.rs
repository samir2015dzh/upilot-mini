//! 日志格式与 Python 版一致：`2026-12-27 10:00:00,123 INFO    upilot.scan | 内容`，写到标准输出。

use std::collections::VecDeque;
use std::io::Write;
use std::sync::Mutex;

use log::{Level, LevelFilter, Log, Metadata, Record};
use serde_json::{Value as Json, json};

use crate::store::now;

/// 面板「运行日志」看的最近这些条，重启就清空
const KEEP: usize = 400;
static RECENT: Mutex<VecDeque<Json>> = Mutex::new(VecDeque::new());

struct Stdout;

impl Log for Stdout {
    fn enabled(&self, _: &Metadata) -> bool {
        true // 级别由 log::set_max_level 统一过滤
    }

    fn log(&self, r: &Record) {
        let level = match r.level() {
            Level::Error => "ERROR",
            Level::Warn => "WARNING",
            Level::Info => "INFO",
            Level::Debug | Level::Trace => "DEBUG",
        };
        {
            let mut recent = RECENT.lock().unwrap();
            if recent.len() >= KEEP {
                recent.pop_front();
            }
            recent.push_back(json!({
                "t": now(), "level": level, "name": r.target(), "msg": r.args().to_string(),
            }));
        }
        let time = chrono::Local::now().format("%Y-%m-%d %H:%M:%S,%3f");
        // 管道断了（docker logs 被关）也不能让上传停下来，所以忽略写失败
        let _ = writeln!(
            std::io::stdout().lock(),
            "{time} {level:<7} {} | {}",
            r.target(),
            r.args()
        );
    }

    fn flush(&self) {}
}

/// 最近 `n` 条日志，旧的在前。
pub fn recent(n: usize) -> Vec<Json> {
    let all = RECENT.lock().unwrap();
    all.iter()
        .skip(all.len().saturating_sub(n))
        .cloned()
        .collect()
}

pub fn init(level: &str) {
    log::set_max_level(match level.to_uppercase().as_str() {
        "DEBUG" | "NOTSET" => LevelFilter::Debug,
        "WARNING" | "WARN" => LevelFilter::Warn,
        "ERROR" | "CRITICAL" | "FATAL" => LevelFilter::Error,
        _ => LevelFilter::Info,
    });
    let _ = log::set_logger(&Stdout); // 只会在重复初始化时失败
}
