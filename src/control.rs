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
    stopping: bool,
    /// 主循环这一轮从什么时候忙起，`/health` 靠它发现卡死。等着的时候是 None
    busy_since: Option<Instant>,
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
        self.config
            .lock()
            .unwrap()
            .set("p115.cookie", cookie.into());
    }

    /// 改状态，并让主循环马上开始下一轮。
    pub fn order(&self, change: impl FnOnce(&mut State)) {
        let mut s = self.state();
        change(&mut s);
        s.scan_now = true;
        self.bell.notify_all();
    }

    /// 该退出了。
    pub fn stop(&self) {
        self.state().stopping = true;
        self.bell.notify_all();
    }

    /// 主循环这一轮忙了多久。等着的时候是 None。
    pub fn busy_for(&self) -> Option<Duration> {
        self.state().busy_since.map(|t| t.elapsed())
    }

    /// 等到时间，或有人叫醒。该退出时返回 false。
    pub fn wait(&self, time: Duration) -> bool {
        let mut s = self.state();
        s.busy_since = None;
        let idle = |s: &mut State| !s.scan_now && !s.stopping;
        s = self.bell.wait_timeout_while(s, time, idle).unwrap().0;
        s.busy_since = Some(Instant::now());
        !s.stopping
    }
}

#[derive(Debug)]
pub enum EditError {
    Refused(String),
    NotSaved(String),
}
