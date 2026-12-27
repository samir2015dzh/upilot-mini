//! 命令行入口。

use std::fs;
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use signal_hook::consts::{SIGINT, SIGTERM};
use upilot_mini::client::Client;
use upilot_mini::config::{Config, ScanSettings};
use upilot_mini::store::Store;
use upilot_mini::{logging, scanner, service};

const USAGE: &str = "\
用法：
  upilot-mini [run]            监控目录并秒传（只秒传，不会真的上传）
  upilot-mini [run] --dry-run  离线自检：不联网，模拟 115，也不改动真实的状态库和文件
  upilot-mini scan-once        只扫一遍目录后退出

Rust 版还在移植中，扫码登录、网页面板、通知和洗版清理请继续用 Python 版。";

/// (退出码, 说明)。配置问题是 2，与 Python 版相同。
type Failure = (u8, String);

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = match args[..] {
        [] | ["run"] => run(false),
        ["--dry-run"] | ["run", "--dry-run"] | ["--dry-run", "run"] => run(true),
        ["scan-once"] => scan_once(),
        ["-h" | "--help"] => {
            println!("{USAGE}");
            Ok(())
        }
        ["-V" | "--version"] => {
            println!("{}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        _ => Err((2, USAGE.into())),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err((code, msg)) => {
            eprintln!("{msg}");
            ExitCode::from(code)
        }
    }
}

/// 读配置、初始化日志，返回配置和状态库路径。
fn load() -> Result<(Config, String), Failure> {
    let cfg = Config::load().map_err(|e| (2, e))?;
    logging::init(&cfg.text("log_level"));
    for w in cfg.warnings() {
        log::warn!(target: "upilot", "{w}");
    }
    let db = cfg.text("state.db");
    if db.is_empty() {
        return Err((2, "没有指定状态库路径（state.db）。".into()));
    }
    Ok((cfg, db))
}

fn db_error(db: &str, e: impl std::fmt::Display) -> Failure {
    (1, format!("状态库 {db} 出错：{e}"))
}

fn scan_once() -> Result<(), Failure> {
    let (cfg, db) = load()?;
    let err = |e| db_error(&db, e);
    let store = Store::open(&db).map_err(err)?;
    let n = scanner::scan_once(&store, &ScanSettings::new(&cfg)).map_err(err)?;
    let counts = store.counts_text().map_err(err)?;
    println!("本轮触及 {n} 个文件，当前统计：{counts}");
    Ok(())
}

fn run(dry_run: bool) -> Result<(), Failure> {
    let (cfg, db) = load()?;
    if cfg.text("upload.mode").trim().to_lowercase() == "rapid_then_upload" {
        let msg = "Rust 版还不支持普通上传（upload.mode: rapid_then_upload）。\n\
                   请继续用 Python 版，或把 upload.mode 改成 rapid_only。";
        return Err((2, msg.into()));
    }
    let stop = Arc::new(AtomicBool::new(false));
    for sig in [SIGTERM, SIGINT] {
        signal_hook::flag::register(sig, stop.clone())
            .map_err(|e| (1, format!("注册退出信号失败：{e}")))?;
    }
    if !dry_run {
        let store = Store::open(&db).map_err(|e| db_error(&db, e))?;
        service::run(&cfg, Arc::new(store), false, &stop, Client::new);
        return Ok(());
    }
    // 模拟的「已上传」写进真库，那些文件就永远不会再传了：拷一份来用，退出时删掉
    let dir = std::env::temp_dir().join(format!("upilot-dry-run-{}", std::process::id()));
    let result = simulate(&cfg, &db, &dir, &stop);
    let _ = fs::remove_dir_all(&dir);
    result
}

fn simulate(cfg: &Config, db: &str, dir: &Path, stop: &AtomicBool) -> Result<(), Failure> {
    let copy = dir.join("state.db").to_string_lossy().into_owned();
    fs::create_dir_all(dir).map_err(|e| (1, format!("建不了临时目录 {}：{e}", dir.display())))?;
    if Path::new(db).exists() {
        let real = Store::open(db).map_err(|e| db_error(db, e))?;
        real.backup(&copy).map_err(|e| db_error(db, e))?;
    }
    let store = Store::open(&copy).map_err(|e| db_error(&copy, e))?;
    service::run(cfg, Arc::new(store), true, stop, Client::new);
    Ok(())
}
