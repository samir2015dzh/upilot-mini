//! 很小的 HTTP 服务：每个连接一个线程，只处理一个请求。
//!
//! 发布版出现 panic 会整个退出，而这里收的是不可信的输入，所以一律返回错误，不能用下标和 unwrap。

use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, Shutdown, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use flate2::Compression;
use flate2::write::GzEncoder;
use log::{debug, warn};

const LOG: &str = "upilot.web";
const MAX_HEAD: usize = 64 * 1024;
/// 设置表单最多几十 KB
const MAX_BODY: usize = 1024 * 1024;
/// 收完一个请求最多等多久，免得发一半就不动的连接一直占着线程
const DEADLINE: Duration = Duration::from_secs(30);
const MAX_CONNECTIONS: usize = 64;
const GZIP_MIN: usize = 1024;
pub const JSON: &str = "application/json; charset=utf-8";

pub struct Request {
    pub method: String,
    pub path: String,
    pub query: String,
    /// 原样的请求地址
    pub target: String,
    pub peer: IpAddr,
    headers: Vec<(String, String)>,
    stream: TcpStream,
    /// 已经收到、还没用掉的请求体
    rest: Vec<u8>,
    deadline: Instant,
}

pub struct Response {
    pub code: u16,
    kind: &'static str,
    body: Vec<u8>,
    headers: Vec<(&'static str, String)>,
}

impl Response {
    pub fn new(code: u16, kind: &'static str, body: impl Into<Vec<u8>>) -> Self {
        Self {
            code,
            kind,
            body: body.into(),
            headers: Vec::new(),
        }
    }

    pub fn text(code: u16, body: impl Into<Vec<u8>>) -> Self {
        Self::new(code, "text/plain; charset=utf-8", body)
    }

    pub fn json(code: u16, body: &serde_json::Value) -> Self {
        Self::new(code, JSON, body.to_string())
    }

    pub fn redirect(to: &str) -> Self {
        // 非 ASCII 和控制字符不能直接放进响应头
        let to = to.bytes().map(|b| match b {
            0x21..=0x7e => char::from(b).to_string(),
            _ => format!("%{b:02X}"),
        });
        Self::text(302, "").with("Location", to.collect::<String>())
    }

    pub fn with(mut self, name: &'static str, value: impl Into<String>) -> Self {
        self.headers.push((name, value.into()));
        self
    }
}

type Failed = Box<Response>;

fn refuse<T>(code: u16, why: &str) -> Result<T, Failed> {
    Err(Box::new(Response::text(code, why)))
}

impl Request {
    /// 收请求头。连接断了或超时返回 Err(None)，不用回应。
    fn read(stream: TcpStream, peer: IpAddr) -> Result<Self, Option<Failed>> {
        let deadline = Instant::now() + DEADLINE;
        let mut buf = Vec::new();
        let mut chunk = [0; 8192];
        loop {
            let n = read_some(&stream, &mut chunk, deadline).unwrap_or(0);
            if n == 0 {
                return Err(None);
            }
            buf.extend(chunk.iter().take(n));
            let mut headers = [httparse::EMPTY_HEADER; 100];
            let mut head = httparse::Request::new(&mut headers);
            match head.parse(&buf) {
                Ok(httparse::Status::Complete(size)) => {
                    let target = head.path.unwrap_or("/");
                    let shown = target.split('#').next().unwrap_or("/");
                    let (path, query) = shown.split_once('?').unwrap_or((shown, ""));
                    let headers = head.headers.iter().map(|h| {
                        let value = String::from_utf8_lossy(h.value).trim().to_string();
                        (h.name.to_string(), value)
                    });
                    return Ok(Self {
                        method: head.method.unwrap_or_default().into(),
                        path: path.into(),
                        query: query.into(),
                        target: target.into(),
                        peer,
                        headers: headers.collect(),
                        rest: buf.get(size..).unwrap_or_default().into(),
                        stream,
                        deadline,
                    });
                }
                Ok(_) if buf.len() < MAX_HEAD => {}
                Ok(_) => return refuse(431, "request headers too large").map_err(Some),
                Err(_) => return refuse(400, "bad request").map_err(Some),
            }
        }
    }

