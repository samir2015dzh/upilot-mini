//! 日志格式与 Python 版一致：`2026-12-27 10:00:00,123 INFO    upilot.scan | 内容`，写到标准输出。

use std::io::Write;

use log::{Level, LevelFilter, Log, Metadata, Record};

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
        let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S,%3f");
        // 管道断了（docker logs 被关）也不能让上传停下来，所以忽略写失败
        let _ = writeln!(
            std::io::stdout().lock(),
            "{now} {level:<7} {} | {}",
            r.target(),
            r.args()
        );
    }

    fn flush(&self) {}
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
