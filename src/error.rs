//! 向 115 发请求时的错误，以及「该怎么处理它」的分类。

use std::fmt;

use crate::value::{Dig, Value};

/// 登录失效、cookie 过期、被踢下线。码表取自 p115client 0.0.9.7.2 的 `check_response`，每周自动核对
const AUTH: [i64; 9] = [
    99, 911, 990001, 40101004, 40101009, 40101010, 40101017, 40101032, 40140122,
];
/// 上一个操作还没做完，或单次请求要重试
const BUSY: [i64; 6] = [51012, 990005, 990009, 990019, 40110000, 40140117];
const BUSY_TEXT: [&str; 3] = ["尚未执行完成", "类似任务正在处理", "请求异常需要重试"];
const RATE_LIMITED: i64 = 590075;
const RATE_LIMITED_HTTP: [i64; 2] = [429, 405];
const RATE_LIMITED_TEXT: [&str; 4] = ["访问上限", "操作过于频繁", "操作太频繁", "触发风控"];
const NO_DIR: i64 = 10014;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Debug)]
pub enum Error {
    /// 115 明确说失败了（`state: false`），内容是它的应答
    Api(Value),
    /// HTTP 状态码 4xx / 5xx
    Http(u16, String),
    /// 连不上、超时、断开
    Network(String),
    Other(String),
    /// 普通上传失败。怎么处理既看原因，也看传到了哪一步
    Upload(Stage, Box<Error>),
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

fn has(text: &str, needles: &[&str]) -> bool {
    needles.iter().any(|n| text.contains(n))
}

fn codes(resp: &Value) -> impl Iterator<Item = i64> {
    let keys = ["errno", "errNo", "errcode", "errCode", "code", "msg_code"];
    keys.into_iter().filter_map(|k| resp.dig(k)?.int())
}

/// 115 的应答是不是限流或风控，可能写在 HTTP 200 的正文里。
pub fn rate_limited(resp: &Value) -> bool {
    let http = ["status_code", "status", "code"];
    let mut http = http.iter().filter_map(|k| resp.dig(k)?.int());
    codes(resp).any(|c| c == RATE_LIMITED)
        || has(&resp.to_string(), &RATE_LIMITED_TEXT)
        || http.any(|n| RATE_LIMITED_HTTP.contains(&n))
}

/// 115 返回 `state: false` 时转成错误。
pub fn check(resp: Value) -> Result<Value> {
    let ok = resp.is_object() && resp.dig("state").is_none_or(Dig::truthy);
    if ok { Ok(resp) } else { Err(Error::Api(resp)) }
}

impl Error {
    pub fn upload(stage: Stage, cause: Error) -> Self {
        Error::Upload(stage, Box::new(cause))
    }

    /// 真正的原因，不管外面包没包「普通上传失败」。
    fn cause(&self) -> &Error {
        match self {
            Error::Upload(_, cause) => cause.cause(),
            other => other,
        }
    }

    pub fn stage(&self) -> Option<Stage> {
        match self {
            Error::Upload(stage, _) => Some(*stage),
            _ => None,
        }
    }

    fn has_code(&self, known: &[i64]) -> bool {
        matches!(self.cause(), Error::Api(resp) if codes(resp).any(|c| known.contains(&c)))
    }

    /// 登录失效、cookie 过期、被踢下线。
    pub fn is_auth(&self) -> bool {
        self.has_code(&AUTH)
    }

    /// 115 的硬限流或风控：应暂停所有请求，也不能当成「没命中」。
    pub fn is_rate_limited(&self) -> bool {
        match self.cause() {
            Error::Api(resp) => rate_limited(resp),
            Error::Http(status, _) => RATE_LIMITED_HTTP.contains(&i64::from(*status)),
            other => has(&other.to_string(), &RATE_LIMITED_TEXT),
        }
    }

    /// 115 正忙：过几秒重试，还不行就只推迟这一个文件。
    pub fn is_busy(&self) -> bool {
        !self.is_rate_limited()
            && !self.is_auth()
            && (self.has_code(&BUSY) || has(&self.detail(), &BUSY_TEXT))
    }

    /// 网络不通或 115 的服务器暂时出错。不是文件的问题，过一会儿再试就行。
    pub fn is_unreachable(&self) -> bool {
        matches!(
            self.cause(),
            Error::Network(_) | Error::Http(500 | 502..=504, _)
        )
    }

    /// 与文件本身无关：不能当成「没命中」，也不能算这个文件的重试次数。
    pub fn is_passing(&self) -> bool {
        self.is_auth() || self.is_rate_limited() || self.is_busy() || self.is_unreachable()
    }

    /// 云端目录已经不在了，缓存的目录 id 要作废。
    pub fn is_missing_dir(&self) -> bool {
        self.has_code(&[NO_DIR]) || self.to_string().contains("目录不存在")
    }

    /// 真正的原因，不带「分块上传失败」。
    pub fn detail(&self) -> String {
        self.cause().to_string()
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Api(resp) => write!(f, "115 拒绝了：{resp}"),
            Error::Http(status, reason) => write!(f, "HTTP {status} {reason}"),
            Error::Network(s) => write!(f, "网络不通：{s}"),
            Error::Other(s) => f.write_str(s),
            Error::Upload(_, cause) => write!(f, "分块上传失败：{cause}"),
        }
    }
}

impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Self {
        Error::Other(format!("状态库出错：{e}"))
    }
}