    /// 没有这个头就是空串。
    pub fn header(&self, name: &str) -> &str {
        let found = self
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name));
        found.map_or("", |(_, v)| v)
    }

    pub fn body_len(&self) -> usize {
        self.header("Content-Length").parse().unwrap_or(0)
    }

    /// 收请求体。超过上限、不完整时返回要回给对方的应答。
    pub fn body(&mut self) -> Result<Vec<u8>, Failed> {
        if !self.header("Transfer-Encoding").is_empty() {
            return refuse(411, "Content-Length required");
        }
        let len = self.body_len();
        if len > MAX_BODY {
            warn!(target: LOG, "请求体 {len} 字节超过上限 {MAX_BODY}，已拒绝：{}", self.path);
            return refuse(413, "request body too large");
        }
        if self.header("Expect").eq_ignore_ascii_case("100-continue") {
            let _ = self.stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n");
        }
        let mut chunk = [0; 8192];
        while self.rest.len() < len {
            let n = read_some(&self.stream, &mut chunk, self.deadline).unwrap_or(0);
            if n == 0 {
                return refuse(400, "incomplete request body");
            }
            self.rest.extend(chunk.iter().take(n));
        }
        self.rest.truncate(len);
        Ok(std::mem::take(&mut self.rest))
    }
}

fn read_some(mut s: &TcpStream, buf: &mut [u8], deadline: Instant) -> std::io::Result<usize> {
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(ErrorKind::TimedOut.into());
        }
        s.set_read_timeout(Some(left))?;
        match s.read(buf) {
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            r => return r,
        }
    }
}

/// `Accept-Encoding` 里有 gzip 或 `*`，而且没写 `q=0`。
fn accepts_gzip(header: &str) -> bool {
    let mut parts = header.split(',').map(|p| {
        let mut items = p.split(';').map(str::trim);
        let name = items.next().unwrap_or_default().to_lowercase();
        let q = items.find_map(|i| {
            let (k, v) = i.split_once('=')?;
            (k.trim().eq_ignore_ascii_case("q")).then(|| v.trim().parse().unwrap_or(0.0))
        });
        (name, q.unwrap_or(1.0))
    });
    let found = parts.find(|(name, _)| name == "gzip" || name == "*");
    found.is_some_and(|(_, q): (_, f64)| q > 0.0)
}

fn send(mut stream: &TcpStream, r: Response, accept: &str) -> std::io::Result<()> {
    let mut body = r.body;
    let mut head = format!(
        "HTTP/1.1 {} {}\r\nServer: upilot-mini\r\nConnection: close\r\nContent-Type: {}\r\n\
         Cache-Control: no-store\r\nVary: Accept-Encoding\r\n",
        r.code,
        reason(r.code),
        r.kind
    );
    if body.len() >= GZIP_MIN && accepts_gzip(accept) {
        let mut gz = GzEncoder::new(Vec::new(), Compression::fast());
        gz.write_all(&body)?;
        body = gz.finish()?;
        head += "Content-Encoding: gzip\r\n";
    }
    for (k, v) in &r.headers {
        head += &format!("{k}: {v}\r\n");
    }
    head += &format!("Content-Length: {}\r\n\r\n", body.len());
    let mut all = head.into_bytes();
    all.append(&mut body);
    stream.set_write_timeout(Some(DEADLINE))?;
    stream.write_all(&all)?;
    // 对方可能还在发请求体。直接关掉会让它连应答都收不到，所以先收走一小段
    stream.shutdown(Shutdown::Write)?;
    let deadline = Instant::now() + Duration::from_secs(1);
    let mut sink = [0; 8192];
    for _ in 0..64 {
        if read_some(stream, &mut sink, deadline)? == 0 {
            break;
        }
    }
    Ok(())
}

