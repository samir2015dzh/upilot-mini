//! 命令行入口。目前只移植了 `scan-once`，其余命令仍用 Python 版。

use std::process::ExitCode;

use upilot_mini::config::{Config, ScanSettings};
use upilot_mini::store::Store;
use upilot_mini::value::str_repr;
use upilot_mini::{logging, scanner};

const USAGE: &str = "\
用法：upilot-mini scan-once    只扫一遍目录后退出

Rust 版还在移植中，监控上传（run）、扫码登录（login）和 --dry-run 请继续用 Python 版。";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args[..] {
        ["scan-once"] => match scan_once() {
            Ok(()) => ExitCode::SUCCESS,
            Err((code, msg)) => {
                eprintln!("{msg}");
                ExitCode::from(code)
            }
        },
        ["-h" | "--help"] => {
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
        ["-V" | "--version"] => {
            println!("{}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        _ => {
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
    }
}

/// 出错时返回 (退出码, 说明)：配置问题是 2，与 Python 版相同。
fn scan_once() -> Result<(), (u8, String)> {
    let cfg = Config::load().map_err(|e| (2, e))?;
    logging::init(&cfg.text("log_level"));
    for w in cfg.warnings() {
        log::warn!(target: "upilot", "{w}");
    }
    let db = cfg.text("state.db");
    if db.is_empty() {
        return Err((2, "没有指定状态库路径（state.db）。".into()));
    }
    let db_err = |e| (1, format!("状态库 {db} 出错：{e}"));
    let mut store = Store::open(&db).map_err(db_err)?;
    let n = scanner::scan_once(&mut store, &ScanSettings::new(&cfg)).map_err(db_err)?;
    let counts: Vec<_> = store
        .counts()
        .map_err(db_err)?
        .iter()
        .map(|(status, c)| format!("{}: {c}", str_repr(status)))
        .collect();
    println!("本轮触及 {n} 个文件，当前统计：{{{}}}", counts.join(", "));
    Ok(())
}
