//! 单个文件的流程：等稳定 → 算 SHA1 → 秒传；没命中就排队，过一阵再问。
//!
//! 「仅秒传」模式一直问下去，任何情况下都不会真的上传文件内容。
//! 「秒传优先」模式里，小文件没命中、或者问够了次数，就转普通上传（`Uploader::upload`）。

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use log::{Level, error, info, log, warn};
use serde_json::{Value, json};

use crate::cleanup::SweepState;
use crate::cloud::{Cloud, base_name, upload_target};
use crate::config::{GIB, UploadSettings};
use crate::digest::{matches, same_file, sha1_of, stat};
use crate::error::{Error, Result, Stage};
use crate::notify::Via;
use crate::scanner::still_writing;
use crate::store::{GONE, Record, Store, now};

const LOG: &str = "upilot.upload";
/// 登录失效后隔多久试探一次
const AUTH_PROBE: f64 = 300.0;
/// 限流冷却：从 1 分钟起，每次翻倍，最长 1 小时
const RATE_LIMIT_BASE: f64 = 60.0;
const RATE_LIMIT_CAP: f64 = 3600.0;
/// 只算 SHA1、不联网的状态。登录失效或限流期间照常处理
const OFFLINE: [&str; 2] = ["待处理", "处理中"];
/// 连续异常这么多次才标成「错误」
const MAX_ERRORS: u32 = 3;
/// 同时发几条通知。对方建 strm、刮削时回得慢，一条条排队会越积越多
const NOTIFIERS: usize = 4;
/// 每次每个状态最多排多少个进队列，排空了再接着取
const DISPATCH_LIMIT: usize = 100;

/// 登录失效或限流时合上的断路器：全体暂停联网，到时间只放一个文件去试探。
#[derive(Clone)]
struct Gate {
    /// 什么时候开始的，和 115 给的原因，面板上显示用
    since: f64,
    message: String,
    next_probe: f64,
    /// 被放行去试探的文件
    probe: Option<String>,
    /// 连续第几次限流
    streak: i32,
    /// 是巡检时撞上的，没有文件在等着试探
    by_sweep: bool,
}

/// 一轮里秒传校验的次数。
#[derive(Clone, Copy, Default)]
pub struct Summary {
    pub checked: u32,
    pub hit: u32,
}

#[derive(Default)]
pub(crate) struct Shared {
    queue: VecDeque<String>,
    /// 库里可能还有没排进来的，队列空了就再取一批
    more: bool,
    /// 排队中和处理中的文件，同一个文件不会同时处理两次
    active: HashSet<String>,
    errors: HashMap<String, u32>,
    auth_fail: Option<Gate>,
    rate_limit: Option<Gate>,
    summary: Summary,
    pub(crate) cloud: Option<Arc<dyn Cloud>>,
    pub(crate) stopping: bool,
    pub(crate) sweep: SweepState,
    cfg: Arc<UploadSettings>,
    /// 等着发的通知：(本地路径, 云端路径, 怎么传的)，和正在发的条数
    notes: VecDeque<(String, String, Via)>,
    notifying: usize,
    notifiers: usize,
    /// 工作线程总数和正在干活的个数。并发数调小后多出来的线程只是闲着
    workers: usize,
    busy: usize,
}

impl Shared {
    fn clear_queue(&mut self) {
        self.more = false;
        for path in std::mem::take(&mut self.queue) {
            self.active.remove(&path);
        }
    }

    /// 起作用的那个断路器。登录失效优先：cookie 都无效时去试限流没有意义
    fn gate(&mut self) -> Option<&mut Gate> {
        self.auth_fail.as_mut().or(self.rate_limit.as_mut())
    }

    /// 把下次试探的时间拨到现在。
    #[cfg(test)]
    pub(crate) fn probe_now(&mut self) {
        self.gate().unwrap().next_probe = 0.0;
    }
}

pub struct Uploader {
    pub(crate) store: Arc<Store>,
    shared: Mutex<Shared>,
    wake: Condvar,
    /// 洗版移进回收站的文件 id。从列目录到删完一直锁着：上传后的清理和巡检各看各的列表，
    /// 判断又不一样时，会把同一集的两份都删掉
    pub(crate) trashed: Mutex<HashSet<String>>,
    /// 正在后台复制字幕、海报
    pub(crate) copying: AtomicBool,
}

/// 把等待秒数说成人话。
pub fn wait_text(seconds: f64) -> String {
    let s = seconds.max(0.0).round_ties_even();
    let unit = |n: f64| ((s / n).round_ties_even() as i64).max(1);
    if s < 90.0 {
        format!("{s} 秒")
    } else if s < 3600.0 {
        format!("{} 分钟", unit(60.0))
    } else if s < 48.0 * 3600.0 {
        format!("{} 小时", unit(3600.0))
    } else {
        format!("{} 天", unit(86400.0))
    }
}

/// 限流冷却秒数：一半固定，一半随机，免得冷却结束时一起冲出去。
fn rate_limit_wait(streak: i32) -> f64 {
    let full = (RATE_LIMIT_BASE * 2f64.powi(streak.clamp(0, 16))).min(RATE_LIMIT_CAP);
    full / 2.0 + fastrand::f64() * full / 2.0
}

fn minutes(seconds: f64) -> i64 {
    ((seconds + 59.0) / 60.0).floor().max(1.0) as i64
}

fn finished(status: &str) -> bool {
    matches!(status, "已上传" | "错误")
}

fn head(text: String) -> String {
    text.chars().take(200).collect()
}

impl Uploader {
    /// 建好并启动 `upload.concurrency` 个工作线程。
    pub fn start(cfg: UploadSettings, store: Arc<Store>) -> Arc<Self> {
        let up = Arc::new(Self {
            store,
            shared: Mutex::default(),
            wake: Condvar::new(),
            trashed: Mutex::default(),
            copying: AtomicBool::default(),
        });
        up.configure(cfg);
        up
    }

    /// 换成新的设置。正在处理的文件按原来的做完。
    pub fn configure(self: &Arc<Self>, cfg: UploadSettings) {
        let mut s = self.shared();
        while s.workers < cfg.concurrency {
            s.workers += 1;
            let up = self.clone();
            thread::spawn(move || up.work());
        }
        while cfg.notify.enabled && s.notifiers < NOTIFIERS {
            s.notifiers += 1;
            let up = self.clone();
            thread::spawn(move || up.send_notes());
        }
        s.cfg = Arc::new(cfg);
        self.wake.notify_all();
    }