fn reason(code: u16) -> &'static str {
    match code {
        200 => "OK",
        302 => "Found",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        411 => "Length Required",
        413 => "Content Too Large",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        501 => "Not Implemented",
        503 => "Service Unavailable",
        _ => "Internal Server Error",
    }
}

/// 在后台接受连接，每个请求交给 `handler`。
pub fn serve(
    listener: TcpListener,
    handler: impl Fn(&mut Request) -> Response + Send + Sync + 'static,
) {
    let handler = Arc::new(handler);
    let open = Arc::new(AtomicUsize::new(0));
    thread::spawn(move || {
        loop {
            let (stream, peer) = match listener.accept() {
                Ok(c) => c,
                Err(e) => {
                    // 比如文件描述符用光了：歇一下再来，别空转
                    debug!(target: LOG, "接受连接失败：{e}");
                    thread::sleep(Duration::from_millis(100));
                    continue;
                }
            };
            if open.fetch_add(1, Ordering::Relaxed) >= MAX_CONNECTIONS {
                open.fetch_sub(1, Ordering::Relaxed);
                debug!(target: LOG, "同时打开的连接太多，已断开一个（{peer}）");
                continue;
            }
            let (handler, open_now) = (handler.clone(), open.clone());
            let spawned = thread::Builder::new().spawn(move || {
                handle(stream, peer.ip(), &*handler);
                open_now.fetch_sub(1, Ordering::Relaxed);
            });
            if spawned.is_err() {
                open.fetch_sub(1, Ordering::Relaxed);
            }
        }
    });
}

fn handle(stream: TcpStream, peer: IpAddr, handler: &impl Fn(&mut Request) -> Response) {
    let Ok(out) = stream.try_clone() else { return };
    let (response, accept) = match Request::read(stream, peer) {
        Ok(mut req) => (handler(&mut req), req.header("Accept-Encoding").to_string()),
        Err(Some(response)) => (*response, String::new()),
        Err(None) => return,
    };
    if let Err(e) = send(&out, response, &accept) {
        debug!(target: LOG, "应答中断：{e}"); // 刷新页面、关标签页都会这样
    }
}

/// 解 `%XX` 和 `+`。
fn decode(s: &str) -> String {
    unquote(&s.replace('+', " "))
}

/// 解开 `%XX`。
pub fn unquote(s: &str) -> String {
    let hex = |b: Option<&u8>| b.and_then(|b| char::from(*b).to_digit(16));
    let mut out = Vec::with_capacity(s.len());
    let mut rest = s.as_bytes();
    while let Some((&b, tail)) = rest.split_first() {
        rest = tail;
        match (b, hex(tail.first()), hex(tail.get(1))) {
            (b'%', Some(hi), Some(lo)) => {
                out.push((hi * 16 + lo) as u8);
                rest = tail.get(2..).unwrap_or_default();
            }
            _ => out.push(b),
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// 查询串或表单里的一项，同名的取第一个。没有就是空串。
pub fn param(query: &str, name: &str) -> String {
    let mut pairs = query.split('&').filter_map(|p| p.split_once('='));
    let found = pairs.find(|(k, v)| !v.is_empty() && decode(k) == name);
    found.map(|(_, v)| decode(v)).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn odd_input_is_decoded_without_panicking() {
        assert_eq!(decode("a%20b+c%E4%B8%AD"), "a b c中");
        assert_eq!(decode("%"), "%");
        assert_eq!(decode("%4"), "%4");
        assert_eq!(decode("%zz%é%ff"), "%zz%é\u{fffd}");
        assert_eq!(param("a=&b=1&a=2&a=3", "a"), "2");
        assert_eq!(param("&&=&a", "a"), "");
    }

    #[test]
    fn gzip_negotiation() {
        for yes in ["gzip, deflate", "br;q=1, *;q=0.5", "GZIP;q=1.0"] {
            assert!(accepts_gzip(yes), "{yes}");
        }
        for no in ["", "identity", "gzip;q=0", "gzip; q=x", "br"] {
            assert!(!accepts_gzip(no), "{no}");
        }
    }
}
