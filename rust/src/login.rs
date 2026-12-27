//! 扫码登录：`upilot-mini login`。对应 `app/main.py` 的 `do_login`。

use std::io::{IsTerminal, Write, stdout};
use std::thread;
use std::time::{Duration, Instant};

use qrcode::{Color, QrCode};

use crate::cipher::quote;
use crate::client::{APP_VERSION, Client, parse_json, read_reply};
use crate::config::{self, Config, groups};
use crate::error::{Error, Result, to_int};
use crate::value::Value;

const LOGIN_API: &str = "https://qrcodeapi.115.com";
/// 二维码过期后自动换新的，最多给这么多张
const MAX_CODES: u32 = 3;
/// 一张最多等多久。115 一般更早就判过期
const CODE_LIFE: Duration = Duration::from_secs(300);
const MAX_FAILURES: u32 = 10;

/// 设置页上已经不再提供的老身份，只用来显示名字。
const OLD_APPS: [(&str, &str); 6] = [
    ("qandroid", "115管理(Android端)"),
    ("qios", "115管理(iOS端)"),
    ("qipad", "115管理(iPad端)"),
    ("android", "115(Android端)"),
    ("ios", "115(iOS端)"),
    ("bandroid", "115生活(Android端)"),
];

fn app_label(app: &str) -> String {
    let options = groups()
        .iter()
        .filter_map(|g| match g.dig("fields") {
            Some(Value::List(l)) => Some(l),
            _ => None,
        })
        .flatten()
        .find(|f| f.dig("key").and_then(Value::as_str) == Some("p115.app"))
        .and_then(|f| f.dig("options"));
    let known = match options {
        Some(Value::List(l)) => l
            .iter()
            .find(|o| o.dig("value").and_then(Value::as_str) == Some(app))
            .and_then(|o| o.dig("label")),
        _ => None,
    };
    let old = || OLD_APPS.iter().find(|(k, _)| *k == app);
    known.map_or_else(
        || old().map_or(app, |(_, label)| label).to_string(),
        Value::to_string,
    )
}

struct Code {
    uid: String,
    time: String,
    sign: String,
    content: String,
}

enum Outcome {
    Signed,
    Expired,
    Canceled,
}

impl Client {
    fn login_api(&self, method: &str, path: &str, agent: &str, form: String) -> Result<Value> {
        let mut req = self.request(method, &format!("{LOGIN_API}{path}"));
        if !agent.is_empty() {
            req = req.header("user-agent", agent);
        }
        let bad = |e: ureq::http::Error| Error::Other(e.to_string());
        let resp = if form.is_empty() {
            self.agent.run(req.body(()).map_err(bad)?)
        } else {
            let kind = "application/x-www-form-urlencoded";
            self.agent
                .run(req.header("content-type", kind).body(form).map_err(bad)?)
        };
        parse_json(&read_reply(resp)?)
    }

    fn login_code(&self) -> Result<Code> {
        let resp = self.login_api("GET", "/api/1.0/web/1.0/token/", "", String::new())?;
        let text = |k: &str| match resp.dig("data").and_then(|d| d.dig(k)) {
            Some(v) if v.truthy() => Ok(v.to_string()),
            _ => Err(Error::Other(format!("115 的应答里没有 {k}：{resp}"))),
        };
        let uid = text("uid")?;
        Ok(Code {
            time: text("time")?,
            sign: text("sign")?,
            content: text("qrcode").unwrap_or_else(|_| format!("https://115.com/scan/dg-{uid}")),
            uid,
        })
    }

    /// 查扫码状态。没有变化时 115 会把请求挂住一阵才回。
    fn login_status(&self, code: &Code) -> Result<Value> {
        let (uid, time, sign) = (quote(&code.uid), quote(&code.time), quote(&code.sign));
        let path = format!("/get/status/?uid={uid}&time={time}&sign={sign}&app_ver={APP_VERSION}");
        self.login_api("GET", &path, "", String::new())
    }

    fn login_result(&self, uid: &str, app: &str) -> Result<Value> {
        let (app, agent) = match app {
            "desktop" => ("web", ""),
            "windows" => ("os_windows", ""),
            "mac" => ("os_mac", ""),
            "linux" => ("os_linux", ""),
            "ios" => ("ios", "UPhone/1.0.0"),
            "qios" => ("ios", "OfficePhone/1.0.0"),
            "ipad" => ("ios", "UPad/1.0.0"),
            "qipad" => ("ios", "OfficePad/1.0.0"),
            other => (other, ""),
        };
        let path = format!("/app/1.0/{}/1.0/login/qrcode/", quote(app));
        let form = format!("account={}", quote(uid));
        self.login_api("POST", &path, agent, form)
    }
}

/// 用半格字符画二维码，一个字符占上下两格。`color` 时强制深色底、浅色块：
/// 不指定颜色的话，深色终端里黑白会反过来，手机常常认不出。
fn draw(content: &str, color: bool) -> Option<String> {
    let code = QrCode::new(content).ok()?;
    let width = code.width() as i32;
    const BORDER: i32 = 2;
    let dark = |x: i32, y: i32| {
        (0..width).contains(&x)
            && (0..width).contains(&y)
            && code[(x as usize, y as usize)] == Color::Dark
    };
    let mut out = String::new();
    for y in (-BORDER..width + BORDER).step_by(2) {
        if color {
            out.push_str("\x1b[48;5;232m\x1b[38;5;255m");
        }
        for x in -BORDER..width + BORDER {
            let below = y + 1 < width + BORDER;
            // 有颜色时画的是浅色格，没有颜色时画的是深色格
            let top = dark(x, y) != color;
            let bottom = below && dark(x, y + 1) != color;
            out.push(match (top, bottom) {
                (true, true) => '█',
                (true, false) => '▀',
                (false, true) => '▄',
                (false, false) => ' ',
            });
        }
        if color {
            out.push_str("\x1b[0m");
        }
        out.push('\n');
    }
    Some(out)
}

