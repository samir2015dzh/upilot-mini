//! 算文件的 SHA1：算过的直接用，换了路径的同一份数据也不重读，算的过程中文件变了就作废。

use std::fs::{self, File};
use std::io::Read;
use std::thread;
use std::time::{Duration, Instant};

use log::{info, warn};
use sha1::{Digest, Sha1};

use crate::cipher::hex;
use crate::cloud::base_name;
use crate::error::{Error, Result};
use crate::scanner::{file_stat, still_writing};
use crate::store::{FileStat, Record, Store};

const LOG: &str = "upilot.upload";
const CHUNK: usize = 1024 * 1024;

pub fn stat(path: &str) -> std::io::Result<FileStat> {
    Ok(file_stat(path.into(), &fs::metadata(path)?))
}

/// 磁盘上的还是不是记录里那份（大小和修改时间都一样）。
pub fn same_file(path: &str, rec: &Record) -> bool {
    stat(path).is_ok_and(|f| matches(&f, rec))
}

pub fn matches(f: &FileStat, rec: &Record) -> bool {
    f.size == rec.size && (f.mtime - rec.mtime).abs() <= 1e-6
}

/// 隔一小会儿看两次，大小或修改时间在变就是还在写。
fn growing(path: &str) -> bool {
    let first = stat(path);
    thread::sleep(Duration::from_millis(150));
    match (first, stat(path)) {
        (Ok(a), Ok(b)) => a.size != b.size || a.mtime != b.mtime,
        _ => true,
    }
}

/// 返回 None 表示文件还在写，或算的过程中被换掉了：结果不属于这条记录，不能用。
pub fn sha1_of(rec: &Record, store: &Store) -> Result<Option<String>> {
    let (path, name) = (rec.path.as_str(), base_name(&rec.path));
    if still_writing(path) || growing(path) {
        info!(target: LOG, "文件还在写，暂不算 SHA1：{name}");
        return Ok(None);
    }
    if let Some(ino) = &rec.ino
        && stat(path).is_ok_and(|f| f.ino.as_ref() == Some(ino) && matches(&f, rec))
        && let Some(digest) = store.find_sha1(ino, rec)?
    {
        store.set(path, &[("sha1", &digest), ("progress", &0.0)])?;
        info!(target: LOG, "SHA1 复用（同一文件换了路径/硬链接，不再读盘）：{name} → {digest}");
        return Ok(Some(digest));
    }

    let digest =
        hash_file(rec, store).map_err(|e| Error::Other(format!("读不了文件 {path}：{e}")))?;
    // 算的这段时间里扫描可能已经发现文件变了、重建了记录，磁盘和库都要对得上
    let current = store.get(path)?;
    if still_writing(path)
        || !same_file(path, rec)
        || current.is_some_and(|cur| !same_file(path, &cur))
    {
        warn!(target: LOG, "算 SHA1 期间文件被改动或仍在写，丢弃结果：{name}");
        return Ok(None);
    }
    store.set(path, &[("sha1", &digest), ("progress", &0.0)])?;
    info!(target: LOG, "SHA1 计算完成：{name} → {digest}");
    Ok(Some(digest))
}

fn hash_file(rec: &Record, store: &Store) -> std::io::Result<String> {
    let mut f = File::open(&rec.path)?;
    let mut buf = vec![0; CHUNK];
    let mut hash = Sha1::new();
    let (mut done, mut reported) = (0u64, Instant::now());
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            return Ok(hex(hash.finalize()));
        }
        hash.update(&buf[..n]);
        done += n as u64;
        if reported.elapsed() >= Duration::from_secs(1) {
            reported = Instant::now();
            let pct = (done as f64 / rec.size.max(1) as f64 * 1e4).round() / 100.0;
            // 进度只是给人看的，写不进去不影响结果
            let _ = store.set(&rec.path, &[("progress", &pct)]);
        }
    }
}
