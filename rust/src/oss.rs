//! 阿里云 OSS 的分块上传接口，请求内容与 p115oss 相同。
//!
//! 文件数据是直接传给阿里云的，只用 115 发的临时令牌签名，不带 115 cookie。

use std::io::Read;
use std::time::Duration;

use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
use chrono::{TimeDelta, Utc};
use hmac::{Hmac, KeyInit, Mac};
use md5::{Digest, Md5};
use sha1::Sha1;
use ureq::http::Response;
use ureq::{AsSendBody, Body, SendBody};

use crate::cipher::{hex, quote};
use crate::client::{Client, UPLOAD_API, network, parse_json, read_reply};
use crate::error::{Error, Result, check};
use crate::value::Value;

/// 这么久一个字节都收发不了，就当连接断了
const STALLED: Duration = Duration::from_secs(60);
/// 合并时阿里云要先回调 115，比平时慢
const MERGING: Duration = Duration::from_secs(300);

/// 115 发的临时令牌，约一小时有效。
#[derive(Clone)]
pub(crate) struct Token {
    id: String,
    secret: String,
    security: String,
    expires: String,
}

/// 一个没传完的上传任务。
pub struct Upload {
    pub url: String,
    pub id: String,
    /// 传完后阿里云拿它通知 115 入库
    pub callback: Value,
}

/// 云端已有的一块。
#[derive(Clone, Debug, PartialEq)]
pub struct Part {
    pub number: u64,
    pub etag: String,
    pub size: u64,
}

/// 上传地址：桶名放在域名里。
pub fn object_url(object: &str, bucket: &str, endpoint: &str) -> String {
    let (scheme, rest) = endpoint.split_once("://").unwrap_or(("http", endpoint));
    let host = rest.split(['/', '?', '#', ':']).next().unwrap_or("");
    let suffix = if host.contains('.') {
        ""
    } else {
        ".aliyuncs.com"
    };
    format!(
        "{scheme}://{bucket}.{}{suffix}/{object}",
        host.to_lowercase()
    )
}

/// 参与签名的查询参数，这里只会用到这几个。
const SIGNED: [&str; 4] = ["partNumber", "sequential", "uploadId", "uploads"];

fn query(params: &[(&str, &str)]) -> String {
    let pairs = params
        .iter()
        .map(|(k, v)| format!("{k}={}", quote(v).replace('/', "%2F")));
    pairs.collect::<Vec<_>>().join("&")
}

/// OSS 的 V1 签名。`headers` 只传 `x-oss-` 开头的，按名字排好序。
fn sign(
    token: &Token,
    method: &str,
    url: &str,
    params: &[(&str, &str)],
    kind: &str,
    date: &str,
    headers: &[(&str, &str)],
) -> String {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    let bucket = host.split('.').next().unwrap_or("");
    let mut signed: Vec<_> = params
        .iter()
        .filter(|(k, v)| SIGNED.contains(k) && !v.is_empty())
        .copied()
        .collect();
    signed.sort();
    let query = match query(&signed) {
        q if q.is_empty() => q,
        q => format!("?{q}"),
    };
    let headers: Vec<_> = headers.iter().map(|(k, v)| format!("{k}:{v}")).collect();
    let text = format!(
        "{method}\n\n{kind}\n{date}\n{}\n/{bucket}/{path}{query}",
        headers.join("\n")
    );
    let mut mac = Hmac::<Sha1>::new_from_slice(token.secret.as_bytes()).expect("HMAC 不限密钥长度");
    mac.update(text.as_bytes());
    let mac = BASE64.encode(mac.finalize().into_bytes());
    format!("OSS {}:{mac}", token.id)
}

/// 取 `<name>` 里的文字。OSS 的应答没有嵌套同名标签，用不着完整的 XML 解析。
fn tag(xml: &str, name: &str) -> Option<String> {
    let (_, rest) = xml.split_once(&format!("<{name}>"))?;
    let (text, _) = rest.split_once(&format!("</{name}>"))?;
    let text = text.trim().replace("&quot;", "\"").replace("&#34;", "\"");
    Some(text.replace("&amp;", "&"))
}

fn too_strange(what: &str, reply: &str) -> Error {
    let head: String = reply.chars().take(200).collect();
    Error::Other(format!("{what}：{head}"))
}

/// 边读文件边算 MD5、边报进度。读不满说好的长度就报错，不会悄悄少传。
struct PartReader<'a> {
    file: &'a mut dyn Read,
    left: u64,
    hash: Md5,
    on_read: &'a mut dyn FnMut(u64),
    failed: Option<String>,
}

