//! 向 115 发请求时的错误，以及「该怎么处理它」的分类。对应 `app/p115.py` 的 `is_*` 判断。

use std::fmt;

use crate::value::Value;

const EIO: i32 = 5;
const EAGAIN: i32 = 11;
const EBUSY: i32 = 16;
/// Linux 没有 EAUTH，p115client 自己定的值
const EAUTH: i32 = 137;
/// 「超出授权应用个数上限」：errno 是 EDQUOT，但 p115client 归在认证错误里
const TOO_MANY_APPS: i64 = 40140122;

/// 115 业务码 → errno，取自 p115client 0.0.9.7.2 的 `check_response`（parity.py 会核对）。
/// 不在表里的一律是 EIO。
#[rustfmt::skip]
const ERRNO: &[(i64, i32)] = &[
    (2, 5), (99, 137), (911, 137), (1001, 22), (10004, 22), (10014, 2), (20001, 22), (20002, 22),
    (20003, 22), (20004, 17), (20009, 2), (20013, 2), (20018, 2), (20020, 22), (20021, 22),
    (31001, 2), (31003, 2), (31004, 2), (50003, 2), (50015, 2), (50028, 27), (50038, 13),
    (51011, 1), (51012, 16), (70004, 21), (70005, 2), (70008, 2), (90008, 2), (91002, 134),
    (91004, 134), (91005, 28), (231011, 2), (300104, 27), (300105, 27), (320001, 22), (430004, 2),
    (590075, 16), (800001, 2), (980006, 38), (990001, 137), (990002, 22), (990003, 5),
    (990005, 16), (990009, 16), (990019, 16), (990023, 134), (4100026, 2), (4100030, 5),
    (40100000, 22), (40101004, 137), (40101009, 137), (40101010, 137), (40101017, 137),
    (40101032, 137), (40110000, 11), (40140100, 22), (40140101, 22), (40140102, 22),
    (40140103, 22), (40140104, 22), (40140105, 5), (40140106, 22), (40140107, 22), (40140108, 22),
    (40140109, 22), (40140110, 22), (40140111, 22), (40140112, 22), (40140113, 22), (40140114, 22),
    (40140115, 22), (40140116, 5), (40140117, 16), (40140118, 22), (40140119, 22), (40140120, 22),
    (40140121, 22), (40140122, 122), (40140123, 22), (40140124, 22), (40140125, 22),
    (40140126, 22), (40140127, 22), (40140128, 22), (40140129, 22), (40140130, 22), (40140131, 22),
    (40140132, 22), (40140133, 22), (40140134, 22), (40140135, 22), (40140136, 22),
];

const RATE_LIMIT_TEXT: [&str; 5] = [
    "已达到当前访问上限",
    "访问上限",
    "操作过于频繁",
    "操作太频繁",
    "触发风控",
];
const RATE_LIMIT_CODE: i64 = 590075;
const RATE_LIMIT_HTTP: [i64; 2] = [429, 405];
const SOFT_BUSY_CODES: [i64; 5] = [990005, 990009, 990019, 51012, 40110000];
const SOFT_BUSY_TEXT: [&str; 3] = ["尚未执行完成", "类似任务正在处理", "请求异常需要重试"];

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Debug)]
pub enum Error {
    /// 115 明确说失败了（`state: false`）
    Api {
        errno: i32,
        resp: Value,
    },
    /// HTTP 状态码 4xx / 5xx
    Http {
        status: u16,
        reason: String,
    },
    /// 连不上、超时、断开
    Network(String),
    Other(String),
    /// 普通上传失败。怎么处理既看原因，也看传到了哪一步
    Upload {
        stage: Stage,
        source: Box<Error>,
    },
}

/// 普通上传断在哪一步。
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Stage {
    /// 还没开始传数据
    Before,
    /// 传成了至少一块：下次接着传就行
    Moving,
    /// 这次一块都没传成，或者传完了却没能入库。反复重来会白费上行流量，要算一次异常
    Stuck,
}

impl Error {
    pub fn upload(stage: Stage, source: Error) -> Self {
        let source = Box::new(source);
        Error::Upload { stage, source }
    }

    /// 真正的原因，不管外面包没包「普通上传失败」。
    fn cause(&self) -> &Error {
        match self {
            Error::Upload { source, .. } => source.cause(),
            other => other,
        }
    }

    pub fn stage(&self) -> Option<Stage> {
        match self {
            Error::Upload { stage, .. } => Some(*stage),
            _ => None,
        }
    }

    /// 登录失效、cookie 过期、被踢下线。
    pub fn is_auth(&self) -> bool {
        match self.cause() {
            Error::Api { errno, resp } => {
                *errno == EAUTH || business_code(resp) == Some(TOO_MANY_APPS)
            }
            _ => false,
        }
    }

