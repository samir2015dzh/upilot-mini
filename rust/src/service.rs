//! 常驻服务：定时扫描、派发、备份状态库、同步 cookie。对应 `app/main.py` 的 `run_service`。

use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

use log::{debug, error, info, warn};

use crate::auth::Failures;
use crate::client::Client;
use crate::cloud::{Cloud, P115, Simulated};
use crate::config::{Config, ScanSettings, UploadSettings, find_cookie};
use crate::control::Control;
use crate::panel::Panel;
use crate::scanner;
use crate::store::{Store, now};
use crate::uploader::Uploader;
use crate::value::Value;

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
#[derive(Default)]
struct CookieSource {
    path: String,
    seen: Option<(SystemTime, u64)>,
    checked: Option<Instant>,
}

impl CookieSource {
    fn poll(&mut self, path: &str) -> Option<String> {
        if self.path != path {
            *self = Self {
                path: path.into(),
                ..Self::default()
            };
        }
        if path.is_empty()
            || self
                .checked
                .is_some_and(|t| t.elapsed() < COOKIE_SYNC_EVERY)
        {
            return None;
        }
        self.checked = Some(Instant::now());
        let read = || -> std::io::Result<_> {
            let md = fs::metadata(path)?;
            Ok((md.modified()?, md.len()))
        };
        let stamp = read()
            .inspect_err(|e| debug!(target: LOG, "cookie 来源读不到（{path}）：{e}"))
            .ok()?;
        if self.seen.replace(stamp) == Some(stamp) {
            return None;
        }
        find_cookie(&String::from_utf8_lossy(&fs::read(path).ok()?))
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
/// 面板启动不了时返回说明。
pub fn run(
    cfg: Config,
    store: Arc<Store>,
    dry_run: bool,
    stop: &AtomicBool,
    connect: impl Fn(&str) -> Client,
) -> Result<(), String> {
    let upload_settings = |cfg: &Config| {
        let mut upload = UploadSettings::new(cfg);
        // 模拟的命中并没有真的传上去，绝不能照设置删掉源文件
        upload.delete_after &= !dry_run;
        upload
    };
    if dry_run {
        warn!(target: LOG, "dry-run 模式：不联网、不消耗流量、不删文件，只验证扫描/去重/SHA1/目录映射/状态机");
    }
    let mut upload = upload_settings(&cfg);
    if !dry_run && cfg.flag("notify.enabled") {
        warn!(target: LOG, "Rust 版还没有通知，这项设置暂时不起作用");
    }
    if !dry_run && upload.cleanup && !cfg.flag("upload.cleanup_dry_run") {
        warn!(target: LOG, "Rust 版的洗版清理目前只演练：会记下本该清掉哪些旧版，不会真的删除云端文件");
    }

    let backup_path = format!("{}.bak", cfg.text("state.db"));
    let uploader = Uploader::start(upload.clone(), store.clone());
    let simulated = dry_run.then(|| Arc::new(Simulated::default()));
    let reconnect = |cfg: &Config, upload: &UploadSettings| {
        let cookie = cfg.text("p115.cookie");
        let cloud: Option<Arc<dyn Cloud>> = match (&simulated, cookie.trim()) {
            (Some(s), _) => Some(s.clone()),
            (None, "") => {
                warn!(target: LOG, "还没有 115 cookie：先只扫描、不上传。在面板「设置 → 115 账号」粘贴 cookie，\
                      或配置 p115.cookie_from / 环境变量 P115_COOKIE，保存后自动开始");
                None
            }
            (None, cookie) => Some(Arc::new(P115::new(connect(cookie), store.clone(), upload))),
        };
        uploader.connect(cloud);
    };
    reconnect(&cfg, &upload);

    info!(target: LOG, "开始监控 {} → 115:{}（扫描间隔 {}s，并发 {}）", upload.source, upload.target_root,
          ScanSettings::new(&cfg).interval_seconds, upload.concurrency);
    let with_panel = cfg.flag("http.enabled");
    let control = Arc::new(Control::new(cfg));
    control.beat();
    if with_panel {
        let panel = Panel {
            control: control.clone(),
            store: store.clone(),
            uploader: uploader.clone(),
            dry_run,
            failures: Failures::default(),
        };
        panel.start()?;
    }

    let mut source = CookieSource::default();
    let mut backup_tried: Option<Instant> = None;
    let mut swept: Option<Instant> = None;

    while !stop.load(Ordering::Relaxed) {
        control.beat();
        let sum = uploader.take_summary();
        if sum.checked > 0 {
            info!(target: LOG, "秒传校验汇总：上一轮校验 {} 个，命中 {} 个，未命中 {} 个",
                  sum.checked, sum.hit, sum.checked - sum.hit);
        }
        if !dry_run {
            sync_cookie(&control, &mut source);
        }

        let (paused, reload, sweep_now, first) = {
            let mut s = control.state();
            if std::mem::take(&mut s.scan_now) {
                info!(target: LOG, "收到界面指令：立即扫描");
            }
            // 暂停时先留着，恢复后再处理
            let first = if s.paused {
                None
            } else {
                s.process_first.take()
            };
            let reload = std::mem::take(&mut s.reload);
            (s.paused, reload, std::mem::take(&mut s.sweep_now), first)
        };
        // 设置每轮重读，面板上改了马上生效
        let cfg = control.config();
        let fresh = upload_settings(&cfg);
        if fresh != upload {
            upload = fresh;
            uploader.configure(upload.clone());
        }
        if reload {
            info!(target: LOG, "配置已更新：重建 115 客户端");
            reconnect(&cfg, &upload);
        }
        let scan = ScanSettings::new(&cfg);

        let round = || -> crate::error::Result<()> {
            scanner::scan_once(&store, &scan)?;
            {
                let mut s = control.state();
                s.rounds += 1;
                s.last_scan = Some(now());
            }
            if !uploader.connected() {
                return Ok(());
            }
            if let Some(path) = &first {
                info!(target: LOG, "界面指定立即处理：{path}");
                uploader.process_first(path);
            }
            if !paused {
                uploader.dispatch()?;
            }
            Ok(())
        };
        if let Err(e) = round() {
            error!(target: LOG, "本轮扫描/调度出错：{e}");
        }

        if uploader.connected() && (sweep_now || swept.is_none_or(|t| t.elapsed() >= SWEEP_EVERY)) {
            swept = Some(Instant::now());
            let started = uploader.spawn_sweep(sweep_now);
            if sweep_now && started {
                info!(target: LOG, "同集巡检（界面触发）：已开始核对云端同集");
            } else if sweep_now {
                info!(target: LOG, "同集巡检（界面触发）：没有开始（上一轮还在跑，或洗版清理没开）");
            }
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

        let interval = Duration::from_secs(scan.interval_seconds);
        control.wait(interval, || stop.load(Ordering::Relaxed));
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
    Ok(())
}

/// 从别的程序同步 cookie，写进配置文件。写不进去也照用，只是重启后要重新同步。
fn sync_cookie(control: &Control, source: &mut CookieSource) {
    let cfg = control.config();
    let from = cfg.text("p115.cookie_from");
    let Some(fresh) = source.poll(from.trim()) else {
        return;
    };
    if fresh == cfg.text("p115.cookie") {
        return;
    }
    let saved = control.edit_config(|cfg| {
        cfg.set("p115.cookie", Value::Str(fresh.clone()));
        Ok(())
    });
    if saved.is_err() {
        control.set_cookie_in_memory(&fresh);
    }
    info!(target: LOG, "已从 {} 同步 115 cookie（长度 {}）", from.trim(), fresh.len());
    control.state().reload = true;
}
