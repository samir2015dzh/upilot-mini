//! 115 的 HTTP 接口。只实现用到的几个，请求内容与 p115client 0.0.9.7.2 相同。

use std::io::Read;
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sha1::{Digest, Sha1};
use ureq::Agent;
use ureq::http::{Response, request};

use crate::cipher::{UploadInit, decrypt, hex, quote};
use crate::error::{Error, Result, check};
use crate::oss::Token;
use crate::value::Value;

pub(crate) const APP_VERSION: &str = "36.2.28";
const WEB_API: &str = "https://webapi.115.com";
pub(crate) const UPLOAD_API: &str = "https://uplb.115.com";
/// 列目录每页要多少条
pub const PAGE: usize = 1150;
/// 应答超过这么大就不正常了
const MAX_REPLY: u64 = 16 * 1024 * 1024;

pub struct Client {
    pub(crate) agent: Agent,
    cookie: String,
    user_key: Mutex<Option<String>>,
    pub(crate) oss_token: Mutex<Option<Token>>,
    gateway: Option<String>,
}

impl Client {
    pub fn new(cookie: &str) -> Self {
        let agent = Agent::config_builder()
            .http_status_as_error(false)
            .user_agent("Mozilla/5.0")
            .proxy(None) // 与 Python 版一致：不理会 http_proxy 环境变量
            .timeout_connect(Some(Duration::from_secs(15)))
            .timeout_global(Some(Duration::from_secs(60)))
            .build()
            .new_agent();
        let pairs: Vec<&str> = cookie
            .split(';')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .collect();
        Self {
            agent,
            cookie: pairs.join("; "),
            user_key: Mutex::new(None),
            oss_token: Mutex::new(None),
            gateway: None,
        }
    }

    /// 测试用：请求改投到这个地址，原来的主机名放在 `x-orig-host` 头里。
    pub fn with_gateway(mut self, url: &str) -> Self {
        self.gateway = Some(url.trim_end_matches('/').into());
        self
    }

    /// 不带 cookie 的请求，`url` 是完整地址。
    pub(crate) fn request(&self, method: &str, url: &str) -> request::Builder {
        let start = url.find("://").map_or(0, |i| i + 3);
        let end = url[start..].find('/').map_or(url.len(), |i| start + i);
        let (origin, path_query) = url.split_at(end);
        let req = ureq::http::Request::builder()
            .method(method)
            .uri(self.url(origin, path_query));
        match self.gateway {
            Some(_) => req.header("x-orig-host", &origin[start..]),
            None => req,
        }
    }

    fn url(&self, origin: &str, path_query: &str) -> String {
        format!("{}{path_query}", self.gateway.as_deref().unwrap_or(origin))
    }

    fn get(&self, origin: &str, path_query: &str) -> Result<Vec<u8>> {
        let mut req = self
            .agent
            .get(self.url(origin, path_query))
            .header("cookie", &self.cookie)
            .header("referer", origin);
        if self.gateway.is_some() {
            req = req.header("x-orig-host", origin.trim_start_matches("https://"));
        }
        read_reply(req.call())
    }

    /// `UID=100_A1_...` 里的 100
    fn user_id(&self) -> Result<&str> {
        self.cookie
            .split("; ")
            .find_map(|p| p.strip_prefix("UID="))
            .and_then(|v| v.split('_').next())
            .filter(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
            .ok_or_else(|| Error::Other("cookie 里没有有效的 UID".into()))
    }

    /// 上传签名要用的 userkey，每个账号固定不变，取到一次就记住。
    fn user_key(&self) -> Result<String> {
        let mut cached = self.user_key.lock().unwrap();
        if let Some(key) = &*cached {
            return Ok(key.clone());
        }
        let resp = check(parse_json(&self.get(WEB_API, "/files/uploadinfo")?)?)?;
        let key = resp
            .dig("userkey")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::Other(format!("取不到 userkey：{resp}")))?;
        *cached = Some(key.into());
        Ok(key.into())
    }

    /// 建好整条目录，返回原始应答（可能是 `state: false`）。
    pub fn make_dirs(&self, path: &str) -> Result<Value> {
        let path = quote(path);
        let url =
            format!("/files/get_path_id?path={path}&parent_id=0&is_create=1&app_ver={APP_VERSION}");
        parse_json(&self.get(WEB_API, &url)?)
    }

