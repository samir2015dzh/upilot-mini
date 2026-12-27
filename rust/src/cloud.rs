//! 云端操作：建目录、秒传、普通上传（分块的部分在 `multipart.rs`）。`P115` 是真实账号，`Simulated` 给 `--dry-run` 用。对应 `app/p115.py`。

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use log::{debug, info, warn};

use crate::cleanup::{Entry, collect_page, page_of};
use crate::client::{Client, PAGE};
use crate::config::UploadSettings;
use crate::error::{Error, Result, check, rate_limited, to_int};
use crate::multipart::part_size;
use crate::store::{Record, Store, now};
use crate::value::Value;

const LOG: &str = "upilot.p115";
/// 一个目录最多读这么多个文件
const MAX_ENTRIES: usize = 50_000;

pub struct Rapid {
    pub hit: bool,
    pub file_id: String,
    /// 没命中的原因
    pub reason: String,
}

pub trait Cloud: Send + Sync {
    /// 目录的 id，不存在就建好。
    fn ensure_dir(&self, dir: &str) -> Result<i64>;
    /// 云端说目录不存在时清掉缓存，下次重新建。
    fn forget_dir(&self, dir: &str);
    /// 只查缓存，不建目录。没传过东西的目录返回 None。
    fn cached_dir(&self, dir: &str) -> Result<Option<i64>>;
    /// 目录里的全部文件和子目录。
    fn list(&self, dir_id: i64) -> Result<Vec<Entry>>;
    fn rapid(&self, path: &str, size: i64, sha1: &str, dir_id: i64) -> Result<Rapid>;
    /// 真的把文件传上去，返回它在云端的标识。只有「秒传优先，超时后普通上传」模式才会走到。
    fn upload(&self, rec: &Record, sha1: &str, dir_id: i64) -> Result<String>;
    /// 把一个文件移进 115 回收站（可以恢复）。115 要求不能并发，由调用方保证。
    fn trash(&self, file_id: &str) -> Result<()>;
}

pub fn base_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// 合并连续的 `/`，去掉 `.` 和 `..`。结果总是绝对路径。
pub fn normalize_cloud_path(p: &str) -> String {
    let p = p.replace('\\', "/");
    let mut out: Vec<&str> = Vec::new();
    for seg in p.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            seg => out.push(seg),
        }
    }
    format!("/{}", out.join("/"))
}

/// 本地文件应该传到云端哪个目录。
///
/// 先按 `paths.map` 逐段匹配（区分大小写，最长的优先），没匹配上就是 `target_root` 加原来的目录结构。
pub fn upload_target(file: &str, cfg: &UploadSettings) -> String {
    let source = normalize_cloud_path(&cfg.source);
    let full = normalize_cloud_path(file);
    // 不在监控目录里的（换过监控目录的老记录）直接放到根下
    let rel = full
        .strip_prefix(source.trim_end_matches('/'))
        .and_then(|r| r.strip_prefix('/'))
        .filter(|r| !r.starts_with(".."))
        .unwrap_or("");
    let dirs: Vec<&str> = rel
        .rsplit_once('/')
        .map_or(Vec::new(), |(dir, _)| dir.split('/').collect());

    let mut best: Option<(usize, &str)> = None;
    for (from, to) in &cfg.map {
        let to = to.trim();
        let from: Vec<&str> = from.trim().split('/').filter(|s| !s.is_empty()).collect();
        if !to.is_empty() && dirs.starts_with(&from) && best.is_none_or(|(n, _)| from.len() > n) {
            best = Some((from.len(), to));
        }
    }
    let (skip, root) = best.unwrap_or((0, &cfg.target_root));
    normalize_cloud_path(&format!("{root}/{}", dirs[skip..].join("/")))
}

/// 从建目录的应答里取出目录 id。新建整条路径时 data 是列表（最后一段是目标目录），
/// 目录已存在时 data 只有一项。
fn dir_id(resp: &Value) -> Option<i64> {
    let data = match resp.dig("data") {
        Some(Value::List(l)) => l.last(),
        other => other,
    };
    [data, Some(resp)]
        .into_iter()
        .flatten()
        .flat_map(|v| ["id", "cid", "file_id"].map(|k| v.dig(k)))
        .flatten()
        .find_map(to_int)
}

