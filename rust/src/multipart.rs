//! 普通上传：切成分块传，断了从断点接着传。对应 `app/p115.py` 的 `multipart`。

use std::fs::File;
use std::io::{Seek, SeekFrom};
use std::thread;
use std::time::{Duration, Instant};

use log::{info, warn};

use crate::cloud::{P115, base_name, upload_mark};
use crate::error::{Error, Result, Stage};
use crate::oss::{Part, Upload, object_url};
use crate::store::{Record, Store};
use crate::value::Value;

const LOG: &str = "upilot.p115";
const MIB: u64 = 1024 * 1024;
/// 阿里云一个文件最多分这么多块
const MAX_PARTS: u64 = 10_000;
/// 一块传失败时原地重试的次数，和第一次等多久（之后翻倍）
const PART_RETRIES: u32 = 3;
const PART_RETRY_DELAY: Duration = Duration::from_secs(2);

/// 分块大小：平时用设置的，文件大到会超过块数上限时按整 MiB 放大。
pub fn part_size(file_size: u64, base: u64) -> u64 {
    let need = file_size.div_ceil(MAX_PARTS).div_ceil(MIB) * MIB;
    need.max(base).max(MIB)
}

/// 云端已有的分块里能直接沿用的那一段：从第 1 块起连续，每块都是整块（文件末尾那块除外）。
/// 后面的按原编号重传，会盖掉旧的。
pub fn usable(mut parts: Vec<Part>, part_size: u64, file_size: u64) -> Vec<Part> {
    parts.sort_by_key(|p| p.number);
    let mut offset = 0;
    let ok = parts.iter().enumerate().take_while(|(i, p)| {
        let good = p.number == *i as u64 + 1
            && offset < file_size
            && p.size == part_size.min(file_size - offset);
        offset = offset.saturating_add(p.size);
        good
    });
    let n = ok.count();
    parts.truncate(n);
    parts
}

/// 把进度写进状态库，每秒最多一次。
struct Progress<'a> {
    store: &'a Store,
    path: &'a str,
    total: u64,
    sent: u64,
    written: Option<Instant>,
}

impl Progress<'_> {
    fn add(&mut self, bytes: u64) {
        self.sent += bytes;
        if self
            .written
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(1))
        {
            self.write();
        }
    }

    /// 回到某个位置（开始续传，或者一块传坏了要重来）。
    fn reset(&mut self, sent: u64) {
        self.sent = sent;
        self.write();
    }

    fn write(&mut self) {
        self.written = Some(Instant::now());
        let pct = self.sent as f64 / self.total.max(1) as f64 * 100.0;
        let pct = (pct.min(99.9) * 100.0).round() / 100.0;
        // 进度只是给人看的，写不进去不影响上传
        let _ = self.store.set(self.path, &[("progress", &pct)]);
    }
}

enum Start {
    /// 初始化时发现云端已经有了，不用传
    Hit(String),
    Go(Upload, Vec<Part>, u64),
}

impl P115 {
    /// 上传整个文件，返回它在云端的标识。断点在 `rec` 里，新的断点写进状态库。
    pub(crate) fn multipart(&self, rec: &Record, sha1: &str, dir_id: i64) -> Result<String> {
        let before = |e| Error::upload(Stage::Before, e);
        let start = match self.resume(rec).map_err(before)? {
            Some(start) => start,
            None => self.begin(rec, sha1, dir_id).map_err(before)?,
        };
        let (up, parts, size) = match start {
            Start::Hit(mark) => return Ok(mark),
            Start::Go(up, parts, size) => (up, parts, size),
        };
        let parts = self.send_parts(rec, &up, parts, size)?;
        // 从这里起再失败，多半要整个重传，不能无限重试下去
        let done = self.client.oss_finish(&up, &parts);
        Ok(upload_mark(
            &done.map_err(|e| Error::upload(Stage::Stuck, e))?,
        ))
    }

    /// 从库里的断点接着传。没有断点，或者断点已经失效时返回 None。
    fn resume(&self, rec: &Record) -> Result<Option<Start>> {
        let Some(point) = &rec.breakpoint else {
            return Ok(None);
        };
        let name = base_name(&rec.path);
        let callback = serde_json::from_str::<serde_json::Value>(&point.callback);
        let up = Upload {
            url: point.url.clone(),
            id: point.upload_id.clone(),
            callback: callback.map(Value::from).unwrap_or(Value::Null),
        };
        let listed = match up.callback.as_map() {
            Some(_) => self.client.oss_parts(&up),
            None => Err(Error::Other("存着的回调信息看不懂".into())),
        };
        let parts = match listed {
            Ok(parts) => parts,
            // 暂时读不到不等于断点失效，等会儿再来，已经传完的不能白传
            Err(e)
                if e.is_auth() || e.is_rate_limited() || e.is_soft_busy() || e.is_unreachable() =>
            {
                return Err(e);
            }
            Err(e) => {
                warn!(target: LOG, "断点失效（{name}），从头开始：{e}");
                return Ok(None);
            }
        };
        let total = parts.len();
        info!(target: LOG, "断点续传：{name} 已有 {total} 个分块");
        let file_size = rec.size as u64;
        // 必须按建断点时的大小切：设置里的可能改过，切法不同就对不上已传的部分
        let size = match point.part_size {
            n if n > 0 => n as u64,
            _ => part_size(file_size, self.part_size),
        };
        let parts = usable(parts, size, file_size);
        if parts.len() != total {
            warn!(target: LOG, "断点续传：{name} 云端 {total} 个分块里只有前 {} 个连续可用，其余重传", parts.len());
        }
        Ok(Some(Start::Go(up, parts, size)))
    }