    /// 列目录的一页，返回原始应答。115 单页最多 1150 条。
    pub fn list_page(&self, dir_id: i64, offset: usize) -> Result<Value> {
        let url = format!(
            "/files?aid=1&count_folders=1&limit={PAGE}&offset={offset}\
             &record_open_time=1&show_dir=1&cid={dir_id}&cur=1&app_ver={APP_VERSION}"
        );
        check(parse_json(&self.get(WEB_API, &url)?)?)
    }

    /// 把一个文件移进回收站，返回原始应答（可能是 `state: false`）。
    pub fn trash(&self, file_id: &str) -> Result<Value> {
        let req = self
            .request("POST", &format!("{WEB_API}/rb/delete"))
            .header("cookie", &self.cookie)
            .header("referer", WEB_API)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(format!("fid={}", quote(file_id)))
            .map_err(|e| Error::Other(e.to_string()))?;
        parse_json(&read_reply(self.agent.run(req))?)
    }

    /// 上传初始化：命中秒传时 115 直接入库，没命中时说明要怎么传。
    ///
    /// 大文件会被要求再证明一次：115 给出一段字节范围，`read_range` 读出来算 SHA1 后重发。
    pub fn upload_init(
        &self,
        name: &str,
        size: u64,
        sha1: &str,
        dir_id: i64,
        read_range: impl Fn(&str) -> std::io::Result<Vec<u8>>,
    ) -> Result<Value> {
        let mut init = UploadInit {
            user_id: self.user_id()?.into(),
            user_key: self.user_key()?,
            app_version: APP_VERSION.into(),
            file_name: name.into(),
            file_id: sha1.to_uppercase(),
            file_size: size,
            target: format!("U_1_{dir_id}"),
            ..Default::default()
        };
        let resp = self.upload_init_once(&init)?;
        if resp.dig("status") != Some(&Value::Int(7)) {
            return Ok(resp);
        }
        let text = |key: &str| resp.dig(key).map(Value::to_string).unwrap_or_default();
        let range = text("sign_check");
        let bytes =
            read_range(&range).map_err(|e| Error::Other(format!("读不了校验范围 {range}：{e}")))?;
        init.sign_key = text("sign_key");
        init.sign_val = hex(Sha1::digest(&bytes)).to_uppercase();
        self.upload_init_once(&init)
    }

    fn upload_init_once(&self, init: &UploadInit) -> Result<Value> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let (token, body) = init.seal(now as u32);
        let path = format!("/4.0/initupload.php?k_ec={}", quote(&token));
        let v = APP_VERSION;
        let mut req = self
            .agent
            .post(self.url(UPLOAD_API, &path))
            .header("cookie", &self.cookie)
            .header("referer", UPLOAD_API)
            .header("content-type", "application/x-www-form-urlencoded")
            .header(
                "user-agent",
                format!("Mozilla/5.0 115disk/{v} 115Browser/{v} 115wangpan_android/{v}"),
            );
        if self.gateway.is_some() {
            req = req.header("x-orig-host", UPLOAD_API.trim_start_matches("https://"));
        }
        let raw = read_reply(req.send(&body))?;
        // 正常应答是加密的，网关报错可能是明文 JSON
        let resp = match parse_json(&raw) {
            Ok(v) => v,
            Err(_) => parse_json(&decrypt(&raw).map_err(Error::Other)?)?,
        };
        if resp.dig("status").is_none() {
            check(resp.clone())?;
            return Err(Error::Other(format!("上传初始化的应答看不懂：{resp}")));
        }
        Ok(resp)
    }
}

pub(crate) fn network(e: ureq::Error) -> Error {
    Error::Network(e.to_string())
}

pub(crate) fn read_reply(
    resp: std::result::Result<Response<ureq::Body>, ureq::Error>,
) -> Result<Vec<u8>> {
    let mut resp = resp.map_err(network)?;
    let status = resp.status();
    if status.as_u16() >= 400 {
        return Err(Error::Http {
            status: status.as_u16(),
            reason: status.canonical_reason().unwrap_or("").into(),
        });
    }
    let mut out = Vec::new();
    resp.body_mut()
        .as_reader()
        .take(MAX_REPLY)
        .read_to_end(&mut out)
        .map_err(|e| Error::Network(e.to_string()))?;
    Ok(out)
}

pub(crate) fn parse_json(raw: &[u8]) -> Result<Value> {
    serde_json::from_slice::<serde_json::Value>(raw)
        .map(Value::from)
        .map_err(|_| {
            let head: String = String::from_utf8_lossy(raw).chars().take(120).collect();
            Error::Other(format!("115 的应答不是 JSON：{head}"))
        })
}