fn show(code: &Code) {
    match draw(&code.content, stdout().is_terminal()) {
        Some(text) => print!("{text}"),
        None => println!("（终端画不出二维码）"),
    }
    println!("终端里的码扫不上（发虚 / 反色 / 被折行）就用浏览器打开这张官方图片再扫：");
    let uid = quote(&code.uid);
    println!("  {LOGIN_API}/api/1.0/web/1.0/qrcode?uid={uid}");
    let _ = stdout().flush();
}

/// 等到有结论为止。
fn wait(client: &Client, code: &Code) -> std::result::Result<Outcome, String> {
    let deadline = Instant::now() + CODE_LIFE;
    let (mut seen, mut failures) = (0, 0);
    while Instant::now() < deadline {
        let asked = Instant::now();
        let resp = match client.login_status(code) {
            Ok(resp) => resp,
            // 挂着的请求超时很正常，一直失败才是网络有问题
            Err(e) => {
                failures += 1;
                if failures >= MAX_FAILURES {
                    return Err(format!("连不上 115 的扫码状态接口（{e}）"));
                }
                thread::sleep(Duration::from_secs(1));
                continue;
            }
        };
        failures = 0;
        let status = resp.dig("data").and_then(|d| d.dig("status"));
        match status.map_or(Some(0), to_int) {
            Some(2) => return Ok(Outcome::Signed),
            Some(-1) => return Ok(Outcome::Expired),
            Some(-2) => return Ok(Outcome::Canceled),
            Some(s @ (0 | 1)) => {
                if s == 1 && seen != 1 {
                    println!("已扫码 → 请在手机上点「确认登录」…");
                }
                if s == seen {
                    // 万一 115 没把请求挂住，也别一直猛问
                    thread::sleep(Duration::from_secs(1).saturating_sub(asked.elapsed()));
                }
                seen = s;
            }
            _ => {
                let head: String = resp.to_string().chars().take(200).collect();
                return Err(format!("115 返回了没见过的扫码状态：{head}"));
            }
        }
    }
    Ok(Outcome::Expired)
}

/// 走完扫码登录，把 cookie 写进配置文件。没登录成时返回说明。
pub fn run(cfg: &Config, client: &Client) -> std::result::Result<(), String> {
    let app = match cfg.text("p115.app") {
        app if app.is_empty() => "115ipad".into(),
        app => app,
    };
    let label = app_label(&app);
    println!("登录身份：{label}（p115.app={app}）。登录成功会把这个端上原有的登录挤下线。");
    let uid = scan(client)?;
    let resp = client
        .login_result(&uid, &app)
        .map_err(|e| format!("[第 3 步·换取 cookie] 请求失败：{e}"))?;
    let cookie = match resp.dig("data").and_then(|d| d.dig("cookie")) {
        Some(Value::Map(m)) => {
            let pairs = m.0.iter().map(|(k, v)| format!("{k}={v}"));
            pairs.collect::<Vec<_>>().join("; ")
        }
        Some(Value::Str(s)) => s.clone(),
        _ => String::new(),
    };
    if cookie.is_empty() {
        let first = |keys: [&str; 2]| {
            let v = keys.iter().find_map(|k| resp.dig(k).filter(|v| v.truthy()));
            v.map(Value::to_string)
        };
        let code = first(["code", "errno"]).unwrap_or_else(|| "None".into());
        let why = first(["message", "error"]).unwrap_or_default();
        return Err(format!(
            "[第 3 步·换取 cookie] 115 拒绝了：code={code} {why}\n\
             手机已确认但身份「{label}」换不到 cookie，可在设置页换一个客户端身份再试。"
        ));
    }
    let path = cfg.path();
    config::save_cookie(path, &cookie)
        .map_err(|e| format!("登录成功，但 cookie 写不进 {}：{e}", path.display()))?;
    println!(
        "登录成功，cookie 已写入 {}，重启容器生效：docker compose restart",
        path.display()
    );
    Ok(())
}

/// 出示二维码，直到手机上确认。返回扫的是哪一张。
fn scan(client: &Client) -> std::result::Result<String, String> {
    for round in 1..=MAX_CODES {
        let code = client.login_code().map_err(|e| {
            format!(
                "[第 1 步·取二维码] 失败：{e}\n\
                 连不上 qrcodeapi.115.com，先检查容器的网络 / 代理 / DNS。"
            )
        })?;
        println!("\n请用 115 App 扫码（第 {round}/{MAX_CODES} 张，约几分钟内有效）：");
        show(&code);
        match wait(client, &code) {
            Ok(Outcome::Signed) => return Ok(code.uid),
            Ok(Outcome::Canceled) => {
                return Err("[第 2 步·手机确认] 手机上点了取消，登录中止。".into());
            }
            Ok(Outcome::Expired) if round < MAX_CODES => println!("二维码已过期，换一张新的…"),
            Ok(Outcome::Expired) => {}
            Err(e) => return Err(format!("[第 2 步·等待扫码] {e}")),
        }
    }
    Err("二维码多次过期，登录中止。".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::find_field;

    #[test]
    fn every_offered_app_has_a_name() {
        let field = find_field("p115.app").unwrap();
        for app in &field.options {
            assert_ne!(&app_label(app), app);
        }
        assert_eq!(app_label("ios"), "115(iOS端)");
        assert_eq!(app_label("nobody"), "nobody");
    }
}
