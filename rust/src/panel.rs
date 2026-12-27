//! 网页面板：页面、JSON 接口、登录。对应 `app/webui.py`，前端直接用 `app/static/` 里的文件。

use std::net::{SocketAddr, TcpListener};
use std::sync::Arc;

use log::{debug, info, warn};
use serde_json::{Value as Json, json};

use crate::auth::{Auth, COOKIE, Failures, cross_site, safe_next};
use crate::cipher::quote;
use crate::config::{Config, port_file};
use crate::control::{Control, EditError};
use crate::http::{self, Request, Response, param};
use crate::store::{Store, now};
use crate::uploader::Uploader;
use crate::value::{Map, Value};
use crate::{logging, settings};

const LOG: &str = "upilot.web";
const HTML: &str = "text/html; charset=utf-8";
const INDEX: &str = include_str!("../../app/static/index.html");
const LOGIN: &str = include_str!("../../app/static/login.html");
const CSS: &str = include_str!("../../app/static/app.css");
const JS: &str = include_str!("../../app/static/app.js");

pub struct Panel {
    pub control: Arc<Control>,
    pub store: Arc<Store>,
    pub uploader: Arc<Uploader>,
    pub dry_run: bool,
    pub failures: Failures,
}

/// 出错的应答和正常的应答走同一条路，`?` 直接返回。
type Reply = Result<Response, Box<Response>>;

fn fail<T>(code: u16, error: &str) -> Result<T, Box<Response>> {
    let body = json!({"ok": false, "error": error});
    Err(Box::new(Response::json(code, &body)))
}

fn ok(body: Json) -> Reply {
    Ok(Response::json(200, &body))
}