    pub(crate) fn cfg(&self) -> Arc<UploadSettings> {
        self.shared().cfg.clone()
    }

    pub(crate) fn shared(&self) -> MutexGuard<'_, Shared> {
        self.shared.lock().unwrap()
    }

    /// 换一个 115 客户端（cookie 更新了），并放开断路器，马上重新试。
    /// None 是没有 cookie：排着的文件留着，等有了再继续。
    pub fn connect(&self, cloud: Option<Arc<dyn Cloud>>) {
        let mut s = self.shared();
        s.cloud = cloud;
        s.auth_fail = None;
        s.rate_limit = None;
        self.wake.notify_all();
    }

    /// 115 登录失效时是开始时间和原因，正常是 null。
    pub fn auth_status(&self) -> Value {
        let s = self.shared();
        let show = |g: &Gate| json!({"since": g.since, "message": g.message});
        s.auth_fail.as_ref().map_or(Value::Null, show)
    }

    /// 被 115 限流时还要等多久，正常是 null。
    pub fn rate_status(&self) -> Value {
        let s = self.shared();
        s.rate_limit.as_ref().map_or(Value::Null, |g| {
            json!({
                "since": g.since, "message": g.message, "streak": g.streak,
                "retry_in": (g.next_probe - now()).max(0.0),
            })
        })
    }

    pub fn connected(&self) -> bool {
        self.shared().cloud.is_some()
    }

    /// 取走上一轮的校验计数。
    pub fn take_summary(&self) -> Summary {
        std::mem::take(&mut self.shared().summary)
    }

    /// 不再开始新文件，等正在处理的做完、排着的通知发完。返回到时间还没做完的文件数，
    /// 它们的状态都已落库，下次启动会接着做。
    pub fn stop(&self, grace: Duration) -> usize {
        let deadline = Instant::now() + grace;
        let mut s = self.shared();
        s.stopping = true;
        s.clear_queue();
        self.wake.notify_all();
        while !s.active.is_empty() || !s.notes.is_empty() || s.notifying > 0 {
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            s = self.wake.wait_timeout(s, left).unwrap().0;
        }
        s.active.len()
    }

    /// 暂停：排着的不再开始，正在处理的照常做完。
    pub fn pause(&self) {
        self.shared().clear_queue();
    }

    // ---------- 调度 ----------

    /// 插到最前面处理。已经在排队的挪到前面，正在处理的不动。
    pub fn process_first(&self, path: &str) {
        let mut s = self.shared();
        let queued = s.queue.iter().position(|p| p == path);
        if let Some(i) = queued {
            s.queue.remove(i);
        } else if !s.active.insert(path.into()) {
            return;
        }
        s.queue.push_front(path.into());
        self.wake.notify_all();
    }

    /// 把该处理的文件排进队列。中断在任何中间状态的文件都会被重新捡起来。
    pub fn dispatch(&self) -> Result<()> {
        const WAITING: [&str; 7] = [
            "待处理",
            "处理中",
            "待秒传",
            "秒传中",
            "待上传",
            "上传中",
            "待重试",
        ];
        let (stable, probing) = {
            let mut s = self.shared();
            s.more = false;
            let stable = s.cfg.stable_rounds;
            let gap = if s.auth_fail.is_some() {
                AUTH_PROBE
            } else {
                RATE_LIMIT_BASE
            };
            let probing = s.gate().map(|gate| {
                let due = now() >= gate.next_probe;
                if due {
                    gate.next_probe = now() + gap;
                }
                due
            });
            (stable, probing)
        };
        for status in WAITING {
            let retry = status == "待重试"; // 只有它要等到时间
            let probe = !OFFLINE.contains(&status) && probing.is_some();
            let limit = match probing {
                _ if !probe => DISPATCH_LIMIT,
                Some(true) if retry => 1,
                _ => continue,
            };
            let paths = self.store.by_status(status, limit, retry, stable)?;
            let mut s = self.shared();
            let full = paths.len() == DISPATCH_LIMIT;
            for path in paths {
                if probe && let Some(gate) = s.gate() {
                    gate.probe = Some(path.clone());
                }
                if s.active.insert(path.clone()) {
                    s.queue.push_back(path);
                    s.more |= full;
                }
            }
            // 发通知的线程也等在这里，只叫醒一个的话可能叫错
            self.wake.notify_all();
        }
        Ok(())
    }

    fn work(&self) {
        loop {
            let (path, cloud) = {
                let mut s = self.shared();
                loop {
                    if s.stopping {
                        return;
                    }
                    if s.busy < s.cfg.concurrency
                        && let Some(cloud) = s.cloud.clone()
                        && let Some(path) = s.queue.pop_front()
                    {
                        s.busy += 1;
                        break (path, cloud);
                    }
                    if s.more && s.queue.is_empty() {
                        drop(s);
                        if let Err(e) = self.dispatch() {
                            error!(target: LOG, "取不出要处理的文件：{e}");
                        }
                        s = self.shared();
                        continue;
                    }
                    s = self.wake.wait(s).unwrap();
                }
            };
            let result = self.process(&path, &*cloud).or_else(|e| {
                let current = self.shared().cloud.clone();
                if e.is_auth() && !current.is_some_and(|c| Arc::ptr_eq(&c, &cloud)) {
                    // 请求发出后 cookie 换过了：失效的是旧的，别拿它挡住新的
                    return self.retry_at(&path, now(), "115 cookie 刚更新，马上再试");
                }
                self.on_error(&path, &e)
            });
            let ok = result.is_ok();
            if let Err(e) = result {
                // 连出错状态都写不进库：文件留在原状态，下一轮会再捡起来
                error!(target: LOG, "处理 {path} 出错，且状态没写进库：{e}");
            }
            let mut s = self.shared();
            s.active.remove(&path);
            s.more &= ok; // 库写不进去时别一直取同一批
            s.busy -= 1;
            drop(s);
            self.wake.notify_all();
        }
    }

    /// 发通知的线程。退出时也把排着的发完，由 `stop` 限定最多等多久。
    fn send_notes(&self) {
        loop {
            let (path, cloud_path, via, cfg) = {
                let mut s = self.shared();
                loop {
                    if let Some((path, cloud_path, via)) = s.notes.pop_front() {
                        s.notifying += 1;
                        break (path, cloud_path, via, s.cfg.clone());
                    }
                    if s.stopping {
                        return;
                    }
                    s = self.wake.wait(s).unwrap();
                }
            };
            let note = match cfg.notify.send(&cloud_path, via) {
                Ok(info) => format!("｜已通知下游（{info}）"),
                Err(why) => format!("｜通知下游失败：{why}"),
            };
            if let Err(e) = self.store.add_note(&path, &note) {
                warn!(target: LOG, "通知结果没写进库：{path}：{e}");
            }
            self.shared().notifying -= 1;
            self.wake.notify_all();
        }
    }

    fn on_error(&self, path: &str, e: &Error) -> Result<()> {
        if e.is_auth() {
            return self.on_auth_failure(path, e);
        }
        if e.is_rate_limited() {
            return self.on_rate_limited(path, e);
        }
        if e.stage() == Some(Stage::Moving) {
            self.shared().errors.remove(path);
        }
        if e.stage() != Some(Stage::Stuck) && (e.is_busy() || e.is_unreachable()) {
            return self.defer(path, e);
        }
        // 一次异常就停太狠，不停又会每轮都重试：退避几次，连续失败才标「错误」
        let n = {
            let mut s = self.shared();
            let n = s.errors.get(path).copied().unwrap_or(0) + 1;
            if n >= MAX_ERRORS {
                s.errors.remove(path);
            } else {
                s.errors.insert(path.into(), n);
            }
            n
        };
        if n >= MAX_ERRORS {
            error!(target: LOG, "处理 {path} 连续 {n} 次异常，停止自动重试：{e}");
            let msg = format!("连续 {n} 次异常，已停止自动重试：{e}");
            return self.set(path, &[("status", &"错误"), ("message", &msg)]);
        }
        let wait = 30 * n;
        warn!(target: LOG, "处理 {path} 第 {n} 次异常，{wait} 秒后重试：{e}");
        self.retry_at(
            path,
            now() + f64::from(wait),
            &format!("第 {n} 次异常，{wait} 秒后重试：{e}"),
        )
    }

    fn set(&self, path: &str, columns: &[(&str, &dyn rusqlite::ToSql)]) -> Result<()> {
        Ok(self.store.set(path, columns)?)
    }

    fn retry_at(&self, path: &str, at: f64, message: &str) -> Result<()> {
        self.set(
            path,
            &[
                ("status", &"待重试"),
                ("next_retry_at", &at),
                ("message", &message),
            ],
        )
    }

    // ---------- 断路器 ----------

    /// 断路器合着时，除了被指定去试探的那个，其余联网的文件都推迟。返回 true 表示已推迟。
    fn hold(&self, path: &str) -> Result<bool> {
        let (auth, limit) = {
            let s = self.shared();
            (s.auth_fail.clone(), s.rate_limit.clone())
        };
        let blocked = |g: &Option<Gate>| {
            g.as_ref()
                .filter(|g| g.probe.as_deref() != Some(path))
                .map(|g| g.next_probe.max(now()))
        };
        let (at, message) = if let Some(at) = blocked(&auth) {
            let msg = "115 登录失效（cookie 过期？）：已暂停向 115 发请求，更新 cookie 后自动继续";
            (at, msg.to_string())
        } else if let Some(at) = blocked(&limit) {
            let msg = format!(
                "115 暂时限制访问：已暂停请求，约 {} 分钟后自动再试（不算重试次数）",
                minutes(at - now())
            );
            (at, msg)
        } else {
            return Ok(false);
        };
        match self.store.get(path)? {
            Some(rec) if !finished(&rec.status) && !OFFLINE.contains(&rec.status.as_str()) => {
                self.retry_at(path, at, &message)?;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    /// 登录失效了，或者正在限流冷却、还没到试探时间：巡检也得停。
    pub(crate) fn blocked(&self) -> bool {
        let s = self.shared();
        s.auth_fail.is_some() || s.rate_limit.as_ref().is_some_and(|g| now() < g.next_probe)
    }

    /// 巡检列出了目录：当初要是巡检撞上的限流，现在就算解除了。
    pub(crate) fn sweep_ok(&self) {
        let by_sweep = self
            .shared()
            .rate_limit
            .as_ref()
            .is_some_and(|g| g.by_sweep);
        if by_sweep {
            self.reopen();
        }
    }

    fn on_auth_failure(&self, path: &str, e: &Error) -> Result<()> {
        let at = now() + AUTH_PROBE;
        let first = {
            let mut s = self.shared();
            let since = s.auth_fail.as_ref().map(|g| g.since);
            s.auth_fail = Some(Gate {
                since: since.unwrap_or_else(now),
                message: head(e.to_string()),
                next_probe: at,
                probe: None,
                streak: 0,
                by_sweep: false,
            });
            since.is_none()
        };
        if first {
            error!(target: LOG, "115 登录失效（cookie 过期或被踢下线）：{}。已暂停向 115 发请求，\
                   请在面板「115 账号」更新 cookie；每 {AUTH_PROBE} 秒试探一次", head(e.to_string()));
        }
        self.retry_at(
            path,
            at,
            "115 登录失效（cookie 过期？）：请在面板「115 账号」更新 cookie；更新后会自动继续，不计入重试次数",
        )
    }

    pub(crate) fn on_rate_limited(&self, path: &str, e: &Error) -> Result<()> {
        let reason = head(e.detail());
        let (streak, wait) = {
            let mut s = self.shared();
            let (since, streak) = s
                .rate_limit
                .as_ref()
                .map_or_else(|| (now(), 0), |g| (g.since, g.streak + 1));
            let wait = rate_limit_wait(streak);
            s.rate_limit = Some(Gate {
                since,
                message: reason.clone(),
                next_probe: now() + wait,
                probe: None,
                streak,
                by_sweep: path.is_empty(),
            });
            (streak, wait)
        };
        let mins = minutes(wait);
        if streak == 0 {
            warn!(target: LOG, "115 暂时限制访问（限流或风控）：{reason}。已暂停向 115 发请求，\
                  约 {mins} 分钟后自动再试一次（不算重试次数）");
        } else {
            warn!(target: LOG, "115 仍在限制访问（第 {} 次），约 {mins} 分钟后再试：{reason}", streak + 1);
        }
        self.retry_at(
            path,
            now() + wait,
            &format!("115 暂时限制访问：约 {mins} 分钟后自动再试（不算重试次数）"),
        )
    }

    /// 115 正忙或连不上：只推迟这一个文件，不算重试次数。
    fn defer(&self, path: &str, e: &Error) -> Result<()> {
        let wait = 60.0 + fastrand::f64() * 30.0;
        let secs = wait as i64;
        let why = if e.stage() == Some(Stage::Moving) {
            "上传中断（会接着传）"
        } else if e.is_unreachable() {
            "连不上 115"
        } else {
            "115 正忙"
        };
        warn!(target: LOG, "{why}，{secs} 秒后重试 {}：{e}", base_name(path));
        let detail = if e.is_unreachable() {
            ""
        } else {
            "（上一个操作还没做完）"
        };
        self.retry_at(
            path,
            now() + wait,
            &format!("{why}{detail}，{secs} 秒后再试（不算重试次数）"),
        )
    }

    /// 115 正常回答了，说明登录有效、也没在限流。
    fn reopen(&self) {
        let mut s = self.shared();
        if s.auth_fail.take().is_some() {
            info!(target: LOG, "115 登录已恢复");
        }
        if s.rate_limit.take().is_some() {
            info!(target: LOG, "115 访问限制已解除，继续秒传");
        }
    }

    // ---------- 单个文件 ----------

    fn process(&self, path: &str, cloud: &dyn Cloud) -> Result<()> {
        if self.hold(path)? {
            return Ok(());
        }
        let Some(rec) = self.store.get(path)? else {
            return Ok(());
        };
        if finished(&rec.status) {
            return Ok(());
        }
        if !Path::new(path).exists() {
            return self.set(path, &[("status", &"错误"), ("message", &GONE)]);
        }
        if rec.status == "待上传" && !self.cfg().allow_upload {
            info!(target: LOG, "纯秒传：把「待上传」拉回重试队列：{}", base_name(path));
            return self.retry_at(path, now(), "纯秒传模式：不走普通上传，回到秒传重试队列");
        }
        let Some((rec, sha1)) = self.prepare(rec)? else {
            return Ok(());
        };
        // 断路器可能在算 SHA1 期间合上了
        if self.hold(path)? {
            return Ok(());
        }
        self.transfer(&rec, &sha1, cloud)?;
        self.shared().errors.remove(path);
        Ok(())
    }

    /// 算好 SHA1，状态推进到「待秒传」。文件还没写完或刚被换掉时返回 None。
    fn prepare(&self, rec: Record) -> Result<Option<(Record, String)>> {
        const WRITING: &str = "还在下载，暂不算 SHA1";
        let path = rec.path.clone();
        if let Some(sha1) = rec.sha1.clone().filter(|s| !s.is_empty()) {
            if !same_file(&path, &rec) {
                // 排队期间换过内容，算好的 SHA1 不是它的
                return self.requeue_changed(&path).map(|()| None);
            }
            if OFFLINE.contains(&rec.status.as_str()) {
                self.set(&path, &[("status", &"待秒传")])?;
            }
            return Ok(Some((rec, sha1)));
        }
        if !still_writing(&path) {
            self.set(&path, &[("status", &"处理中")])?;
            if let Some(sha1) = sha1_of(&rec, &self.store)? {
                self.set(&path, &[("status", &"待秒传"), ("sha1", &sha1)])?;
                return Ok(Some((rec, sha1)));
            }
        }
        if still_writing(&path) {
            info!(target: LOG, "还在下载（旁边有控制文件），暂不算 SHA1：{}", base_name(&path));
            self.store.recount(&path, WRITING)?;
        } else {
            self.requeue_changed(&path)?;
        }
        Ok(None)
    }

    /// 秒传；没命中又该普通上传时接着传。
    fn transfer(&self, rec: &Record, sha1: &str, cloud: &dyn Cloud) -> Result<()> {
        let (path, name) = (rec.path.as_str(), base_name(&rec.path));
        let cfg = self.cfg();
        let dir = upload_target(path, &cfg);
        let mut dir_id = cloud.ensure_dir(&dir)?;
        self.set(path, &[("target_dir", &dir), ("pid", &dir_id)])?;
        // 传到一半断掉的直接续传：云端只有半份，再问秒传必然不命中，白等好几轮
        if cfg.allow_upload
            && rec.breakpoint.is_some()
            && ["上传中", "待重试"].contains(&rec.status.as_str())
        {
            info!(target: LOG, "恢复被打断的分块上传（断点续传）：{name}");
            return self.upload(rec, sha1, &dir, dir_id, cloud);
        }
        self.set(path, &[("status", &"秒传中")])?;
        let answer = cloud.rapid(path, rec.size, sha1, dir_id);
        let answer = match answer {
            Ok(r) => {
                self.reopen();
                if r.hit {
                    Ok(r.file_id)
                } else {
                    Err((r.reason, "云端还没有相同文件".into()))
                }
            }
            // 这几种都不是「没命中」，不能推高重试次数，交给 on_error 分别处理
            Err(e) if e.is_passing() => return Err(e),
            Err(e) => {
                let text = e.to_string();
                if e.is_missing_dir() {
                    cloud.forget_dir(&dir);
                    dir_id = cloud.ensure_dir(&dir)?;
                    self.set(path, &[("pid", &dir_id)])?;
                } else {
                    warn!(target: LOG, "秒传请求失败，按没命中处理：{name}：{text}");
                }
                let shown = format!("115 的应答有问题（{}）", head(text.clone()));
                Err((text, shown))
            }
        };
        {
            let mut s = self.shared();
            s.summary.checked += 1;
            s.summary.hit += u32::from(answer.is_ok());
        }
        match answer {
            Ok(file_id) => self.finish(rec, &dir, dir_id, &file_id, Via::Rapid, cloud),
            Err((why, shown)) if self.on_miss(rec, &why, &shown)? => {
                self.upload(rec, sha1, &dir, dir_id, cloud)
            }
            Err(_) => Ok(()),
        }
    }

    /// 普通上传：真的把文件内容传上去。
    fn upload(
        &self,
        rec: &Record,
        sha1: &str,
        dir: &str,
        dir_id: i64,
        cloud: &dyn Cloud,
    ) -> Result<()> {
        let (path, name) = (rec.path.as_str(), base_name(&rec.path));
        let cfg = self.cfg();
        if !cfg.allow_upload {
            // 刚刚改成了「仅秒传」
            info!(target: LOG, "仅秒传模式，不普通上传：{name}");
            let message = "纯秒传模式：不走普通上传，回到秒传重试队列";
            return self.retry_at(path, now() + cfg.retry_interval as f64, message);
        }
        if cfg.max_bytes > 0 && rec.size > cfg.max_bytes {
            // 传多少都会在最后被拒，别白占上行
            let (gb, max) = (rec.size as f64 / GIB, cfg.max_bytes as f64 / GIB);
            warn!(target: LOG, "不普通上传（超过 115 单文件上限 {max:.0} GiB）：{name}（{gb:.1} GiB）");
            let message = format!(
                "文件 {gb:.1} GiB，超过普通上传上限 {max:.0} GiB（115 单文件限制），已跳过；秒传不受此限"
            );
            return self.set(path, &[("status", &"错误"), ("message", &message)]);
        }
        self.set(path, &[("status", &"上传中"), ("message", &"分块上传中")])?;
        match cloud.upload(rec, sha1, dir_id) {
            Ok(file_id) => {
                self.reopen();
                self.finish(rec, dir, dir_id, &file_id, Via::Upload, cloud)
            }
            // 传的过程中文件被换掉了：旧内容的断点没有意义
            Err(_) if !same_file(path, rec) => self.requeue_changed(path),
            Err(e) => {
                warn!(target: LOG, "分块上传失败（断点已保留，将退避后续传）：{path}：{}", e.detail());
                Err(e)
            }
        }
    }

    /// 文件已经在网盘里了：记下来，然后通知、洗版、删本地源文件。
    fn finish(
        &self,
        rec: &Record,
        dir: &str,
        dir_id: i64,
        file_id: &str,
        via: Via,
        cloud: &dyn Cloud,
    ) -> Result<()> {
        let (path, name) = (rec.path.as_str(), base_name(&rec.path));
        if !same_file(path, rec) {
            // 传上去的是旧内容。写成「已上传」的话，新内容就永远不会再处理了
            return self.requeue_changed(path);
        }
        let (mode, message) = match via {
            Via::Rapid => ("rapid", format!("秒传命中 → {dir}")),
            Via::Upload => ("normal", format!("分块上传完成 → {dir}")),
        };
        self.set(
            path,
            &[
                ("status", &"已上传"),
                ("progress", &100.0),
                ("file_id", &file_id),
                ("upload_mode", &mode),
                ("message", &message),
            ],
        )?;
        match via {
            Via::Rapid => info!(target: LOG, "秒传命中：{name} → {dir}（未消耗上行流量）"),
            Via::Upload => info!(target: LOG, "分块上传完成：{name} → {dir}"),
        }
        let cloud_path = format!("{}/{name}", dir.trim_end_matches('/'));
        if let Err(e) = self.make_strm(path, &cloud_path) {
            warn!(target: LOG, "strm 的结果没写进库（不影响上传）：{name}：{e}");
        }
        if self.cfg().notify.wants(via) {
            let mut s = self.shared();
            s.notes.push_back((path.into(), cloud_path, via));
            self.wake.notify_all();
        }
        if let Err(e) = self.clean_after_upload(path, dir, dir_id, file_id, cloud) {
            warn!(target: LOG, "洗版记录没写进库（不影响上传）：{name}：{e}");
        }
        if self.cfg().delete_after
            && let Err(e) = self.delete_source(rec)
        {
            warn!(target: LOG, "删除本地源文件失败（不影响上传）：{path}：{e}");
        }
        Ok(())
    }

    /// 没命中：排队等下次再问，或者转普通上传。返回 true 表示现在就该普通上传。
    /// `shown` 是面板上写的原因。
    fn on_miss(&self, rec: &Record, why: &str, shown: &str) -> Result<bool> {
        let cfg = self.cfg();
        let name = base_name(&rec.path);
        if cfg.allow_upload && (rec.size as f64) < cfg.small_bytes {
            let message = format!("秒传未命中（{why}），小文件直接上传");
            self.set(&rec.path, &[("status", &"待上传"), ("message", &message)])?;
            info!(target: LOG, "秒传未命中，小文件直接上传：{name}");
            return Ok(true);
        }
        // 重新读：处理期间用户可能点了「重新排队」把次数清零
        let cur = self.store.get(&rec.path)?;
        let cur = cur.as_ref().unwrap_or(rec);
        let count = cur.retry_count + 1;
        let first = cur
            .first_failed_at
            .filter(|t| *t != 0.0)
            .unwrap_or_else(now);
        let hours = (now() - first) / 3600.0;
        if cfg.allow_upload && (count > cfg.retry_max_count || hours >= cfg.retry_max_hours) {
            let tried = count - 1;
            let message = format!("秒传重试耗尽（{tried} 次 / {hours:.1}h），转普通上传");
            self.set(
                &rec.path,
                &[
                    ("status", &"待上传"),
                    ("retry_count", &count),
                    ("first_failed_at", &first),
                    ("message", &message),
                ],
            )?;
            info!(target: LOG, "秒传重试耗尽，转普通上传：{name}");
            return Ok(true);
        }
        let wait = if cfg.allow_upload || count <= cfg.retry_max_count {
            cfg.retry_interval
        } else {
            cfg.long_wait(now() - first)
        };
        let text = wait_text(wait as f64);
        let message = if cfg.allow_upload {
            format!("第 {count} 次重试已排入队列（只重发校验请求）")
        } else {
            format!("{shown}，约 {text}后再问（不会真上传，已问 {count} 次）")
        };
        self.set(
            &rec.path,
            &[
                ("status", &"待重试"),
                ("retry_count", &count),
                ("first_failed_at", &first),
                ("next_retry_at", &(now() + wait as f64)),
                ("message", &message),
            ],
        )?;
        // 之后每次都一样，只有第一次打 INFO，其余由每轮一行的汇总代替
        let level = if count == 1 {
            Level::Info
        } else {
            Level::Debug
        };
        log!(target: LOG, level, "秒传未命中，约 {text} 后第 {count} 次校验：{name}");
        Ok(false)
    }

    /// 处理期间文件被换掉了：清掉旧内容留下的一切，当作新文件重新排队。
    fn requeue_changed(&self, path: &str) -> Result<()> {
        let Ok(f) = stat(path) else {
            return self.set(path, &[("status", &"错误"), ("message", &GONE)]);
        };
        self.store.rescan.store(true, Ordering::Relaxed);
        let null = rusqlite::types::Null;
        self.set(
            path,
            &[
                ("status", &"待处理"),
                ("size", &f.size),
                ("mtime", &f.mtime),
                ("ino", &f.ino),
                ("sha1", &null),
                ("stable_count", &0),
                ("file_id", &null),
                ("progress", &0.0),
                ("speed", &0.0),
                ("upload_id", &null),
                ("upload_callback", &null),
                ("upload_oss_url", &null),
                ("upload_partsize", &null),
                ("upload_mode", &null),
                ("retry_count", &0),
                ("first_failed_at", &null),
                ("next_retry_at", &null),
                ("created_at", &now()),
                ("source_deleted", &0),
                (
                    "message",
                    &"上传期间文件被替换（洗版重下），已按新内容重新入队",
                ),
            ],
        )?;
        info!(target: LOG, "上传期间文件被替换，已重新入队：{}", base_name(path));
        Ok(())
    }

    /// 传完后删本地源文件（`upload.delete_after_upload`，默认关）。
    /// 只删监控目录里的普通文件，而且必须还是刚才秒传的那份。
    fn delete_source(&self, rec: &Record) -> std::result::Result<(), Box<dyn std::error::Error>> {
        let path = rec.path.as_str();
        let root = fs::canonicalize(&self.cfg().source)?;
        let real = fs::canonicalize(path)?;
        if real == root || !real.starts_with(&root) {
            warn!(target: LOG, "不删（不在监控目录内）：{path}");
            return Ok(());
        }
        if !fs::metadata(&real)?.is_file() {
            return Ok(());
        }
        if !matches(&stat(path)?, rec) {
            warn!(target: LOG, "不删（文件被换过）：{path}");
            self.requeue_changed(path).map_err(|e| e.to_string())?;
            return Ok(());
        }
        fs::remove_file(&real)?;
        info!(target: LOG, "已删除本地源文件：{path}");
        self.store.set(path, &[("source_deleted", &1)])?;
        self.store.add_note(path, "｜已删除本地源文件")?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cleanup::Entry;
    use crate::cloud::Rapid;
    use crate::store::ScanBatch;
    use std::path::PathBuf;

    type Reply = Box<dyn Fn(&str) -> Result<Rapid> + Send + Sync>;
    type Upload = Box<dyn Fn(&Record) -> Result<()> + Send + Sync>;

    /// 记下问过哪些文件，按给定的函数回答。
    struct Fake {
        reply: Reply,
        asked: Mutex<Vec<String>>,
        upload: Upload,
        uploaded: Mutex<Vec<String>>,
    }

    impl Fake {
        fn new(reply: impl Fn(&str) -> Result<Rapid> + Send + Sync + 'static) -> Self {
            Self {
                reply: Box::new(reply),
                asked: Mutex::default(),
                upload: Box::new(|_| panic!("这里不该普通上传")),
                uploaded: Mutex::default(),
            }
        }
    }

    impl Cloud for Fake {
        fn ensure_dir(&self, _: &str) -> Result<i64> {
            Ok(7)
        }
        fn cached_dir(&self, _: &str) -> Result<Option<i64>> {
            Ok(None)
        }
        fn list(&self, _: i64) -> Result<Vec<Entry>> {
            Ok(Vec::new())
        }
        fn rapid(&self, path: &str, _: i64, _: &str, _: i64) -> Result<Rapid> {
            self.asked.lock().unwrap().push(base_name(path).into());
            (self.reply)(path)
        }
        fn upload(&self, rec: &Record, _: &str, _: i64) -> Result<String> {
            self.uploaded
                .lock()
                .unwrap()
                .push(base_name(&rec.path).into());
            (self.upload)(rec).map(|()| "u".into())
        }
        fn trash(&self, _: &str) -> Result<()> {
            unreachable!()
        }
    }

    fn answer(hit: bool) -> Result<Rapid> {
        Ok(Rapid {
            hit,
            file_id: "f".into(),
            reason: String::new(),
        })
    }

    fn api_error(code: i64) -> Error {
        Error::Api(json!({"state": false, "errno": code}))
    }

    struct Bench {
        dir: tempfile::TempDir,
        up: Arc<Uploader>,
    }

    impl Bench {
        fn new(files: &[&str], delete_after: bool) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let db = dir.path().join("state.db");
            let store = Arc::new(Store::open(db.to_str().unwrap()).unwrap());
            fs::create_dir(dir.path().join("src")).unwrap();
            let cfg = UploadSettings {
                source: dir.path().join("src").to_string_lossy().into(),
                target_root: "/T".into(),
                concurrency: 2,
                retry_interval: 100,
                retry_max_count: 1,
                long_interval: 1000,
                delete_after,
                ..Default::default()
            };
            let b = Self {
                dir,
                up: Uploader::start(cfg, store),
            };
            for f in files {
                fs::write(b.path(f), f).unwrap();
                b.add(&b.path(f));
            }
            b
        }

        fn path(&self, name: &str) -> PathBuf {
            self.dir.path().join("src").join(name)
        }

        fn add(&self, path: &Path) {
            let batch = ScanBatch {
                new_files: vec![stat(path.to_str().unwrap()).unwrap()],
                ..Default::default()
            };
            self.up.store.apply_scan(&batch).unwrap();
        }

        fn connect(
            &self,
            reply: impl Fn(&str) -> Result<Rapid> + Send + Sync + 'static,
        ) -> Arc<Fake> {
            let fake = Arc::new(Fake::new(reply));
            self.up.connect(Some(fake.clone()));
            fake
        }

        /// 派发一轮，等全部处理完。
        fn round(&self) {
            self.up.dispatch().unwrap();
            let deadline = Instant::now() + Duration::from_secs(20);
            while !self.up.shared().active.is_empty() {
                assert!(Instant::now() < deadline, "处理不完");
                thread::sleep(Duration::from_millis(5));
            }
        }

        fn get(&self, name: &str) -> Record {
            let path = self.path(name);
            self.up.store.get(path.to_str().unwrap()).unwrap().unwrap()
        }

        fn status(&self, name: &str) -> String {
            self.get(name).status
        }

        fn make_due(&self, name: &str) {
            let path = self.path(name);
            self.up
                .store
                .set(path.to_str().unwrap(), &[("next_retry_at", &0.0)])
                .unwrap();
        }
    }

    #[test]
    fn miss_then_hit() {
        let b = Bench::new(&["a", "b", "c"], false);
        b.connect(|p| answer(!p.ends_with('c')));
        b.round();
        assert_eq!([b.status("a"), b.status("b")], ["已上传", "已上传"]);
        let c = b.get("c");
        assert_eq!((c.status.as_str(), c.retry_count), ("待重试", 1));
        assert!(c.message.contains("2 分钟"), "{}", c.message);
        assert!(b.path("a").exists(), "没开 delete_after_upload，不能删");
        let sum = b.up.take_summary();
        assert_eq!((sum.checked, sum.hit), (3, 2));

        // 没到时间不问；到了再问，超过短间隔的次数后放长
        b.round();
        assert_eq!(b.get("c").retry_count, 1);
        b.make_due("c");
        b.round();
        assert!(b.get("c").message.contains("17 分钟"));
    }

    /// 登录失效和限流：全体停下，到时间只放一个去试，成功后全部恢复。
    fn wait(what: &str, done: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !done() {
            assert!(Instant::now() < deadline, "等不到：{what}");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn a_long_queue_drains_without_waiting_for_the_next_scan_and_pause_stops_it() {
        let names: Vec<_> = (0..250).map(|i| format!("{i}.mkv")).collect();
        let b = Bench::new(&names.iter().map(String::as_str).collect::<Vec<_>>(), false);
        let fake = b.connect(|_| {
            thread::sleep(Duration::from_millis(1));
            answer(true)
        });
        let asked = || fake.asked.lock().unwrap().len();
        b.up.dispatch().unwrap();
        wait("开始处理", || asked() > 10);
        b.up.pause();
        wait("手上的做完", || b.up.shared().active.is_empty());
        let paused_at = asked();
        assert!(paused_at < 200);
        thread::sleep(Duration::from_millis(100));
        assert_eq!(asked(), paused_at, "暂停后还在处理排着的");
        b.up.dispatch().unwrap();
        wait("全部处理完", || asked() == 250);
    }

    #[test]
    fn files_still_being_written_do_not_block_finished_ones() {
        let names: Vec<_> = (0..150).map(|i| format!("{i}.mkv")).collect();
        let b = Bench::new(&names.iter().map(String::as_str).collect::<Vec<_>>(), false);
        fs::write(b.path("写完了.mkv"), "x").unwrap();
        b.add(&b.path("写完了.mkv"));
        let path = b.path("写完了.mkv");
        b.up.store
            .set(path.to_str().unwrap(), &[("stable_count", &1)])
            .unwrap();
        let cfg = UploadSettings {
            stable_rounds: 1,
            ..(*b.up.cfg()).clone()
        };
        b.up.configure(cfg);
        let fake = b.connect(|_| answer(true));
        b.round();
        assert_eq!(*fake.asked.lock().unwrap(), ["写完了.mkv"]);
    }

    #[test]
    fn a_stored_sha1_is_not_used_for_new_content() {
        let b = Bench::new(&["a"], false);
        let path = b.path("a");
        b.up.store
            .set(
                path.to_str().unwrap(),
                &[("status", &"待重试"), ("sha1", &"旧的")],
            )
            .unwrap();
        fs::write(&path, "换过的内容").unwrap();
        let fake = b.connect(|_| answer(true));
        b.round();
        assert!(
            fake.asked.lock().unwrap().is_empty(),
            "拿旧内容的 SHA1 去秒传了"
        );
        let r = b.get("a");
        assert_eq!((r.status.as_str(), r.sha1), ("待处理", None));
    }

    #[test]
    fn breaker_probes_with_one_file() {
        for code in [99, 590075] {
            let b = Bench::new(&["a", "b", "c", "d"], false);
            let fake = b.connect(move |_| Err(api_error(code)));
            b.round();
            b.round();
            // 两个线程可能同时撞上，但之后不再发请求
            let asked = fake.asked.lock().unwrap().len();
            assert!(asked <= 2, "断路后还发了 {asked} 次请求");
            for f in ["a", "b", "c", "d"] {
                let r = b.get(f);
                assert_eq!((r.status.as_str(), r.retry_count), ("待重试", 0), "{f}");
                b.make_due(f);
            }
            b.round();
            assert_eq!(fake.asked.lock().unwrap().len(), asked, "没到试探时间");

            // 换掉回答但保留断路器，再把试探时间拨到现在
            let fake = Arc::new(Fake::new(|_| answer(true)));
            {
                let mut s = b.up.shared();
                s.cloud = Some(fake.clone());
                s.probe_now();
            }
            b.round();
            assert_eq!(fake.asked.lock().unwrap().len(), 1, "只能放一个去试探");
            b.round();
            assert_eq!(fake.asked.lock().unwrap().len(), 4, "恢复后应全部继续");
        }
    }

    #[test]
    fn new_cookie_reopens_the_breaker() {
        let b = Bench::new(&["a"], false);
        b.connect(|_| Err(api_error(99)));
        b.round();
        b.connect(|_| answer(true));
        b.make_due("a");
        b.round();
        assert_eq!(b.status("a"), "已上传");
    }

    /// 秒传请求期间文件被换掉：命中的是旧内容，新内容要重新排队，也不能删。
    #[test]
    fn replaced_during_request_is_requeued_not_deleted() {
        let b = Bench::new(&["a"], true);
        b.connect(|p| {
            fs::write(p, "新的内容").unwrap();
            answer(true)
        });
        b.round();
        let a = b.get("a");
        assert_eq!(
            (a.status.as_str(), a.sha1, a.stable_count),
            ("待处理", None, 0)
        );
        assert_eq!(a.size, "新的内容".len() as i64);
        assert!(b.path("a").exists());
    }

    #[test]
    fn deletes_only_the_uploaded_file_inside_source() {
        let b = Bench::new(&["a", "miss"], true);
        let outside = b.dir.path().join("outside");
        fs::write(&outside, "别删我").unwrap();
        std::os::unix::fs::symlink(&outside, b.path("link")).unwrap();
        b.add(&b.path("link"));
        b.connect(|p| answer(!p.ends_with("miss")));
        b.round();
        assert_eq!([b.status("a"), b.status("link")], ["已上传", "已上传"]);
        assert!(!b.path("a").exists());
        assert!(b.get("a").message.ends_with("｜已删除本地源文件"));
        assert!(b.path("miss").exists(), "没命中的不能删");
        assert!(outside.exists(), "监控目录外的不能删");
    }

    #[test]
    fn repeated_errors_stop_and_network_errors_do_not() {
        let b = Bench::new(&["bad", "net"], false);
        struct Broken;
        impl Cloud for Broken {
            fn ensure_dir(&self, _: &str) -> Result<i64> {
                Err(Error::Other("坏了".into()))
            }
            fn cached_dir(&self, _: &str) -> Result<Option<i64>> {
                Ok(None)
            }
            fn list(&self, _: i64) -> Result<Vec<Entry>> {
                Ok(Vec::new())
            }
            fn rapid(&self, _: &str, _: i64, _: &str, _: i64) -> Result<Rapid> {
                unreachable!()
            }
            fn upload(&self, _: &Record, _: &str, _: i64) -> Result<String> {
                unreachable!()
            }
            fn trash(&self, _: &str) -> Result<()> {
                unreachable!()
            }
        }
        b.up.connect(Some(Arc::new(Broken)));
        for _ in 0..3 {
            b.round();
            b.make_due("bad");
        }
        assert_eq!(b.status("bad"), "错误");

        b.connect(|_| Err(Error::Network("断了".into())));
        for _ in 0..5 {
            b.up.store
                .set(
                    b.path("net").to_str().unwrap(),
                    &[("status", &"待重试"), ("next_retry_at", &0.0)],
                )
                .unwrap();
            b.round();
        }
        let net = b.get("net");
        assert_eq!((net.status.as_str(), net.retry_count), ("待重试", 0));
    }

    #[test]
    fn stop_drops_the_queue_and_waits_for_running_work() {
        let b = Bench::new(&["a", "b", "c", "d"], false);
        let fake = b.connect(|_| {
            thread::sleep(Duration::from_millis(300));
            answer(true)
        });
        b.up.dispatch().unwrap();
        while fake.asked.lock().unwrap().is_empty() {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(b.up.stop(Duration::from_secs(5)), 0);
        assert!(fake.asked.lock().unwrap().len() <= 2);
        for f in ["a", "b", "c", "d"] {
            assert_ne!(b.status(f), "秒传中", "{f} 没做完就退出了");
        }
    }

    impl Bench {
        /// 换成「秒传优先，超时后普通上传」，秒传一律不命中，普通上传按 `upload` 回答。
        fn allow_upload(
            &self,
            small: f64,
            upload: impl Fn(&Record) -> Result<()> + Send + Sync + 'static,
        ) -> Arc<Fake> {
            self.up.configure(UploadSettings {
                allow_upload: true,
                small_bytes: small,
                retry_max_hours: 12.0,
                ..(*self.up.cfg()).clone()
            });
            let mut fake = Fake::new(|_| answer(false));
            fake.upload = Box::new(upload);
            let fake = Arc::new(fake);
            self.up.connect(Some(fake.clone()));
            fake
        }

        fn row(&self, name: &str) -> (String, i64) {
            let r = self.get(name);
            (r.status, r.retry_count)
        }
    }

    #[test]
    fn small_files_upload_at_once_and_big_ones_after_the_retries() {
        let b = Bench::new(&["a", "long name"], true);
        let fake = b.allow_upload(5.0, |_| Ok(()));
        b.round();
        assert_eq!(b.status("a"), "已上传");
        assert!(!b.path("a").exists(), "开了 delete_after_upload");
        assert_eq!(b.row("long name"), ("待重试".into(), 1));
        assert_eq!(*fake.uploaded.lock().unwrap(), ["a"]);
        b.make_due("long name");
        b.round();
        let r = b.get("long name");
        assert_eq!(r.status, "已上传");
        assert!(r.message.starts_with("分块上传完成 → /T"), "{}", r.message);
    }

    /// 一块都传不成的，三次就停，不能没完没了地花上行流量；有进展的一直接着传。
    #[test]
    fn stuck_uploads_give_up_but_moving_ones_go_on() {
        for (stage, last) in [(Stage::Stuck, "错误"), (Stage::Moving, "待重试")] {
            let b = Bench::new(&["a"], true);
            let e = move || Error::upload(stage, Error::Network("断了".into()));
            let fake = b.allow_upload(5.0, move |_| Err(e()));
            for _ in 0..5 {
                b.round();
                b.make_due("a");
            }
            assert_eq!(b.status("a"), last, "{stage:?}");
            let times = if stage == Stage::Stuck { 3 } else { 5 };
            assert_eq!(fake.uploaded.lock().unwrap().len(), times, "{stage:?}");
            assert!(b.path("a").exists());
        }
    }

    #[test]
    fn login_failure_while_uploading_pauses_everything() {
        let b = Bench::new(&["a"], false);
        b.allow_upload(5.0, |_| Err(Error::upload(Stage::Stuck, api_error(99))));
        b.round();
        assert_eq!(b.row("a"), ("待重试".into(), 0));
        assert!(!b.up.auth_status().is_null());
    }

    /// 上传期间文件被换掉：不管传没传成，都按新内容重来，不能删。
    #[test]
    fn replaced_during_upload_is_requeued_not_deleted() {
        for ok in [true, false] {
            let b = Bench::new(&["a"], true);
            b.allow_upload(5.0, move |r| {
                fs::write(&r.path, "新的内容").unwrap();
                match ok {
                    true => Ok(()),
                    false => Err(Error::upload(Stage::Stuck, Error::Other("坏了".into()))),
                }
            });
            b.round();
            assert_eq!(b.row("a"), ("待处理".into(), 0));
            assert!(b.path("a").exists());
        }
    }

    #[test]
    fn too_big_for_115_is_not_uploaded() {
        let b = Bench::new(&["a", "long name"], false);
        let fake = b.allow_upload(100.0, |_| Ok(()));
        b.up.configure(UploadSettings {
            max_bytes: 5,
            ..(*b.up.cfg()).clone()
        });
        b.round();
        assert_eq!([b.status("a"), b.status("long name")], ["已上传", "错误"]);
        assert_eq!(*fake.uploaded.lock().unwrap(), ["a"]);
    }

    /// 秒传请求发出后改成「仅秒传」：没命中也不能再普通上传。
    #[test]
    fn switching_to_rapid_only_takes_effect_before_uploading() {
        let b = Bench::new(&["a"], false);
        b.allow_upload(100.0, |_| panic!("已经改成仅秒传了"));
        let up = Arc::downgrade(&b.up);
        b.connect(move |_| {
            let up = up.upgrade().unwrap();
            up.configure(UploadSettings {
                allow_upload: false,
                ..(*up.cfg()).clone()
            });
            answer(false)
        });
        b.round();
        assert_eq!(b.status("a"), "待重试");
        // 切换前留下的「待上传」和断点，也只问秒传
        let path = b.path("a");
        let path = path.to_str().unwrap();
        for status in ["待上传", "上传中", "待重试"] {
            let point = [
                ("upload_id", "u"),
                ("upload_oss_url", "x"),
                ("upload_callback", "{}"),
            ];
            let mut columns: Vec<(&str, &dyn rusqlite::ToSql)> = vec![("status", &status)];
            columns.extend(point.iter().map(|(k, v)| (*k, v as &dyn rusqlite::ToSql)));
            columns.push(("next_retry_at", &0.0));
            b.up.store.set(path, &columns).unwrap();
            b.round();
            assert_eq!(b.status("a"), "待重试", "{status}");
        }
    }
}
