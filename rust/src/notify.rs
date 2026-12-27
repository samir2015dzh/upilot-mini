//! 入库后通知别的程序（webhook）。对应 `app/notify.py`。
//!
//! 默认按 CloudDrive2 的 file_notify 格式发，symedia 的「链接同步」就认这个。

use std::io::Read;
use std::thread;
use std::time::Duration;

use log::{info, warn};
use serde_json::json;
use ureq::{Agent, Error, Timeout};

use crate::config::Config;
use crate::store::now;

const LOG: &str = "upilot.notify";
const ENDPOINT: &str = "/api/v1/webhook/clouddrive2/file_notify";
const QUERY: &str = "device_name=upilot-mini&user_name=upilot-mini&type=notify";

/// 文件是怎么进网盘的。
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Via {
    Rapid,
    Upload,
}

impl Via {
    fn name(self) -> &'static str {
        match self {
            Via::Rapid => "rapid_hit",
            Via::Upload => "uploaded",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct NotifySettings {
    pub enabled: bool,
    /// 完整地址，带参数。空 = 没填
    url: String,
    prefix: String,
    auth: String,
    on: String,
    device: String,
    timeout: Duration,
    retries: u32,
}

/// 只填 `主机:端口` 也行，路径自动补全；已经写到 `/api/` 的原样用。
fn full_url(raw: &str, query: &str) -> String {
    let mut url = raw.trim().trim_end_matches('/').to_string();
    if url.is_empty() {
        return url;
    }
    if !url.contains("://") {
        url.insert_str(0, "http://");
    }
    if !url.contains("/api/") {
        url.push_str(ENDPOINT);
    }
    if !url.contains('?') {
        let query = query.trim().trim_start_matches('?');
        url.push('?');
        url.push_str(if query.is_empty() { QUERY } else { query });
    }
    url
}

impl NotifySettings {
    pub fn new(cfg: &Config) -> Self {
        let text = |key: &str| cfg.text(key).trim().to_string();
        let or = |s: String, default: &str| match s.as_str() {
            "" => default.to_string(),
            _ => s,
        };
        let timeout = match cfg.number("notify.timeout") {
            t if t > 0.0 => t.min(600.0),
            _ => 10.0,
        };
        Self {
            enabled: cfg.flag("notify.enabled"),
            url: full_url(&text("notify.url"), &text("notify.query")),
            prefix: text("notify.path_prefix").trim_end_matches('/').into(),
            auth: text("notify.auth"),
            on: match text("notify.on").as_str() {
                on @ ("uploaded" | "both") => on.into(),
                _ => "rapid_hit".into(),
            },
            device: or(text("notify.device_name"), "upilot-mini"),
            timeout: Duration::from_secs_f64(timeout),
            retries: cfg.integer("notify.retries").clamp(0, 100) as u32,
        }
    }

    pub fn wants(&self, via: Via) -> bool {
        self.enabled && !self.url.is_empty() && (self.on == "both" || self.on == via.name())
    }

    /// 日志里只写主机，地址里可能带密码或 token。
    fn host(&self) -> &str {
        let rest = self.url.split_once("://").map_or(&*self.url, |(_, r)| r);
        let host = rest.split(['/', '?']).next().unwrap_or("");
        host.rsplit('@').next().unwrap_or(host)
    }

    /// 发一条「新增文件」，直到发成或重试用完。成败都返回一句说明。
    pub fn send(&self, cloud_path: &str, via: Via) -> Result<String, String> {
        // 对方认的是它自己的挂载路径，所以前面要加上前缀
        let path = format!("{}/{}", self.prefix, cloud_path.trim_start_matches('/'));
        let time = (now() as i64).to_string();
        let body = json!({
            "device_name": self.device,
            "user_name": self.device,
            "version": "upilot-mini",
            "event_category": "file",
            "event_name": "notify",
            "event_time": time,
            "send_time": time,
            "data": [{
                "action": "create",
                "is_dir": "false",
                "source_file": path,
                "destination_file": "",
            }],
        });
        let body = body.to_string();
        let agent = Agent::config_builder()
            .http_status_as_error(false)
            .user_agent("upilot-mini")
            .proxy(None) // 内网地址不该走代理
            .timeout_connect(Some(self.timeout))
            .timeout_per_write(Some(self.timeout))
            .timeout_recv_response(Some(self.timeout))
            .timeout_recv_body(Some(self.timeout))
            .build()
            .new_agent();
        let (host, how) = (self.host(), via.name());
        let mut attempt = 0;
        loop {
            let mut req = agent
                .post(&self.url)
                .header("content-type", "application/json");
            if !self.auth.is_empty() {
                req = req.header("authorization", &self.auth);
            }
            let why = match req.send(&body) {
                Ok(resp) if resp.status().is_success() => {
                    info!(target: LOG, "已通知 {host}：{path}（{how}）");
                    return Ok(format!("HTTP {}", resp.status().as_u16()));
                }
                Ok(mut resp) => {
                    let mut detail = Vec::new();
                    let _ = resp
                        .body_mut()
                        .as_reader()
                        .take(160)
                        .read_to_end(&mut detail);
                    let detail = String::from_utf8_lossy(&detail);
                    format!("HTTP {} {detail}", resp.status().as_u16())
                }
                // 请求已经送到，只是对方忙着干活没及时回。重发的话它会为同一个文件再跑一遍
                Err(Error::Timeout(Timeout::RecvResponse | Timeout::RecvBody)) => {
                    info!(target: LOG, "已通知 {host}：{path}（{how}，对方未及时回执）");
                    return Ok("sent(no ack)".into());
                }
                Err(e) => e.to_string(),
            };
            let why = why.trim();
            if attempt >= self.retries {
                warn!(target: LOG, "通知失败（{path}）：{why}");
                return Err(why.into());
            }
            attempt += 1;
            thread::sleep(Duration::from_millis(1500) * attempt);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn address_is_completed() {
        let full = |raw| full_url(raw, "");
        let want = format!("http://h:8095{ENDPOINT}?{QUERY}");
        assert_eq!(full(" h:8095/ "), want);
        assert_eq!(full("http://h:8095"), want);
        assert_eq!(full("https://h/api/x?token=1"), "https://h/api/x?token=1");
        assert_eq!(full_url("h/api/x", "?a=1"), "http://h/api/x?a=1");
        assert_eq!(full(" / "), "");
    }

    #[test]
    fn password_in_the_address_stays_out_of_the_log() {
        let s = NotifySettings {
            url: full_url("http://me:secret@h:1", ""),
            ..Default::default()
        };
        assert_eq!(s.host(), "h:1");
    }
}