/// 从 115 的应答里取这份文件在云端的标识。普通上传完成时只有 `pick_code`，没有 `file_id`。
pub(crate) fn upload_mark(resp: &Value) -> String {
    ["file_id", "id", "pickcode", "pick_code"]
        .iter()
        .flat_map(|k| [resp.dig(k), resp.dig("data").and_then(|d| d.dig(k))])
        .flatten()
        .find(|v| v.truthy() && v.as_str() != Some("0"))
        .map(Value::to_string)
        .unwrap_or_default()
}

pub struct P115 {
    pub(crate) client: Client,
    pub(crate) store: Arc<Store>,
    /// 普通上传的分块大小（字节）和阿里云地址
    pub(crate) part_size: u64,
    pub(crate) oss_endpoint: String,
    min_interval: Duration,
    retries: u32,
    /// 上一次秒传请求的时间，用来保证两次之间至少隔 `min_interval`
    last_init: Mutex<Option<Instant>>,
    /// 目录 id 缓存。建目录时一直锁着，免得同一个目录同时建两次
    dirs: Mutex<HashMap<String, i64>>,
}

/// 没填或不是 http(s) 地址时用默认的。
fn oss_endpoint(raw: &str) -> String {
    const DEFAULT: &str = "https://oss-cn-shenzhen.aliyuncs.com";
    let raw = raw.trim().trim_end_matches('/');
    if raw.starts_with("https://") || raw.starts_with("http://") {
        return raw.into();
    }
    if !raw.is_empty() {
        warn!(target: LOG, "upload.oss_endpoint 不是 http(s) 地址（{raw}），改用默认 {DEFAULT}");
    }
    DEFAULT.into()
}

impl P115 {
    pub fn new(client: Client, store: Arc<Store>, cfg: &UploadSettings) -> Self {
        Self {
            client,
            store,
            part_size: cfg.part_size,
            oss_endpoint: oss_endpoint(&cfg.oss_endpoint),
            min_interval: Duration::from_secs_f64(cfg.min_interval),
            retries: cfg.transient_retries,
            last_init: Mutex::new(None),
            dirs: Mutex::new(HashMap::new()),
        }
    }

    fn throttle(&self) {
        let mut last = self.last_init.lock().unwrap();
        if let Some(t) = *last {
            thread::sleep(self.min_interval.saturating_sub(t.elapsed()));
        }
        *last = Some(Instant::now());
    }

    /// 短暂的错误原地等几秒再试；限流不在此列，连试只会让冷却更长。
    fn with_retry<T>(&self, what: &str, f: impl Fn() -> Result<T>) -> Result<T> {
        let mut attempt = 0;
        loop {
            self.throttle();
            match f() {
                Err(e) if attempt < self.retries && e.is_transient() && !e.is_rate_limited() => {
                    let wait = 2.0 * f64::from(1 << attempt) + fastrand::f64() * 0.5;
                    attempt += 1;
                    warn!(target: LOG, "{what} 瞬态错误（第 {attempt} 次重试，等待 {wait:.1}s）：{e}");
                    thread::sleep(Duration::from_secs_f64(wait));
                }
                r => return r,
            }
        }
    }
}

impl P115 {
    /// 上传初始化，秒传和普通上传共用：应答里说明是命中了还是要真传。
    pub(crate) fn upload_init(
        &self,
        what: &str,
        path: &str,
        size: i64,
        sha1: &str,
        dir_id: i64,
    ) -> Result<Value> {
        let name = base_name(path);
        let resp = self.with_retry(&format!("{what} {name}"), || {
            self.client
                .upload_init(name, size as u64, sha1, dir_id, |r| read_range(path, r))
        })?;
        if rate_limited(&resp) {
            // 限流也可能写在 HTTP 200 的正文里，不能当成没命中
            return Err(Error::Api { errno: 11, resp });
        }
        Ok(resp)
    }
}

fn read_range(path: &str, range: &str) -> std::io::Result<Vec<u8>> {
    let spec = range.trim();
    let spec = spec.strip_prefix("bytes=").unwrap_or(spec);
    let bad = |_| std::io::Error::other("范围格式不对");
    let (start, end) = spec.split_once('-').unwrap_or((spec, ""));
    let start: u64 = if start.is_empty() {
        0
    } else {
        start.parse().map_err(bad)?
    };
    let len = if end.is_empty() {
        u64::MAX
    } else {
        (end.parse::<u64>().map_err(bad)? + 1).saturating_sub(start)
    };
    let mut f = File::open(path)?;
    f.seek(SeekFrom::Start(start))?;
    let mut out = Vec::new();
    f.take(len).read_to_end(&mut out)?;
    Ok(out)
}