impl Read for PartReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.left == 0 {
            return Ok(0);
        }
        let want = buf.len().min(self.left.min(1 << 20) as usize);
        let n = self.file.read(&mut buf[..want]).and_then(|n| match n {
            0 if want > 0 => Err(std::io::Error::other("文件变短了")),
            n => Ok(n),
        });
        let n = n.inspect_err(|e| self.failed = Some(e.to_string()))?;
        self.hash.update(&buf[..n]);
        self.left -= n as u64;
        (self.on_read)(n as u64);
        Ok(n)
    }
}

impl Client {
    fn oss_token(&self) -> Result<Token> {
        let mut cached = self.oss_token.lock().unwrap();
        let soon = (Utc::now() + TimeDelta::minutes(5)).format("%FT%TZ");
        if let Some(t) = cached.as_ref().filter(|t| t.expires > soon.to_string()) {
            return Ok(t.clone());
        }
        let req = self.request("GET", &format!("{UPLOAD_API}/3.0/gettoken.php"));
        let req = req.body(()).map_err(|e| Error::Other(e.to_string()))?;
        let resp = check(parse_json(&read_reply(self.agent.run(req))?)?)?;
        let text = |k| resp.dig(k).map(Value::to_string).unwrap_or_default();
        if text("StatusCode") != "200" {
            let why = [text("ErrorCode"), text("ErrorMessage")].join(" ");
            return Err(Error::Other(format!("115 没有给出上传令牌：{why}")));
        }
        let token = Token {
            id: text("AccessKeyId"),
            secret: text("AccessKeySecret"),
            security: text("SecurityToken"),
            expires: text("Expiration"),
        };
        *cached = Some(token.clone());
        Ok(token)
    }

    /// 发一个签好名的请求。4xx / 5xx 转成错误，带上 OSS 给的原因。
    fn oss_send(
        &self,
        method: &str,
        url: &str,
        params: &[(&str, &str)],
        extra: &[(&str, &str)],
        body: impl AsSendBody,
        wait: Duration,
    ) -> Result<Response<Body>> {
        let token = self.oss_token()?;
        let date = Utc::now().format("%a, %d %b %Y %H:%M:%S GMT").to_string();
        let mut headers: Vec<_> = extra.iter().filter(|h| h.0.starts_with("x-oss-")).collect();
        let security = ("x-oss-security-token", token.security.as_str());
        headers.push(&security);
        headers.sort();
        let headers: Vec<_> = headers.into_iter().copied().collect();
        let kind = extra.iter().find(|h| h.0 == "content-type");
        let kind = kind.map_or("", |h| h.1);
        let auth = sign(&token, method, url, params, kind, &date, &headers);

        let mut req = self.request(method, &format!("{url}?{}", query(params)));
        for (k, v) in extra.iter().chain([&security]) {
            req = req.header(*k, *v);
        }
        let req = req.header("date", date).header("authorization", auth);
        let req = req.body(body).map_err(|e| Error::Other(e.to_string()))?;
        // 整个请求要多久取决于分块大小和上行带宽，只能限制「多久没有动静」
        let req = self.agent.configure_request(req);
        let req = req
            .timeout_global(None)
            .timeout_per_write(Some(STALLED))
            .timeout_recv_response(Some(wait))
            .timeout_recv_body(Some(STALLED))
            .build();
        let mut resp = self.agent.run(req).map_err(network)?;
        let status = resp.status();
        if status.as_u16() < 400 {
            return Ok(resp);
        }
        let mut text = Vec::new();
        let _ = resp
            .body_mut()
            .as_reader()
            .take(4096)
            .read_to_end(&mut text);
        let code = tag(&String::from_utf8_lossy(&text), "Code").unwrap_or_default();
        let reason = status.canonical_reason().unwrap_or("");
        Err(Error::Http {
            status: status.as_u16(),
            reason: format!("{reason} {code}").trim().into(),
        })
    }

    fn oss_text(resp: Response<Body>) -> Result<String> {
        Ok(String::from_utf8_lossy(&read_reply(Ok(resp))?).into_owned())
    }

    /// 新开一个上传任务，返回它的编号。
    pub fn oss_begin(&self, url: &str) -> Result<String> {
        let params = [("sequential", "1"), ("uploads", "1")];
        let text = Self::oss_text(self.oss_send("POST", url, &params, &[], (), STALLED)?)?;
        tag(&text, "UploadId")
            .filter(|id| !id.is_empty())
            .ok_or_else(|| too_strange("阿里云没有给出上传编号", &text))
    }

