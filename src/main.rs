//! 命令行入口。

use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use signal_hook::consts::{SIGINT, SIGTERM};
use signal_hook::iterator::Signals;
use upilot_mini::client::Client;
use upilot_mini::config::{Config, ScanSettings, port_file};
use upilot_mini::control::Control;
use upilot_mini::scanner::Scanner;
use upilot_mini::store::Store;
use upilot_mini::{logging, service};

const USAGE: &str = "\
用法：
  upilot-mini [run]            监控目录，自动传到 115
  upilot-mini [run] --dry-run  离线自检：不联网，模拟 115，也不改动真实的状态库和文件
  upilot-mini login            扫码登录，把 cookie 写进配置文件
  upilot-mini scan-once        只扫一遍目录后退出
  upilot-mini healthcheck      检查正在运行的服务是否正常，给容器用";

/// (退出码, 说明)。配置问题是 2。
type Failure = (u8, String);

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = match args[..] {
        [] | ["run"] => run(false),
        ["--dry-run"] | ["run", "--dry-run"] | ["--dry-run", "run"] => run(true),
        ["login"] => login(),
        ["scan-once"] => scan_once(),
        ["healthcheck"] => healthcheck(),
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

fn login() -> Result<(), Failure> {
    let cfg = Config::load().map_err(|e| (2, e))?;
    upilot_mini::login::run(&cfg, &Client::new("")).map_err(|e| (1, e))
}

fn scan_once() -> Result<(), Failure> {
    let (cfg, db) = load()?;
    let err = |e| db_error(&db, e);
    let store = Store::open(&db).map_err(err)?;
    let n = Scanner::default()
        .scan(&store, &ScanSettings::new(&cfg), true)
        .map_err(err)?;
    let counts = store.counts_text().map_err(err)?;
    println!("本轮触及 {n} 个文件，当前统计：{counts}");
    Ok(())
}

/// 先试实际监听的端口，再试配置里的：面板上改了端口、还没重启时两者不同。
fn healthcheck() -> Result<(), Failure> {
    let cfg = Config::load().map_err(|e| (2, e))?;
    if !cfg.flag("http.enabled") {
        println!("没有启用面板，跳过检查");
        return Ok(());
    }
    let real = fs::read_to_string(port_file(cfg.path())).unwrap_or_default();
    let mut last = String::new();
    for port in [real.trim(), &cfg.integer("http.port").to_string()] {
        if port.is_empty() {
            continue;
        }
        match check_health(port) {
            Ok(answer) if answer.contains(" 200 ") => return Ok(()),
            Ok(answer) => last = format!("端口 {port}：{}", answer.trim()),
            Err(e) => last = format!("端口 {port} 连不上：{e}"),
        }
    }
    Err((1, format!("健康检查没通过：{last}")))
}

fn check_health(port: &str) -> std::io::Result<String> {
    let wait = Some(Duration::from_secs(5));
    let mut s = TcpStream::connect(format!("127.0.0.1:{port}"))?;
    s.set_read_timeout(wait)?;
    s.set_write_timeout(wait)?;
    s.write_all(b"GET /health HTTP/1.0\r\n\r\n")?;
    let mut answer = String::new();
    s.take(4096).read_to_string(&mut answer)?;
    Ok(answer)
}

fn run(dry_run: bool) -> Result<(), Failure> {
    let (cfg, db) = load()?;
    let control = Arc::new(Control::new(cfg));
    let mut signals =
        Signals::new([SIGTERM, SIGINT]).map_err(|e| (1, format!("注册退出信号失败：{e}")))?;
    let ctl = control.clone();
    thread::spawn(move || signals.forever().for_each(|_| ctl.stop()));
    if !dry_run {
        let store = Store::open(&db).map_err(|e| db_error(&db, e))?;
        return service::run(control, Arc::new(store), false, Client::new).map_err(|e| (1, e));
    }
    // 模拟的「已上传」写进真库，那些文件就永远不会再传了：拷一份来用，退出时删掉
    let dir = std::env::temp_dir().join(format!("upilot-dry-run-{}", std::process::id()));
    let result = simulate(control, &db, &dir);
    let _ = fs::remove_dir_all(&dir);
    result
}

fn simulate(control: Arc<Control>, db: &str, dir: &Path) -> Result<(), Failure> {
    let copy = dir.join("state.db").to_string_lossy().into_owned();
    fs::create_dir_all(dir).map_err(|e| (1, format!("建不了临时目录 {}：{e}", dir.display())))?;
    if Path::new(db).exists() {
        let real = Store::open(db).map_err(|e| db_error(db, e))?;
        real.backup(&copy).map_err(|e| db_error(db, e))?;
    }
    let store = Store::open(&copy).map_err(|e| db_error(&copy, e))?;
    service::run(control, Arc::new(store), true, Client::new).map_err(|e| (1, e))
}
