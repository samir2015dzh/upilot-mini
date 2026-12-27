//! 常驻服务：定时扫描、派发、备份状态库、同步 cookie。对应 `app/main.py` 的 `run_service`。

use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use log::{debug, error, info, warn};

use crate::client::Client;
use crate::cloud::{P115, Simulated};
use crate::config::{Config, ScanSettings, UploadSettings, find_cookie};
use crate::scanner;
use crate::store::Store;
use crate::uploader::Uploader;

const LOG: &str = "upilot";
const BACKUP_EVERY: Duration = Duration::from_secs(86400);
/// 备份失败（磁盘满、没权限）后多久再试
const BACKUP_RETRY: Duration = Duration::from_secs(3600);
/// 隔多久核对一次云端有没有同集多份
const SWEEP_EVERY: Duration = Duration::from_secs(300);
const COOKIE_SYNC_EVERY: Duration = Duration::from_secs(60);
/// 退出时最多等在途任务多久。docker stop 默认 10 秒后强杀，留 2 秒收尾
const SHUTDOWN_GRACE: Duration = Duration::from_secs(8);

/// 从 `p115.cookie_from` 指定的文件同步 cookie。文件没动就不重读。
struct CookieSource {
    path: String,
    seen: Option<(SystemTime, u64)>,
    checked: Option<Instant>,
}

impl CookieSource {
    fn poll(&mut self) -> Option<String> {
        if self.path.is_empty()
            || self
                .checked
                .is_some_and(|t| t.elapsed() < COOKIE_SYNC_EVERY)
        {
            return None;
        }
        self.checked = Some(Instant::now());
        let read = || -> std::io::Result<_> {
            let md = fs::metadata(&self.path)?;
            Ok((md.modified()?, md.len()))
        };
        let stamp = read()
            .inspect_err(|e| debug!(target: LOG, "cookie 来源读不到（{}）：{e}", self.path))
            .ok()?;
        if self.seen.replace(stamp) == Some(stamp) {
            return None;
        }
        find_cookie(&String::from_utf8_lossy(&fs::read(&self.path).ok()?))
    }
}

fn backup_due(path: &str) -> bool {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_none_or(|age| age >= BACKUP_EVERY)
}

/// 一直运行到 `stop` 置位。`connect` 用 cookie 建 115 客户端；`dry_run` 时不联网也不删文件。
pub fn run(
    cfg: &Config,
    store: Arc<Store>,
    dry_run: bool,
    stop: &AtomicBool,
    connect: impl Fn(&str) -> Client,
) {
    let scan = ScanSettings::new(cfg);
    let mut upload = UploadSettings::new(cfg);
    if dry_run {
        warn!(target: LOG, "dry-run 模式：不联网、不消耗流量、不删文件，只验证扫描/去重/SHA1/目录映射/状态机");
        upload.delete_after = false;
    }
    for (on, what) in [
        (cfg.flag("notify.enabled"), "通知"),
        (cfg.flag("http.enabled"), "网页面板"),
    ] {
        if on && !dry_run {
            warn!(target: LOG, "Rust 版还没有{what}，这项设置暂时不起作用");
        }
    }

    if upload.cleanup && !cfg.flag("upload.cleanup_dry_run") && !dry_run {
        warn!(target: LOG, "Rust 版的洗版清理目前只演练：会记下本该清掉哪些旧版，不会真的删除云端文件");
    }

    let uploader = Uploader::start(upload.clone(), store.clone());
    let mut cookie = cfg.text("p115.cookie").trim().to_string();
    let mut source = CookieSource {
        path: cfg.text("p115.cookie_from").trim().into(),
        seen: None,
        checked: None,
    };
    let use_cookie = |cookie: &str| {
        uploader.connect(Arc::new(P115::new(connect(cookie), store.clone(), &upload)));
    };
    if dry_run {
        uploader.connect(Arc::new(Simulated::default()));
    } else if !cookie.is_empty() {
        use_cookie(&cookie);
    }

    let interval = Duration::from_secs(scan.interval_seconds);
    info!(target: LOG, "开始监控 {} → 115:{}（扫描间隔 {}s，并发 {}）",
          upload.source, upload.target_root, scan.interval_seconds, upload.concurrency);
    let backup_path = format!("{}.bak", cfg.text("state.db"));
    let mut backup_tried: Option<Instant> = None;
    let mut told_no_cookie = false;
    let mut swept: Option<Instant> = None;

    while !stop.load(Ordering::Relaxed) {
        let sum = uploader.take_summary();
        if sum.checked > 0 {
            info!(target: LOG, "秒传校验汇总：上一轮校验 {} 个，命中 {} 个，未命中 {} 个",
                  sum.checked, sum.hit, sum.checked - sum.hit);
        }
        if !dry_run
            && let Some(fresh) = source.poll()
            && fresh != cookie
        {
            info!(target: LOG, "已从 {} 同步 115 cookie（长度 {}）", source.path, fresh.len());
            cookie = fresh;
            use_cookie(&cookie);
        }
        if !uploader.connected() && !told_no_cookie {
            told_no_cookie = true;
            warn!(target: LOG, "还没有 115 cookie：先只扫描、不上传。填好 p115.cookie 后重启，\
                  或配置 p115.cookie_from 自动同步");
        }

        let mut round = || -> crate::error::Result<()> {
            scanner::scan_once(&store, &scan)?;
            if uploader.connected() {
                uploader.dispatch()?;
                if swept.is_none_or(|t| t.elapsed() >= SWEEP_EVERY) {
                    swept = Some(Instant::now());
                    uploader.spawn_sweep();
                }
            }
            Ok(())
        };
        if let Err(e) = round() {
            error!(target: LOG, "本轮扫描/调度出错：{e}");
        }

        if !dry_run
            && backup_tried.is_none_or(|t| t.elapsed() >= BACKUP_RETRY)
            && backup_due(&backup_path)
        {
            backup_tried = Some(Instant::now());
            match store.backup(&backup_path) {
                Ok(size) => info!(target: LOG, "状态库已备份：{backup_path}（{:.1} MB）",
                                  size as f64 / 1024.0 / 1024.0),
                Err(e) => warn!(target: LOG, "状态库备份失败（不影响上传）：{e}"),
            }
        }

        let next = Instant::now() + interval;
        while Instant::now() < next && !stop.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(200));
        }
    }

    info!(target: LOG, "收到退出信号，停止派发新任务");
    let left = uploader.stop(SHUTDOWN_GRACE);
    if left > 0 {
        warn!(target: LOG, "{left} 个任务没在 {} 秒内结束（状态已落库，下次启动接着做）",
              SHUTDOWN_GRACE.as_secs());
    }
    match store.counts_text() {
        Ok(text) => info!(target: LOG, "已停止。统计：{text}"),
        Err(e) => warn!(target: LOG, "已停止。读不了统计：{e}"),
    }
}
