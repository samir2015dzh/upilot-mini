//! 单个文件的流程：等稳定 → 算 SHA1 → 秒传；没命中就排队，过一阵再问。对应 `app/uploader.py`。
//!
//! 目前只有「仅秒传」模式，任何情况下都不会真的上传文件内容。

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use log::{Level, error, info, log, warn};
use serde_json::{Value as Json, json};

use crate::cleanup::SweepState;
use crate::cloud::{Cloud, base_name, upload_target};
use crate::config::UploadSettings;
use crate::digest::{matches, same_file, sha1_of, stat};
use crate::error::{Error, Result};
use crate::scanner::still_writing;
use crate::store::{Record, Store, now};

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
/// 每轮每个状态最多派发多少个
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
    /// 工作线程总数和正在干活的个数。并发数调小后多出来的线程只是闲着
    workers: usize,
    busy: usize,
}

pub struct Uploader {
    pub(crate) store: Arc<Store>,
    shared: Mutex<Shared>,
    wake: Condvar,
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
    pub fn auth_status(&self) -> Json {
        let s = self.shared();
        let show = |g: &Gate| json!({"since": g.since, "message": g.message});
        s.auth_fail.as_ref().map_or(Json::Null, show)
    }

    /// 被 115 限流时还要等多久，正常是 null。
    pub fn rate_status(&self) -> Json {
        let s = self.shared();
        s.rate_limit.as_ref().map_or(Json::Null, |g| {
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

    /// 不再开始新文件，等正在处理的做完。返回到时间还没做完的个数，
    /// 它们的状态都已落库，下次启动会接着做。
    pub fn stop(&self, grace: Duration) -> usize {
        let deadline = Instant::now() + grace;
        let mut s = self.shared();
        s.stopping = true;
        for path in std::mem::take(&mut s.queue) {
            s.active.remove(&path);
        }
        self.wake.notify_all();
        while !s.active.is_empty() {
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            s = self.wake.wait_timeout(s, left).unwrap().0;
        }
        s.active.len()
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
        // 只有「待重试」要等到时间
        let all = [
            ("待处理", false),
            ("处理中", false),
            ("待秒传", false),
            ("秒传中", false),
            ("待上传", false),
            ("上传中", false),
            ("待重试", true),
        ];
        let probing = {
            let mut s = self.shared();
            let gap = if s.auth_fail.is_some() {
                AUTH_PROBE
            } else {
                RATE_LIMIT_BASE
            };
            // 登录失效优先：cookie 都无效时去试限流没有意义
            let s = &mut *s;
            s.auth_fail.as_mut().or(s.rate_limit.as_mut()).map(|gate| {
                let due = now() >= gate.next_probe;
                if due {
                    gate.next_probe = now() + gap;
                }
                due
            })
        };
        for (status, due) in all {
            let offline = OFFLINE.contains(&status);
            let limit = match probing {
                _ if offline => DISPATCH_LIMIT,
                None => DISPATCH_LIMIT,
                Some(true) if status == "待重试" => 1,
                Some(_) => continue,
            };
            for path in self.store.by_status(status, limit, due)? {
                let mut s = self.shared();
                if probing.is_some() && !offline {
                    let s = &mut *s;
                    if let Some(gate) = s.auth_fail.as_mut().or(s.rate_limit.as_mut()) {
                        gate.probe = Some(path.clone());
                    }
                }
                if s.active.insert(path.clone()) {
                    s.queue.push_back(path);
                    self.wake.notify_one();
                }
            }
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
            if let Err(e) = result {
                // 连出错状态都写不进库：文件留在原状态，下一轮会再捡起来
                error!(target: LOG, "处理 {path} 出错，且状态没写进库：{e}");
            }
            let mut s = self.shared();
            s.active.remove(&path);
            s.busy -= 1;
            drop(s);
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
        if e.is_soft_busy() || e.is_unreachable() {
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

    /// 正在限流冷却，还没到试探时间。
    pub(crate) fn cooling_down(&self) -> bool {
        let s = self.shared();
        s.rate_limit.as_ref().is_some_and(|g| now() < g.next_probe)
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
        let why = if e.is_unreachable() {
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

    /// 秒传请求得到了正常回答，说明登录有效、也没在限流。
    fn on_answer(&self, hit: bool) {
        let mut s = self.shared();
        if s.auth_fail.take().is_some() {
            info!(target: LOG, "115 登录已恢复");
        }
        if s.rate_limit.take().is_some() {
            info!(target: LOG, "115 访问限制已解除，继续秒传");
        }
        s.summary.checked += 1;
        s.summary.hit += u32::from(hit);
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
            return self.set(path, &[("status", &"错误"), ("message", &"源文件已不存在")]);
        }
        if rec.status == "待上传" {
            info!(target: LOG, "纯秒传：把「待上传」拉回重试队列：{}", base_name(path));
            return self.retry_at(path, now(), "纯秒传模式：不走普通上传，回到秒传重试队列");
        }
        if rec.status == "待处理" && rec.stable_count < self.cfg().stable_rounds {
            return Ok(());
        }
        let Some((rec, sha1)) = self.prepare(rec)? else {
            return Ok(());
        };
        // 断路器可能在算 SHA1 期间合上了
        if self.hold(path)? {
            return Ok(());
        }
        self.rapid(&rec, &sha1, cloud)?;
        self.shared().errors.remove(path);
        Ok(())
    }

    /// 算好 SHA1，状态推进到「待秒传」。文件还没写完或刚被换掉时返回 None。
    fn prepare(&self, rec: Record) -> Result<Option<(Record, String)>> {
        const WRITING: &str = "还在下载，暂不算 SHA1";
        let path = rec.path.clone();
        if let Some(sha1) = rec.sha1.clone().filter(|s| !s.is_empty()) {
            if OFFLINE.contains(&rec.status.as_str()) {
                self.set(&path, &[("status", &"待秒传")])?;
            }
            return Ok(Some((rec, sha1)));
        }
        if still_writing(&path) {
            info!(target: LOG, "还在下载（旁边有控制文件），暂不算 SHA1：{}", base_name(&path));
            if rec.status == "处理中" {
                self.set(&path, &[("status", &"待处理"), ("message", &WRITING)])?;
            }
            return Ok(None);
        }
        self.set(&path, &[("status", &"处理中")])?;
        match sha1_of(&rec, &self.store)? {
            Some(sha1) => {
                self.set(&path, &[("status", &"待秒传"), ("sha1", &sha1)])?;
                Ok(Some((rec, sha1)))
            }
            None if still_writing(&path) => {
                self.set(&path, &[("status", &"待处理"), ("message", &WRITING)])?;
                Ok(None)
            }
            None => {
                self.requeue_changed(&path)?;
                Ok(None)
            }
        }
    }

    fn rapid(&self, rec: &Record, sha1: &str, cloud: &dyn Cloud) -> Result<()> {
        let (path, name) = (rec.path.as_str(), base_name(&rec.path));
        let cfg = self.cfg();
        let dir = upload_target(path, &cfg);
        let dir_id = cloud.ensure_dir(&dir)?;
        self.set(
            path,
            &[
                ("target_dir", &dir),
                ("pid", &dir_id),
                ("status", &"秒传中"),
            ],
        )?;
        let hit = match cloud.rapid(path, rec.size, sha1, dir_id) {
            Ok(r) => {
                self.on_answer(r.hit);
                r.hit.then_some(r.file_id)
            }
            // 这几种都不是「没命中」，不能推高重试次数，交给 on_error 分别处理
            Err(e)
                if e.is_auth() || e.is_rate_limited() || e.is_soft_busy() || e.is_unreachable() =>
            {
                return Err(e);
            }
            Err(e) => {
                let text = e.to_string();
                if text.contains("10014") || text.contains("目录不存在") {
                    cloud.forget_dir(&dir);
                    self.set(path, &[("pid", &cloud.ensure_dir(&dir)?)])?;
                } else {
                    warn!(target: LOG, "秒传请求失败，按没命中处理：{name}：{text}");
                }
                self.shared().summary.checked += 1;
                None
            }
        };
        let Some(file_id) = hit else {
            return self.on_miss(rec);
        };
        if !same_file(path, rec) {
            // 命中的是旧内容。写成「已上传」的话，新内容就永远不会再处理了
            return self.requeue_changed(path);
        }
        let message = format!("秒传命中 → {dir}");
        self.set(
            path,
            &[
                ("status", &"已上传"),
                ("progress", &100.0),
                ("file_id", &file_id),
                ("upload_mode", &"rapid"),
                ("message", &message),
            ],
        )?;
        info!(target: LOG, "秒传命中：{name} → {dir}（未消耗上行流量）");
        if let Err(e) = self.clean_after_upload(path, &dir, dir_id, &file_id, cloud) {
            warn!(target: LOG, "洗版记录没写进库（不影响上传）：{name}：{e}");
        }
        if self.cfg().delete_after
            && let Err(e) = self.delete_source(rec)
        {
            warn!(target: LOG, "删除本地源文件失败（不影响上传）：{path}：{e}");
        }
        Ok(())
    }

    fn on_miss(&self, rec: &Record) -> Result<()> {
        // 重新读：处理期间用户可能点了「重新排队」把次数清零
        let cur = self.store.get(&rec.path)?;
        let cur = cur.as_ref().unwrap_or(rec);
        let count = cur.retry_count + 1;
        let first = cur
            .first_failed_at
            .filter(|t| *t != 0.0)
            .unwrap_or_else(now);
        let cfg = self.cfg();
        let wait = if count <= cfg.retry_max_count {
            cfg.retry_interval
        } else {
            cfg.long_wait(now() - first)
        };
        let text = wait_text(wait as f64);
        let message = format!("云端还没有相同文件，约 {text}后再问（不会真上传，已问 {count} 次）");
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
        log!(target: LOG, level, "纯秒传：未命中，约 {text} 后第 {count} 次校验：{}", base_name(&rec.path));
        Ok(())
    }

    /// 处理期间文件被换掉了：清掉旧内容留下的一切，当作新文件重新排队。
    fn requeue_changed(&self, path: &str) -> Result<()> {
        let Ok(f) = stat(path) else {
            return self.set(
                path,
                &[("status", &"错误"), ("message", &"上传期间文件消失")],
            );
        };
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
        let old = self.store.get(path)?.map(|r| r.message).unwrap_or_default();
        self.store.set(
            path,
            &[
                ("source_deleted", &1),
                ("message", &format!("{old}｜已删除本地源文件")),
            ],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cleanup::Entry;
    use crate::cloud::Rapid;
    use crate::store::ScanBatch;
    use crate::value::Value;
    use std::path::PathBuf;

    type Reply = Box<dyn Fn(&str) -> Result<Rapid> + Send + Sync>;

    /// 记下问过哪些文件，按给定的函数回答。
    struct Fake {
        reply: Reply,
        asked: Mutex<Vec<String>>,
    }

    impl Cloud for Fake {
        fn ensure_dir(&self, _: &str) -> Result<i64> {
            Ok(7)
        }
        fn forget_dir(&self, _: &str) {}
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
    }

    fn answer(hit: bool) -> Result<Rapid> {
        Ok(Rapid {
            hit,
            file_id: "f".into(),
            reason: String::new(),
        })
    }

    fn api_error(code: i64) -> Error {
        Error::Api {
            errno: if code == 99 { 137 } else { 16 },
            resp: Value::from(serde_json::json!({"state": false, "errno": code})),
        }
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
            let fake = Arc::new(Fake {
                reply: Box::new(reply),
                asked: Mutex::default(),
            });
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
            let fake = Arc::new(Fake {
                reply: Box::new(|_| answer(true)),
                asked: Mutex::default(),
            });
            {
                let mut s = b.up.shared();
                s.cloud = Some(fake.clone());
                let s = &mut *s;
                let gate = s.auth_fail.as_mut().or(s.rate_limit.as_mut()).unwrap();
                gate.next_probe = 0.0;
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
            fn forget_dir(&self, _: &str) {}
            fn cached_dir(&self, _: &str) -> Result<Option<i64>> {
                Ok(None)
            }
            fn list(&self, _: i64) -> Result<Vec<Entry>> {
                Ok(Vec::new())
            }
            fn rapid(&self, _: &str, _: i64, _: &str, _: i64) -> Result<Rapid> {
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
}
