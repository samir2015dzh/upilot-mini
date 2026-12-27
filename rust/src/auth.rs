//! 面板的登录和防护：四种凭据、输错次数限制、拦截跨站请求。规则与 `app/webui.py` 相同，
//! 会话 cookie 两版通用。

use std::collections::HashMap;
use std::sync::Mutex;

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

use crate::cipher::hex;
use crate::config::Config;
use crate::http::{Request, param};
use crate::store::now;

pub const COOKIE: &str = "upilot_session";
const MAX_FAILURES: u32 = 5;
const LOCK_SECONDS: f64 = 60.0;
/// 最多记多少个来源，免得换着地址来猜的把内存撑大
const MAX_SOURCES: usize = 4096;

/// 登录设置。面板上改了立刻生效，所以每个请求都重新取。
pub struct Auth {
    pub enabled: bool,
    /// 用站内登录页，否则是浏览器自带的弹窗
    pub form: bool,
    pub username: String,
    password: String,
    pub hours: i64,
    trust_proxy: bool,
}

/// 一个请求的凭据检查结果。
pub struct Checked {
    pub ok: bool,
    /// 带了密码来（不管对不对），要算进输错次数。会话 cookie 不算
    pub presented: bool,
}

fn mac(secret: &str, payload: &str) -> Option<Hmac<Sha256>> {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).ok()?;
    mac.update(payload.as_bytes());
    Some(mac)
}

/// 耗时与内容无关的比较：直接用 `==` 会让人按响应快慢逐字猜出密码。
fn same_secret(a: &str, b: &str) -> bool {
    let sign = |s: &str| mac("compare", s);
    match (sign(a), sign(b)) {
        (Some(a), Some(b)) => a.verify(&b.finalize().into_bytes()).is_ok(),
        _ => false,
    }
}

impl Auth {
    pub fn new(cfg: &Config) -> Self {
        let password = cfg.text("http.auth.password");
        Self {
            // 没设密码等于没开
            enabled: cfg.flag("http.auth.enabled") && !password.is_empty(),
            form: cfg.text("http.auth.mode").trim().to_lowercase() == "form",
            username: cfg.text("http.auth.username"),
            password,
            hours: cfg.integer("http.auth.session_hours").clamp(1, 876_000),
            trust_proxy: cfg.flag("http.auth.trust_forwarded_ip"),
        }
    }

    /// 用来计输错次数的来源。转发头谁都能伪造，只有确实在反向代理后面才看。
    pub fn source(&self, req: &Request) -> String {
        if self.trust_proxy {
            let ip = [req.header("X-Real-IP"), req.header("X-Forwarded-For")];
            if let Some(ip) = ip.iter().find(|s| !s.is_empty()) {
                let first = ip.split(',').next().unwrap_or_default().trim();
                return first.chars().take(64).collect();
            }
        }
        req.peer.to_string()
    }

    pub fn password_ok(&self, user: &str, password: &str) -> bool {
        // 两项都比完再下结论
        let user_ok = self.username.is_empty() || same_secret(user, &self.username);
        same_secret(password, &self.password) && user_ok
    }

    /// 任何一种凭据对了就放行：`?token=`、Bearer、会话 cookie、Basic。
    pub fn check(&self, req: &Request) -> Checked {
        let header = req.header("Authorization");
        let token = param(&req.query, "token");
        let (basic, bearer) = (
            header.strip_prefix("Basic "),
            header.strip_prefix("Bearer "),
        );
        let presented = !token.is_empty() || basic.is_some() || bearer.is_some();
        let done = |ok, presented| Checked { ok, presented };
        if !self.enabled {
            return done(true, false);
        }
        if !token.is_empty() && same_secret(&token, &self.password) {
            return done(true, true);
        }
        if bearer.is_some_and(|b| same_secret(b.trim(), &self.password)) {
            return done(true, true);
        }
        let cookies = req.header("Cookie").split(';');
        let session = cookies
            .filter_map(|c| c.trim().split_once('='))
            .rfind(|(k, _)| *k == COOKIE);
        if session.is_some_and(|(_, token)| self.session_ok(token)) {
            return done(true, false);
        }
        let basic_ok = basic.is_some_and(|b| {
            let raw = STANDARD.decode(b.trim()).unwrap_or_default();
            let text = String::from_utf8_lossy(&raw);
            let (user, password) = text.split_once(':').unwrap_or((&text, ""));
            self.password_ok(user, password)
        });
        done(basic_ok, presented)
    }

    /// 会话内容是「用户名|到期时间」加签名，签名用的就是密码，所以改密码后旧会话全部失效。
    pub fn new_session(&self, user: &str) -> String {
        let payload = format!("{user}|{}", now() as i64 + self.hours * 3600);
        let sign = mac(&self.password, &payload).map(|m| hex(m.finalize().into_bytes()));
        let body = URL_SAFE_NO_PAD.encode(&payload);
        format!("{body}.{}", sign.unwrap_or_default())
    }