    fn begin(&self, rec: &Record, sha1: &str, dir_id: i64) -> Result<Start> {
        let name = base_name(&rec.path);
        let resp = self.upload_init("上传初始化", &rec.path, rec.size, sha1, dir_id)?;
        if resp.dig("status") == Some(&Value::Int(2)) {
            info!(target: LOG, "上传初始化时已秒传命中：{name}");
            return Ok(Start::Hit(upload_mark(&resp)));
        }
        let data = resp.dig("data").filter(|d| d.truthy()).unwrap_or(&resp);
        let text = |k| match data.dig(k) {
            Some(Value::Str(s)) if !s.is_empty() => Some(s.as_str()),
            _ => None,
        };
        let (Some(object), Some(bucket), Some(_), Some(_)) = (
            text("object"),
            text("bucket"),
            text("callback.callback"),
            text("callback.callback_var"),
        ) else {
            let why = ["message", "error", "msg", "statusmsg"]
                .iter()
                .find_map(|k| resp.dig(k).filter(|v| v.truthy()))
                .map_or_else(
                    || format!("status={}", resp.dig("status").unwrap_or(&Value::Null)),
                    Value::to_string,
                );
            return Err(Error::Other(format!("115 没有给出上传地址：{why}")));
        };
        let callback = data.dig("callback").unwrap_or(&Value::Null).clone();
        let url = object_url(object, bucket, &self.oss_endpoint);
        let id = self.client.oss_begin(&url)?;
        let size = part_size(rec.size as u64, self.part_size);
        self.store.set(
            &rec.path,
            &[
                ("upload_id", &id),
                ("upload_oss_url", &url),
                ("upload_callback", &callback.to_json().to_string()),
                ("upload_partsize", &(size as i64)),
            ],
        )?;
        Ok(Start::Go(Upload { url, id, callback }, Vec::new(), size))
    }

    fn send_parts(
        &self,
        rec: &Record,
        up: &Upload,
        mut done: Vec<Part>,
        size: u64,
    ) -> Result<Vec<Part>> {
        let total = rec.size as u64;
        let already = done.len();
        let mut file = File::open(&rec.path).map_err(|e| {
            let e = Error::Other(format!("读不了文件 {}：{e}", rec.path));
            Error::upload(Stage::Before, e)
        })?;
        let mut progress = Progress {
            store: &self.store,
            path: &rec.path,
            total,
            sent: 0,
            written: None,
        };
        progress.reset((already as u64 * size).min(total));
        let mut failures = 0;
        while (done.len() as u64) < total.div_ceil(size) {
            let (n, offset) = (done.len() as u64 + 1, done.len() as u64 * size);
            let len = size.min(total - offset);
            let sent = file
                .seek(SeekFrom::Start(offset))
                .map_err(|e| Error::Other(format!("读不了文件 {}：{e}", rec.path)))
                .and_then(|_| {
                    let mut on_read = |bytes| progress.add(bytes);
                    self.client.oss_put(up, n, &mut file, len, &mut on_read)
                });
            match sent {
                Ok(part) => {
                    done.push(part);
                    failures = 0;
                }
                Err(e) if failures < PART_RETRIES && e.is_unreachable() => {
                    let wait = PART_RETRY_DELAY * 2u32.pow(failures);
                    failures += 1;
                    warn!(target: LOG, "分块 {n} 上传失败（第 {failures}/{PART_RETRIES} 次原地重试，\
                          {} 秒后，已完成 {} 块）：{e}", wait.as_secs(), done.len());
                    progress.reset(offset);
                    thread::sleep(wait);
                }
                Err(e) => {
                    let moved = done.len() > already;
                    let stage = if moved { Stage::Moving } else { Stage::Stuck };
                    return Err(Error::upload(stage, e));
                }
            }
        }
        progress.reset(total);
        Ok(done)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn part_size_stays_under_the_limit() {
        assert_eq!(part_size(5, 0), MIB);
        assert_eq!(part_size(50 << 30, 10 * MIB), 10 * MIB);
        let huge = 115 << 30;
        let size = part_size(huge, 10 * MIB);
        assert_eq!(size % MIB, 0);
        assert!(huge.div_ceil(size) <= MAX_PARTS && size == 12 * MIB);
    }

    #[test]
    fn only_a_contiguous_full_prefix_is_reused() {
        let part = |number, size| Part {
            number,
            size,
            etag: String::new(),
        };
        let count = |parts: &[(u64, u64)]| {
            let parts = parts.iter().map(|(n, s)| part(*n, *s)).collect();
            usable(parts, 10, 25).len()
        };
        assert_eq!(count(&[(2, 10), (1, 10), (3, 5)]), 3);
        assert_eq!(count(&[(1, 10), (3, 5)]), 1, "中间缺一块");
        assert_eq!(count(&[(1, 10), (2, 8)]), 1, "不是整块");
        assert_eq!(count(&[(1, 10), (2, 10), (3, 10)]), 2, "超出文件末尾");
        assert_eq!(count(&[(1, 7)]), 0);
        assert_eq!(count(&[(1, 10), (2, 10), (3, 5), (4, 5)]), 3);
    }
}