fn db<T>(r: rusqlite::Result<T>) -> Result<T, Box<Response>> {
    r.or_else(|e| {
        warn!(target: LOG, "面板读写状态库出错：{e}");
        fail(500, &format!("状态库出错：{e}"))
    })
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn session_cookie(token: &str, max_age: i64) -> String {
    format!("{COOKIE}={token}; Path=/; Max-Age={max_age}; HttpOnly; SameSite=Lax")
}

fn log_out() -> Response {
    Response::redirect("/login").with("Set-Cookie", session_cookie("", 0))
}

fn login_page(cfg: &Config, code: u16, next: &str, user: &str, error: &str) -> Response {
    let site = cfg.text("http.public_url");
    let error = match error {
        "" => String::new(),
        e => format!(
            "<div class=\"err\"><svg viewBox=\"0 0 24 24\" fill=\"none\" stroke=\"currentColor\" \
             stroke-width=\"2\" stroke-linecap=\"round\"><circle cx=\"12\" cy=\"12\" r=\"9\"/>\
             <path d=\"M12 8v5\"/><path d=\"M12 16h.01\"/></svg><span>{}</span></div>",
            escape(e)
        ),
    };
    let site = match site.as_str() {
        "" => String::new(),
        s => format!("<div class=\"site\">{}</div>", escape(s)),
    };
    let page = LOGIN
        .replace("{{ERROR}}", &error)
        .replace("{{SITE_BLOCK}}", &site)
        .replace("{{NEXT}}", &escape(safe_next(next)))
        .replace("{{USER}}", &escape(user));
    Response::new(code, HTML, page)
}

impl Panel {
    /// 占住端口并开始服务。
    pub fn start(self) -> Result<(), String> {
        let cfg = self.control.config();
        let host = match cfg.text("http.host") {
            h if h.trim().is_empty() => "0.0.0.0".into(),
            h => h.trim().to_string(),
        };
        let port = cfg.integer("http.port").clamp(0, 65535) as u16;
        let listener = TcpListener::bind((host.as_str(), port))
            .map_err(|e| format!("面板监听不了 {host}:{port}：{e}"))?;
        let real = listener.local_addr().map_or(port, |a: SocketAddr| a.port());
        // 面板上改了端口但还没重启时，健康检查靠它找到实际的端口
        if let Err(e) = std::fs::write(port_file(cfg.path()), real.to_string()) {
            debug!(target: LOG, "记不下端口：{e}");
        }
        let auth = Auth::new(&cfg);
        let mode = match (auth.enabled, auth.form) {
            (false, _) => "关闭",
            (_, true) => "站内登录页（form）",
            _ => "HTTP Basic",
        };
        http::serve(listener, move |req| self.handle(req));
        info!(target: LOG, "界面已启动：http://<host>:{real}/（鉴权：{mode}）");
        Ok(())
    }

    fn handle(&self, req: &mut Request) -> Response {
        let cfg = self.control.config();
        let auth = Auth::new(&cfg);
        let reply = match req.method.as_str() {
            "GET" => self.get(req, &cfg, &auth),
            "POST" => self.post(req, &cfg, &auth),
            _ => Ok(Response::text(501, "unsupported method")),
        };
        reply.unwrap_or_else(|r| *r)
    }

    /// 凭据不对就返回要给的应答。会话 cookie 不受锁定影响，免得别人把已登录的你锁在外面。
    fn guard(&self, req: &Request, auth: &Auth) -> Result<(), Box<Response>> {
        let checked = auth.check(req);
        let api = req.path.starts_with("/api/");
        if checked.presented {
            let source = auth.source(req);
            let left = self.failures.locked(&source);
            if left > 0 {
                warn!(target: LOG, "鉴权尝试过多，已锁定（来源 {source}，剩 {left} 秒）");
                let error = format!("尝试次数过多，请 {left} 秒后再试");
                let r = if api {
                    Response::json(429, &json!({"ok": false, "error": error}))
                } else {
                    Response::text(429, format!("too many attempts, retry in {left}s"))
                };
                return Err(Box::new(r.with("Retry-After", left.to_string())));
            }
            self.failures.note(&source, checked.ok);
            if !checked.ok {
                warn!(target: LOG, "鉴权失败（来源 {source}，{}）", req.path);
            }
        }
        if checked.ok {
            return Ok(());
        }
        Err(Box::new(if !auth.form {
            Response::text(401, "auth required")
                .with("WWW-Authenticate", "Basic realm=\"UPilot-mini\"")
        } else if api {
            let body =
                json!({"ok": false, "error": "unauthorized", "mode": "form", "login": "/login"});
            Response::json(401, &body)
        } else {
            let next = quote(&req.target).replace('/', "%2F");
            Response::redirect(&format!("/login?next={next}"))
        }))
    }

    fn get(&self, req: &mut Request, cfg: &Config, auth: &Auth) -> Reply {
        let q = |name| param(&req.query, name);
        let path = req.path.as_str();
        if path.starts_with("/health") {
            return Ok(self.health(cfg)); // 容器的健康检查没有密码，始终放行
        }
        if auth.enabled && auth.form {
            match path {
                "/login" if auth.check(req).ok => {
                    return Ok(Response::redirect(safe_next(&q("next"))));
                }
                "/login" => return Ok(login_page(cfg, 200, &q("next"), "", "")),
                "/logout" => return Ok(log_out()),
                _ => {}
            }
        }
        self.guard(req, auth)?;
        let int = |name, default: i64| match q(name).as_str() {
            "" => default,
            s => s.trim().parse().unwrap_or(default),
        };
        match path {
            "/" | "/index.html" | "/static/index.html" => Ok(Response::new(200, HTML, INDEX)),
            "/static/login.html" => Ok(Response::new(200, HTML, LOGIN)),
            "/static/app.css" => Ok(Response::new(200, "text/css; charset=utf-8", CSS)),
            "/static/app.js" => {
                let kind = "application/javascript; charset=utf-8";
                Ok(Response::new(200, kind, JS))
            }
            "/api/status" | "/status.json" | "/status" => ok(db(self.status(cfg, auth))?),
            "/api/config" => {
                let mut body = settings::form(cfg);
                body["ok"] = true.into();
                ok(body)
            }
            "/api/tasks" => {
                let (limit, offset) = (int("limit", 50).clamp(1, 500), int("offset", 0).max(0));
                let found = self.store.list_tasks(&q("status"), &q("q"), limit, offset);
                let (rows, total) = db(found)?;
                ok(
                    json!({"ok": true, "total": total, "rows": rows, "limit": limit, "offset": offset}),
                )
            }
            "/api/task" => match db(self.store.task(&q("path")))? {
                Some(task) => ok(json!({"ok": true, "task": task})),
                None => fail(404, "未找到该文件记录"),
            },
            "/api/logs" => {
                let logs = logging::recent(int("limit", 200).clamp(1, 400) as usize);
                ok(json!({"ok": true, "logs": logs}))
            }
            _ => Ok(Response::text(404, "not found")),
        }
    }

    fn post(&self, req: &mut Request, cfg: &Config, auth: &Auth) -> Reply {
        if let Some(why) = cross_site(req, &cfg.text("http.public_url")) {
            let source = auth.source(req);
            warn!(target: LOG, "拦截可疑 POST {}：{why}（来源 {source}）", req.path);
            if req.path.starts_with("/api/") {
                return fail(403, &why);
            }
            return Ok(Response::text(403, why));
        }
        if req.path == "/login" && auth.enabled && auth.form {
            return self.log_in(req, cfg, auth);
        }
        self.guard(req, auth)?;
        match req.path.as_str() {
            "/api/config" => self.save_config(req),
            "/api/task" => self.task_action(req),
            "/api/scan" => {
                self.control.order(|s| s.sweep_now = true);
                ok(json!({"ok": true, "action": "scan", "message": "已开始扫描和同集核对"}))
            }
            "/api/sweep" => {
                self.control.order(|s| s.sweep_now = true);
                let message = "已开始同集核对（Rust 版目前只演练，结果只记录，不会删除）";
                ok(json!({"ok": true, "action": "sweep", "message": message}))
            }
            "/api/retry-now" => {
                let n = db(self.store.retry_all_now())?;
                self.control.order(|_| {});
                let message = format!("已提前 {n} 个待重试文件");
                ok(json!({"ok": true, "action": "retry-now", "affected": n, "message": message}))
            }
            "/api/requeue" => {
                let n = db(self.store.requeue_failed())?;
                self.control.order(|_| {});
                let message = format!("{n} 个失败项已重新入队");
                ok(json!({"ok": true, "action": "requeue", "affected": n, "message": message}))
            }
            "/api/pause" => {
                self.control.order(|s| s.paused = true);
                let message = "已暂停调度，进行中的任务会继续完成";
                ok(json!({"ok": true, "action": "pause", "paused": true, "message": message}))
            }
            "/api/resume" => {
                self.control.order(|s| s.paused = false);
                let message = "已恢复调度";
                ok(json!({"ok": true, "action": "resume", "paused": false, "message": message}))
            }
            "/logout" => Ok(log_out()),
            _ => Ok(Response::text(404, "not found")),
        }
    }

    fn health(&self, cfg: &Config) -> Response {
        let limit = match cfg.number("http.health_stall_seconds") {
            0.0 => 600.0,
            n => n,
        };
        match self.control.silent_for().map(|d| d.as_secs_f64()) {
            Some(age) if age > limit.max(30.0) => Response::text(
                503,
                format!("stalled: main loop heartbeat {age:.0}s ago (limit {limit:.0}s)"),
            ),
            _ => Response::text(200, "ok"),
        }
    }

    fn status(&self, cfg: &Config, auth: &Auth) -> rusqlite::Result<Json> {
        let raw = |key: &str| cfg.root().dig(key).map(Value::to_json);
        let (paused, rounds, last_scan) = {
            let s = self.control.state();
            (s.paused, s.rounds, s.last_scan)
        };
        let queue: serde_json::Map<_, _> = self
            .store
            .counts()?
            .into_iter()
            .map(|(k, n)| (k, n.into()))
            .collect();
        let long_interval = match cfg.integer("retry.long_interval_seconds") {
            0 => 900,
            n => n,
        };
        let upload = cfg.allow_upload();
        Ok(json!({
            "ok": true,
            "dry_run": self.dry_run,
            "paused": paused,
            "need_cookie": !self.uploader.connected(),
            "auth_failed": self.uploader.auth_status(),
            "rate_limited": self.uploader.rate_status(),
            "replacements": self.store.recent_replacements(50)?,
            "retry_pending": self.store.retry_pending()?,
            "scan_rounds": rounds,
            "last_scan": last_scan,
            "server_time": now(),
            "stats": self.store.stats()?,
            "queue": queue,
            "active": self.store.in_progress(50)?,
            "recent": self.store.recent(25)?,
            "auth": {
                "enabled": auth.enabled,
                "mode": if auth.form { "form" } else { "basic" },
                "user": if auth.enabled { auth.username.as_str() } else { "" },
            },
            "config": {
                "source": raw("paths.source"),
                "target_root": raw("paths.target_root"),
                "scan_interval": raw("scan.interval_seconds"),
                "stable_rounds": raw("scan.stable_rounds"),
                "concurrency": raw("upload.concurrency"),
                "small_file_mb": raw("upload.small_file_mb"),
                "upload_mode": if upload { "rapid_then_upload" } else { "rapid_only" },
                "upload_mode_label": if upload {
                    "秒传优先，超时后普通上传"
                } else {
                    "仅秒传（不消耗上行流量）"
                },
                "partsize_mb": raw("upload.partsize_mb"),
                "init_min_interval": raw("upload.init_min_interval"),
                "retry_interval": raw("retry.interval_seconds"),
                "retry_max_count": raw("retry.max_count"),
                "retry_max_hours": raw("retry.max_hours"),
                "retry_long_interval": long_interval,
                "notify_enabled": cfg.flag("notify.enabled"),
                "notify_url": cfg.text("notify.url"),
                "db": raw("state.db"),
            },
        }))
    }

    /// 请求体里的 JSON 对象。不是对象就当成空的。
    fn json_body(req: &mut Request) -> Result<Map, Box<Response>> {
        let raw = req.body()?;
        let parsed = serde_json::from_slice::<Json>(&raw).map(Value::from);
        Ok(match parsed {
            Ok(Value::Map(m)) => m,
            _ => Map::default(),
        })
    }

    fn log_in(&self, req: &mut Request, cfg: &Config, auth: &Auth) -> Reply {
        let source = auth.source(req);
        let from_url = param(&req.query, "next");
        let left = self.failures.locked(&source);
        if left > 0 {
            let error = format!("尝试次数过多，请 {left} 秒后再试");
            return Ok(login_page(cfg, 429, &from_url, "", &error));
        }
        let field: Box<dyn Fn(&str) -> String> =
            if req.header("Content-Type").contains("application/json") {
                let body = Self::json_body(req)?;
                Box::new(move |k| match body.get(k) {
                    Some(v) if v.truthy() => v.to_string(),
                    _ => String::new(),
                })
            } else {
                let body = String::from_utf8_lossy(&req.body()?).into_owned();
                Box::new(move |k| param(&body, k))
            };
        let next = match field("next") {
            n if n.is_empty() => from_url,
            n => n,
        };
        let user = field("username");
        let good = auth.password_ok(&user, &field("password"));
        self.failures.note(&source, good);
        if !good {
            let shown = if user.is_empty() { "-" } else { &user };
            warn!(target: LOG, "登录失败：{shown}（来源 {source}）");
            return Ok(login_page(cfg, 401, &next, &user, "用户名或密码不对"));
        }
        info!(target: LOG, "登录成功：{user}（来源 {source}）");
        let names = [user.as_str(), &auth.username, "user"];
        let name = names.into_iter().find(|n| !n.is_empty()).unwrap_or("user");
        let cookie = session_cookie(&auth.new_session(name), auth.hours * 3600);
        Ok(Response::redirect(safe_next(&next)).with("Set-Cookie", cookie))
    }

    fn save_config(&self, req: &mut Request) -> Reply {
        let body = Self::json_body(req)?;
        let Some(Value::Map(values)) = body.get("values") else {
            return fail(400, "values 需要是对象");
        };
        let clear: Vec<String> = match body.get("clear") {
            Some(Value::List(l)) => l.iter().map(Value::to_string).collect(),
            _ => Vec::new(),
        };
        let edited = self
            .control
            .edit_config(|cfg| settings::apply(cfg, values, &clear));
        let done = match edited {
            Ok(done) => done,
            Err(EditError::Refused(why)) => return fail(400, &why),
            Err(EditError::NotSaved(why)) => return fail(500, &why),
        };
        self.control.order(|s| s.reload |= done.reload);
        let names = match done.changed.is_empty() {
            true => "无变化".into(),
            false => done.changed.join(", "),
        };
        info!(target: LOG, "界面保存配置：{names}");
        let message = if done.restart {
            "已保存；启用面板、监听地址、端口和日志级别需重启容器后生效"
        } else {
            "已保存并生效"
        };
        ok(json!({
            "ok": true, "changed": done.changed, "reload": done.reload,
            "restart": done.restart, "message": message,
        }))
    }

    fn task_action(&self, req: &mut Request) -> Reply {
        let body = Self::json_body(req)?;
        let text = |k| match body.get(k) {
            Some(v) if v.truthy() => v.to_string(),
            _ => String::new(),
        };
        let (path, action) = (text("path"), text("action"));
        if path.is_empty() || db(self.store.get(&path))?.is_none() {
            return fail(404, "未找到该文件记录");
        }
        let retry_now = || self.store.set(&path, &[("next_retry_at", &0)]).map(|()| 1);
        let (affected, message) = match action.as_str() {
            "retry" => (db(self.store.requeue_one(&path))?, "已重新排队，即将处理"),
            "retry-now" => (db(retry_now())?, "已提前到期，即将重试秒传"),
            "upload-now" => {
                let done = if self.control.config().allow_upload() {
                    let n = db(self.store.mark_ready(&path))?;
                    (n, "已跳过等待，立即处理")
                } else {
                    let n = db(retry_now())?;
                    (n, "仅秒传模式：立即重试秒传，不会普通上传")
                };
                self.control.order(|s| s.process_first = Some(path.clone()));
                done
            }
            "delete" => {
                let message = "记录已删除，文件未受影响，下次扫描时会重新入队";
                (db(self.store.forget(&path))?, message)
            }
            other => return fail(400, &format!("不支持的操作：{other}")),
        };
        if action != "delete" {
            self.control.order(|_| {});
        }
        info!(target: LOG, "界面操作 {action} → {path}");
        ok(json!({"ok": true, "affected": affected, "message": message}))
    }
}