impl Cloud for P115 {
    fn ensure_dir(&self, dir: &str) -> Result<i64> {
        let path = normalize_cloud_path(dir);
        if path == "/" {
            return Ok(0);
        }
        let mut dirs = self.dirs.lock().unwrap();
        if let Some(id) = dirs.get(&path) {
            return Ok(*id);
        }
        let id = match self.store.dir_id(&path)? {
            Some(id) => id,
            None => {
                let resp = check(self.client.make_dirs(&path)?)?;
                let id = dir_id(&resp).ok_or_else(|| {
                    let head: String = resp.to_string().chars().take(200).collect();
                    Error::Other(format!("fs_makedirs 无法解析 cid：{path} / {head}"))
                })?;
                self.store.set_dir_id(&path, id)?;
                info!(target: LOG, "目录就绪 {path} (cid={id})");
                id
            }
        };
        dirs.insert(path, id);
        Ok(id)
    }

    fn forget_dir(&self, dir: &str) {
        let path = normalize_cloud_path(dir);
        // 内存和库里两份都要清，只清一份会马上读回旧 id
        self.dirs.lock().unwrap().remove(&path);
        if let Err(e) = self.store.forget_dir_id(&path) {
            warn!(target: LOG, "清不掉目录缓存 {path}：{e}");
        }
    }

    fn cached_dir(&self, dir: &str) -> Result<Option<i64>> {
        let path = normalize_cloud_path(dir);
        if path == "/" {
            return Ok(Some(0));
        }
        Ok(self.store.dir_id(&path)?)
    }

    fn list(&self, dir_id: i64) -> Result<Vec<Entry>> {
        let (mut out, mut seen, mut offset) = (Vec::new(), HashSet::new(), 0);
        let mut last = Vec::new();
        loop {
            let resp = self.client.list_page(dir_id, offset)?;
            let (rows, total) = page_of(&resp)?;
            if rows.is_empty() {
                break;
            }
            if rows == last {
                warn!(target: LOG, "列目录 {dir_id} 时 115 反复返回同一批（第 {offset} 条起），已停止翻页");
                break;
            }
            collect_page(rows, &mut seen, &mut out);
            // 按实际收到的条数往后翻：服务器每页给的可能比要的少，按 PAGE 翻会跳过中间一段
            offset += rows.len();
            if out.len() >= MAX_ENTRIES {
                warn!(target: LOG, "目录 {dir_id} 超过 {MAX_ENTRIES} 项，只读了前面这些（可能漏掉旧版本）");
                break;
            }
            if total.map_or(rows.len() < PAGE, |t| offset as i64 >= t) {
                break;
            }
            last = rows.to_vec();
        }
        Ok(out)
    }

    fn rapid(&self, path: &str, size: i64, sha1: &str, dir_id: i64) -> Result<Rapid> {
        let resp = self.upload_init("秒传初始化", path, size, sha1, dir_id)?;
        let text = |key: &str| match resp.dig(key) {
            Some(v) if v.truthy() => Some(v.to_string()),
            _ => None,
        };
        let status = resp.dig("status").map(Value::to_string).unwrap_or_default();
        Ok(Rapid {
            hit: status == "2",
            file_id: ["data.file_id", "data.id", "data.pickcode", "pickcode"]
                .into_iter()
                .find_map(text)
                .unwrap_or_default(),
            reason: ["message", "error", "msg"]
                .into_iter()
                .find_map(text)
                .unwrap_or_else(|| format!("status={status}")),
        })
    }

    fn upload(&self, rec: &Record, sha1: &str, dir_id: i64) -> Result<String> {
        self.multipart(rec, sha1, dir_id)
    }

    fn trash(&self, file_id: &str) -> Result<()> {
        // 115 把逗号当分隔符，0 是根目录：不是单个文件的 id 绝不能发出去
        if !file_id.bytes().all(|b| b.is_ascii_digit()) || matches!(file_id, "" | "0") {
            return Err(Error::Other(format!("文件 id 不对：{file_id:?}")));
        }
        self.with_retry("移进回收站", || {
            let resp = check(self.client.trash(file_id)?)?;
            match resp.dig("state") {
                Some(v) if v.truthy() => Ok(()),
                _ => Err(Error::Other(format!("115 没有确认：{resp}"))),
            }
        })
    }
}