    /// 云端已经收到哪些分块。
    pub fn oss_parts(&self, up: &Upload) -> Result<Vec<Part>> {
        let (mut out, mut after) = (Vec::new(), "0".to_string());
        loop {
            let params = [("uploadId", up.id.as_str()), ("part-number-marker", &after)];
            let text = Self::oss_text(self.oss_send("GET", &up.url, &params, &[], (), STALLED)?)?;
            for part in text.split("<Part>").skip(1) {
                let number = |k| tag(part, k).and_then(|v| v.parse().ok());
                let (Some(n), Some(size), Some(etag)) =
                    (number("PartNumber"), number("Size"), tag(part, "ETag"))
                else {
                    return Err(too_strange("阿里云的分块列表看不懂", part));
                };
                let number = n;
                out.push(Part { number, etag, size });
            }
            let next = tag(&text, "NextPartNumberMarker").unwrap_or_default();
            // 编号必须往前走，免得在同一页上转圈
            let more = next.parse::<u64>().ok() > after.parse::<u64>().ok();
            if tag(&text, "IsTruncated").as_deref() != Some("true") || !more {
                return Ok(out);
            }
            after = next;
        }
    }

    /// 传一块。`on_read` 收到每次读出的字节数。
    pub fn oss_put(
        &self,
        up: &Upload,
        number: u64,
        file: &mut dyn Read,
        size: u64,
        on_read: &mut dyn FnMut(u64),
    ) -> Result<Part> {
        let mut data = PartReader {
            file,
            left: size,
            hash: Md5::new(),
            on_read,
            failed: None,
        };
        let sent = self.oss_send(
            "PUT",
            &up.url,
            &[("partNumber", &number.to_string()), ("uploadId", &up.id)],
            &[("content-length", &size.to_string())],
            SendBody::from_reader(&mut data),
            STALLED,
        );
        if let Some(why) = data.failed {
            return Err(Error::Other(format!("读不了要上传的文件：{why}")));
        }
        let resp = sent?;
        let etag = resp.headers().get("etag").and_then(|v| v.to_str().ok());
        let etag = etag.unwrap_or_default().to_string();
        let md5 = hex(data.hash.finalize());
        if !etag.trim_matches('"').eq_ignore_ascii_case(&md5) {
            return Err(Error::Other(format!(
                "第 {number} 块传坏了：本地 MD5 是 {md5}，阿里云收到的是 {etag}"
            )));
        }
        Ok(Part { number, etag, size })
    }

    /// 合并分块并让 115 入库，返回 115 的应答。
    ///
    /// 数据到了阿里云不等于进了网盘：回调 115 失败时，阿里云照样返回 2xx，正文是一段 XML。
    /// 当成功处理的话，开着「传完删本地」就会丢文件，所以必须看到 115 自己的 JSON。
    pub fn oss_finish(&self, up: &Upload, parts: &[Part]) -> Result<Value> {
        let list = parts.iter().map(|p| {
            let (n, etag) = (p.number, &p.etag);
            format!("<Part><PartNumber>{n}</PartNumber><ETag>{etag}</ETag></Part>")
        });
        let list = list.collect::<String>();
        let body = format!("<CompleteMultipartUpload>{list}</CompleteMultipartUpload>");
        let field = |k| BASE64.encode(up.callback.dig(k).map(Value::to_string).unwrap_or_default());
        let headers = [
            ("content-type", "text/xml"),
            ("x-oss-callback", &*field("callback")),
            ("x-oss-callback-var", &*field("callback_var")),
        ];
        let params = [("uploadId", up.id.as_str())];
        let text =
            Self::oss_text(self.oss_send("POST", &up.url, &params, &headers, &body, MERGING)?)?;
        match serde_json::from_str::<serde_json::Value>(&text).map(Value::from) {
            Ok(v) if v.as_map().is_some() => check(v),
            _ => Err(too_strange("分块已传完，但 115 没有确认入库", &text)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bucket_goes_into_the_host() {
        for (endpoint, want) in [
            (
                "https://oss-cn-shenzhen.aliyuncs.com",
                "https://b.oss-cn-shenzhen.aliyuncs.com/o",
            ),
            (
                "http://oss-cn-hangzhou",
                "http://b.oss-cn-hangzhou.aliyuncs.com/o",
            ),
        ] {
            assert_eq!(object_url("o", "b", endpoint), want);
        }
    }

    #[test]
    fn a_shrunken_file_is_an_error_not_a_short_part() {
        let mut data = &b"abc"[..];
        let mut read = 0;
        let mut on_read = |n| read += n;
        let mut r = PartReader {
            file: &mut data,
            left: 4,
            hash: Md5::new(),
            on_read: &mut on_read,
            failed: None,
        };
        assert!(r.read_to_end(&mut Vec::new()).is_err());
        assert!(r.failed.is_some());
        assert_eq!(read, 3);
    }
}
