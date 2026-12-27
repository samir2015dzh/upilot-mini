//! 面板和主循环共用的东西：当前配置、用户下的指令、运行状态。
//!
//! 面板在别的线程里，改完要叫醒主循环，否则「立即扫描」得等满一个扫描间隔才动。

use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use log::warn;

use crate::config::Config;

#[derive(Default)]
pub struct State {
    pub paused: bool,
    pub scan_now: bool,
    pub sweep_now: bool,
    /// 115 相关的设置变了，要重连
    pub reload: bool,
    /// 用户点了「立即处理」的文件
    pub process_first: Option<String>,
    pub rounds: u64,
    pub last_scan: Option<f64>,
    /// 主循环最近一次有动静的时间，`/health` 靠它发现卡死
    beat: Option<Instant>,
}

pub struct Control {
    config: Mutex<Config>,
    state: Mutex<State>,
    bell: Condvar,
}

impl Control {
    pub fn new(cfg: Config) -> Self {
        Self {
            config: Mutex::new(cfg),
            state: Mutex::default(),
            bell: Condvar::new(),
        }
    }

    pub fn config(&self) -> Config {
        self.config.lock().unwrap().clone()
    }

    pub fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    /// 改配置并写回文件。`change` 不同意或写不进去时，内存里的也不变。
    pub fn edit_config<T>(
        &self,
        change: impl FnOnce(&mut Config) -> Result<T, String>,
    ) -> Result<T, EditError> {
        let mut current = self.config.lock().unwrap();
        let mut next = current.clone();
        let out = change(&mut next).map_err(EditError::Refused)?;
        next.save().map_err(|e| {
            let msg = format!("写不了配置文件 {}：{e}", next.path().display());
            warn!(target: "upilot.config", "{msg}");
            EditError::NotSaved(msg)
        })?;
        *current = next;
        Ok(out)
    }

    /// 只改内存里的 cookie，配置文件写不进去时用。
    pub fn set_cookie_in_memory(&self, cookie: &str) {
        let value = crate::value::Value::Str(cookie.into());
        self.config.lock().unwrap().set("p115.cookie", value);
    }

    /// 改状态，并让主循环马上开始下一轮。
    pub fn order(&self, change: impl FnOnce(&mut State)) {
        let mut s = self.state();
        change(&mut s);
        s.scan_now = true;
        self.bell.notify_all();
    }

    pub fn beat(&self) {
        self.state().beat = Some(Instant::now());
    }

    /// 主循环多久没动静了。还没开始时是 None。
    pub fn silent_for(&self) -> Option<Duration> {
        self.state().beat.map(|t| t.elapsed())
    }

    /// 等到时间，或有人叫醒，或该退出了。
    pub fn wait(&self, time: Duration, stopped: impl Fn() -> bool) {
        let deadline = Instant::now() + time;
        let mut s = self.state();
        while !s.scan_now && !stopped() {
            s.beat = Some(Instant::now());
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return;
            }
            // 退出信号不会按铃，所以隔一小会儿看一眼
            let nap = left.min(Duration::from_millis(200));
            s = self.bell.wait_timeout(s, nap).unwrap().0;
        }
    }
}

#[derive(Debug)]
pub enum EditError {
    Refused(String),
    NotSaved(String),
}