/// 不联网，假装前两次没命中、第三次命中，用来看扫描、目录映射和重试是否正常。
#[derive(Default)]
pub struct Simulated {
    part_size: u64,
    dirs: Mutex<HashMap<String, i64>>,
    calls: Mutex<HashMap<String, u32>>,
    /// 「传上去」的文件，(目录, 文件)
    files: Mutex<Vec<(i64, Entry)>>,
}

const SIMULATED_MISSES: u32 = 2;

impl Simulated {
    pub fn new(part_size: u64) -> Self {
        Self {
            part_size,
            ..Self::default()
        }
    }

    fn add_file(&self, name: &str, size: i64, dir_id: i64) -> String {
        let mut files = self.files.lock().unwrap();
        let file_id = format!("stub{}", files.len() + 1);
        let entry = Entry {
            name: name.into(),
            fid: Some(file_id.clone()),
            marks: vec![file_id.clone()],
            size: Some(size),
            time: now(),
            ..Default::default()
        };
        files.push((dir_id, entry));
        file_id
    }
}

impl Cloud for Simulated {
    fn ensure_dir(&self, dir: &str) -> Result<i64> {
        let mut dirs = self.dirs.lock().unwrap();
        let next = 701 + dirs.len() as i64;
        let path = normalize_cloud_path(dir);
        Ok(*dirs.entry(path).or_insert_with_key(|path| {
            info!(target: LOG, "[dry-run] fs_makedirs({path}) → cid={next}");
            next
        }))
    }

    fn forget_dir(&self, _: &str) {}

    fn cached_dir(&self, dir: &str) -> Result<Option<i64>> {
        let dirs = self.dirs.lock().unwrap();
        Ok(dirs.get(&normalize_cloud_path(dir)).copied())
    }

    fn list(&self, dir_id: i64) -> Result<Vec<Entry>> {
        let files = self.files.lock().unwrap();
        let here = files.iter().filter(|(d, _)| *d == dir_id);
        Ok(here.map(|(_, e)| e.clone()).collect())
    }

    fn rapid(&self, path: &str, size: i64, _: &str, dir_id: i64) -> Result<Rapid> {
        let mut calls = self.calls.lock().unwrap();
        let n = calls.entry(path.into()).or_default();
        *n += 1;
        let (hit, name) = (*n > SIMULATED_MISSES, base_name(path));
        let mut file_id = String::new();
        if hit {
            file_id = self.add_file(name, size, dir_id);
            info!(target: LOG, "[dry-run] 秒传命中 {name}（pid={dir_id}，仅发过 {n} 次校验请求）");
        } else {
            debug!(target: LOG, "[dry-run] 秒传未命中 {name}（第 {n} 次，未上传任何数据）");
        }
        Ok(Rapid {
            hit,
            file_id,
            reason: "dry-run 模拟未命中".into(),
        })
    }

    fn upload(&self, rec: &Record, _: &str, dir_id: i64) -> Result<String> {
        let (name, size) = (base_name(&rec.path), rec.size as u64);
        let part = part_size(size, self.part_size);
        let (n, mb) = (size.div_ceil(part).max(1), part >> 20);
        info!(target: LOG, "[dry-run] 分块上传 {name}：{n} 块 × {mb}MB → pid={dir_id}");
        Ok(self.add_file(name, rec.size, dir_id))
    }

    fn trash(&self, file_id: &str) -> Result<()> {
        info!(target: LOG, "[dry-run] fs_delete({file_id}) → 移入 115 回收站");
        let mut files = self.files.lock().unwrap();
        files.retain(|(_, e)| e.fid.as_deref() != Some(file_id));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 115 把逗号当分隔符，0 是根目录：这种 id 不能发出去。
    #[test]
    fn only_a_single_file_id_can_be_trashed() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(dir.path().join("s.db").to_str().unwrap()).unwrap());
        let client = Client::new("UID=1_A_1").with_gateway("http://127.0.0.1:1");
        let cloud = P115::new(client, store, &UploadSettings::default());
        for id in ["", "0", "1,2", " 1", "abc"] {
            let e = cloud.trash(id).unwrap_err();
            assert!(!e.is_unreachable(), "{id:?} 发出去了：{e}");
        }
        assert!(cloud.trash("12").unwrap_err().is_unreachable());
    }
}