    /// 115 的硬限流或风控：应暂停所有请求，也不能当成「没命中」。
    pub fn is_rate_limited(&self) -> bool {
        match self.cause() {
            Error::Api { resp, .. } => rate_limited(resp),
            Error::Http { status, .. } => RATE_LIMIT_HTTP.contains(&i64::from(*status)),
            other => has_any(&other.to_string(), &RATE_LIMIT_TEXT),
        }
    }

    /// 上一个操作还没做完，或单次请求要重试：只推迟这一个文件。
    pub fn is_soft_busy(&self) -> bool {
        if self.is_rate_limited() || self.is_auth() {
            return false;
        }
        match self.cause() {
            Error::Api { errno, resp } => {
                [EAGAIN, EBUSY].contains(errno)
                    || business_code(resp).is_some_and(|c| SOFT_BUSY_CODES.contains(&c))
                    || has_any(&resp.to_string(), &SOFT_BUSY_TEXT)
            }
            other => has_any(&other.to_string(), &SOFT_BUSY_TEXT),
        }
    }

    /// 网络不通或 115 的服务器暂时出错。不是文件的问题，过一会儿再试就行。
    pub fn is_unreachable(&self) -> bool {
        match self.cause() {
            Error::Network(_) => true,
            Error::Http { status, .. } => matches!(status, 500 | 502..=504),
            _ => false,
        }
    }

    /// 值得原地等几秒再试。
    pub fn is_transient(&self) -> bool {
        self.is_unreachable()
            || matches!(self.cause(), Error::Api { errno, .. } if [EAGAIN, EBUSY].contains(errno))
    }

    /// 给人看的原因，不带 errno 前缀。
    pub fn detail(&self) -> String {
        match self.cause() {
            Error::Api { resp, .. } => resp.to_string(),
            other => other.to_string(),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Api { errno, resp } => write!(f, "[Errno {errno}] {resp}"),
            Error::Http { status, reason } => write!(f, "HTTP Error {status}: {reason}"),
            Error::Network(s) => write!(f, "网络不通：{s}"),
            Error::Other(s) => f.write_str(s),
            Error::Upload { source, .. } => write!(f, "分块上传失败：{source}"),
        }
    }
}

impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Self {
        Error::Other(format!("状态库出错：{e}"))
    }
}

fn has_any(text: &str, needles: &[&str]) -> bool {
    needles.iter().any(|n| text.contains(n))
}

/// Python 的 `int(x)`，转不了返回 None。
pub fn to_int(v: &Value) -> Option<i64> {
    match v {
        Value::Int(i) => Some(*i),
        Value::Bool(b) => Some(i64::from(*b)),
        Value::Float(f) if f.is_finite() => Some(*f as i64),
        Value::Str(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// 115 的业务码。1000 以下的不算，那可能是 HTTP 状态码或别的计数。
fn business_code(resp: &Value) -> Option<i64> {
    ["errno", "errNo", "errcode", "errCode", "code", "msg_code"]
        .iter()
        .filter_map(|k| to_int(resp.dig(k)?))
        .find(|n| *n >= 1000)
}

/// 应答内容是不是在说「限流了」。HTTP 200 的正文里也可能是。
pub fn rate_limited(resp: &Value) -> bool {
    business_code(resp) == Some(RATE_LIMIT_CODE)
        || has_any(&resp.to_string(), &RATE_LIMIT_TEXT)
        || ["status_code", "status", "code"]
            .iter()
            .filter_map(|k| to_int(resp.dig(k)?))
            .any(|n| RATE_LIMIT_HTTP.contains(&n))
}

/// 115 返回 `state: false` 时转成错误。
pub fn check(mut resp: Value) -> Result<Value> {
    let Some(m) = resp.as_map_mut() else {
        return Err(Error::Api { errno: EIO, resp });
    };
    if m.get("state").is_none_or(Value::truthy) {
        return Ok(resp);
    }
    let first = |m: &crate::value::Map, keys: &[&str]| keys.iter().find_map(|k| m.get(k).cloned());
    let code = first(
        m,
        &["errno", "errNo", "errcode", "errCode", "code", "msg_code"],
    )
    .filter(Value::truthy);
    let errno = if let Some(code) = code {
        if !m.contains("errno") {
            m.insert("errno", code.clone());
        }
        if !m.contains("error") {
            let text = first(m, &["msg", "error_msg", "message"]).unwrap_or(Value::Null);
            m.insert("error", text);
        }
        match code {
            Value::Int(c) => ERRNO.iter().find(|(k, _)| *k == c).map_or(EIO, |(_, e)| *e),
            _ => EIO,
        }
    } else {
        match m.get("error").and_then(Value::as_str) {
            Some(e) if e.contains("文件不存在") || e.contains("目录不存在") => 2,
            Some(e) if e.contains("目录名称已存在") => 17,
            _ => EIO,
        }
    };
    Err(Error::Api { errno, resp })
}