    fn session_ok(&self, token: &str) -> bool {
        let valid = || {
            let (body, sign) = token.rsplit_once('.')?;
            let payload = String::from_utf8(URL_SAFE_NO_PAD.decode(body).ok()?).ok()?;
            let expires: i64 = payload.rsplit_once('|')?.1.parse().ok()?;
            let want = hex(mac(&self.password, &payload)?.finalize().into_bytes());
            (expires as f64 >= now() && same_secret(sign, &want)).then_some(())
        };
        valid().is_some()
    }
}

/// 同一来源连续输错 5 次，锁 60 秒。
#[derive(Default)]
pub struct Failures(Mutex<HashMap<String, (u32, f64)>>);

impl Failures {
    /// 还要锁多少秒，0 是没锁。
    pub fn locked(&self, source: &str) -> i64 {
        let map = self.0.lock().unwrap();
        let left = map.get(source).map_or(0.0, |(_, until)| until - now());
        if left > 0.0 { left as i64 + 1 } else { 0 }
    }

    pub fn note(&self, source: &str, ok: bool) {
        let mut map = self.0.lock().unwrap();
        if ok {
            map.remove(source);
            return;
        }
        if !map.contains_key(source) && map.len() >= MAX_SOURCES {
            let now = now();
            map.retain(|_, (_, until)| *until > now);
            if map.len() >= MAX_SOURCES {
                let first = map.iter().min_by(|a, b| a.1.1.total_cmp(&b.1.1));
                if let Some(k) = first.map(|(k, _)| k.clone()) {
                    map.remove(&k);
                }
            }
        }
        let (n, until) = map.entry(source.into()).or_default();
        *n += 1;
        if *n >= MAX_FAILURES {
            (*n, *until) = (0, now() + LOCK_SECONDS);
        }
    }
}

/// 登录后跳去哪：只允许本站的路径。浏览器把 `/\x` 当成 `//x`，还会忽略制表符，都要挡住。
pub fn safe_next(raw: &str) -> &str {
    let s = raw.trim();
    let local = s.starts_with('/') && !s.starts_with("//") && !s.starts_with("/\\");
    if local && !s.contains(char::is_control) {
        s
    } else {
        "/"
    }
}

/// `https://a.b:8443/x` → `https://a.b:8443`
fn origin_of(url: &str) -> Option<String> {
    let (scheme, rest) = url.trim().split_once("://")?;
    let scheme = scheme.to_lowercase();
    let host = rest.split(['/', '?', '#']).next()?;
    let ok = matches!(scheme.as_str(), "http" | "https") && !host.is_empty();
    ok.then(|| format!("{scheme}://{}", host.to_lowercase()))
}

/// 拦截别的网页让浏览器替它发的 POST。返回拒绝的原因。
///
/// 默认不开登录，Basic 模式下浏览器又会自动带上凭据，不拦的话任何网页都能改这里的设置。
/// 三个头都没有的不是浏览器（curl、脚本），放行。
pub fn cross_site(req: &Request, public_url: &str) -> Option<String> {
    let own = |url: &str| {
        let forwarded = req.header("X-Forwarded-Host").split(',').next();
        let hosts = [req.header("Host"), forwarded.unwrap_or_default().trim()];
        origin_of(url).is_some_and(|o| {
            let host = o.split_once("://").map_or("", |(_, h)| h);
            hosts.iter().any(|h| h.eq_ignore_ascii_case(host))
                || origin_of(public_url).as_ref() == Some(&o)
        })
    };
    let site = req.header("Sec-Fetch-Site").to_lowercase();
    let (origin, referer) = (req.header("Origin"), req.header("Referer"));
    if !site.is_empty() {
        if site != "same-origin" && site != "none" {
            return Some(format!("拒绝跨站请求（Sec-Fetch-Site={site}）"));
        }
    } else if !origin.is_empty() {
        if !own(origin) {
            let shown: String = origin.chars().take(100).collect();
            return Some(format!("拒绝跨站请求（Origin={shown}）"));
        }
    } else if !referer.is_empty() && !own(referer) {
        return Some("拒绝跨站请求（Referer 不是本站）".into());
    }
    // 跨站表单发不出 JSON
    let kind = req.header("Content-Type").split(';').next();
    let json = kind.is_some_and(|k| k.trim().eq_ignore_ascii_case("application/json"));
    if req.path.starts_with("/api/") && req.body_len() > 0 && !json {
        return Some("接口只接受 application/json 请求体".into());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_page_stays_on_this_site() {
        for ok in ["/", "/api/status?a=1", " /x "] {
            assert_eq!(safe_next(ok), ok.trim());
        }
        for bad in [
            "",
            "//e.com",
            "/\\e.com",
            "/\t/e.com",
            "https://e.com",
            "/a\r\nX: 1",
        ] {
            assert_eq!(safe_next(bad), "/", "{bad:?}");
        }
    }

    #[test]
    fn locks_after_five_failures_and_memory_is_bounded() {
        let f = Failures::default();
        for _ in 0..4 {
            f.note("a", false);
        }
        assert_eq!(f.locked("a"), 0);
        f.note("a", false);
        assert!((59..=60).contains(&f.locked("a")));
        for i in 0..MAX_SOURCES + 50 {
            f.note(&format!("s{i}"), false);
        }
        assert!(f.0.lock().unwrap().len() <= MAX_SOURCES);
        assert!(f.locked("a") > 0, "正锁着的不能被挤掉");
    }
}
