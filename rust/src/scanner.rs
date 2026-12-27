//! 目录扫描：稳定判定、扩展名和目录过滤、去重入队。对应 `app/scanner.py` 的 `scan_once`。

use std::collections::HashSet;
use std::fs::{self, Metadata};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use log::{Level, debug, info, log, warn};

use crate::config::ScanSettings;
use crate::episode::splitext;
use crate::store::{FileStat, ScanBatch, Store};

const LOG: &str = "upilot.scan";

/// 下载器放在成品旁边的控制文件后缀。有的下载器会预分配完整大小，
/// 只看 size/mtime 会误判成已经写完。
const SIDECAR_SUFFIXES: [&str; 8] = [
    ".aria2",
    ".!qb",
    ".!qB",
    ".qbnewb",
    ".part",
    ".tmp",
    ".crdownload",
    ".downloading",
];
const TERMINAL: [&str; 2] = ["已上传", "错误"];
/// 每攒够这么多条写一次库，首轮扫大片库时不把几万条都攒在内存里。
const FLUSH_EVERY: usize = 500;
/// 逐条打 INFO 的上限，超出的降为 DEBUG，末尾打一行汇总。
const LOG_EACH_MAX: usize = 20;

fn each_level(n: usize) -> Level {
    if n <= LOG_EACH_MAX {
        Level::Info
    } else {
        Level::Debug
    }
}

fn has_sidecar(name: &str, names: &HashSet<&str>) -> bool {
    SIDECAR_SUFFIXES
        .iter()
        .any(|sfx| names.contains(format!("{name}{sfx}").as_str()))
}

/// 旁边还有下载器的控制文件，说明没写完，不能算 SHA1。
pub fn still_writing(path: &str) -> bool {
    SIDECAR_SUFFIXES
        .iter()
        .any(|sfx| fs::symlink_metadata(format!("{path}{sfx}")).is_ok())
}

fn join(dir: &str, name: &str) -> String {
    // 与 os.path.join 一致：监控目录写成 `/media/` 时不能多出一个斜杠，路径是库里的主键
    if dir.ends_with('/') {
        format!("{dir}{name}")
    } else {
        format!("{dir}/{name}")
    }
}

pub fn file_stat(path: String, md: &Metadata) -> FileStat {
    FileStat {
        path,
        size: md.size() as i64,
        // 必须与 Python 的 st_mtime 逐位相同：库里按相等比较，差一位就会重算整个文件的 SHA1
        mtime: md.mtime() as f64 + 1e-9 * md.mtime_nsec() as f64,
        ino: (md.ino() != 0).then(|| format!("{}:{}", md.dev(), md.ino())),
    }
}

/// 一个目录里的子目录和文件名，顺序同系统返回的顺序。读不了的目录按空目录处理。
struct Listing {
    /// (名字, 是否往里走)：指向目录的软链接不走进去，避免绕圈
    dirs: Vec<(String, bool)>,
    files: Vec<String>,
}

fn list(dir: &str, bad_names: &mut usize) -> Listing {
    let mut out = Listing {
        dirs: Vec::new(),
        files: Vec::new(),
    };
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) => {
            debug!(target: LOG, "读不了目录，跳过：{dir}（{e}）");
            return out;
        }
    };
    for entry in entries.flatten() {
        let name = match entry.file_name().into_string() {
            Ok(n) => n,
            Err(raw) => {
                *bad_names += 1;
                if *bad_names <= LOG_EACH_MAX {
                    warn!(target: LOG, "文件名不是 UTF-8 编码，跳过：{dir}/{}", raw.to_string_lossy());
                }
                continue;
            }
        };
        let kind = entry.file_type();
        let is_link = kind.as_ref().is_ok_and(|t| t.is_symlink());
        let is_dir = if is_link {
            entry.path().is_dir()
        } else {
            kind.is_ok_and(|t| t.is_dir())
        };
        if is_dir {
            out.dirs.push((name, !is_link));
        } else {
            out.files.push(name);
        }
    }
    out
}

/// 扫一遍监控目录，返回本轮新入队或推进了计数的文件数。
///
/// - 同 path+size+mtime 已在库里：不重建记录
/// - 新文件：入队，之后每轮计数 +1，达到 `stable_rounds` 才算写完
/// - 文件被改写（size/mtime 变了）：当作新文件重建，旧的 SHA1 和断点作废
pub fn scan_once(store: &Store, cfg: &ScanSettings) -> rusqlite::Result<usize> {
    if !Path::new(&cfg.source).is_dir() {
        warn!(target: LOG, "监控目录不存在：{}", cfg.source);
        return Ok(0);
    }
    let excluded = |rel: &str| {
        cfg.exclude_dirs.iter().any(|e| {
            rel.strip_prefix(e.as_str())
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        })
    };
    let mut batch = ScanBatch::default();
    let (mut touched, mut n_new, mut n_stable, mut bad_names) = (0, 0, 0, 0);

    // (目录全路径, 相对监控目录的路径)
    let mut stack = vec![(cfg.source.clone(), String::new())];
    while let Some((dir, rel_dir)) = stack.pop() {
        let listing = list(&dir, &mut bad_names);
        for (name, descend) in listing.dirs.iter().rev() {
            if name.starts_with('.') || name == "@eaDir" {
                continue;
            }
            let rel = if rel_dir.is_empty() {
                name.clone()
            } else {
                format!("{rel_dir}/{name}")
            };
            if excluded(&rel) {
                debug!(target: LOG, "按 exclude_dirs 跳过目录：{rel}");
            } else if *descend {
                stack.push((join(&dir, name), rel));
            }
        }

        let mut found: Vec<(&str, FileStat)> = Vec::new();
        for name in &listing.files {
            if name.starts_with('.') {
                continue;
            }
            let ext = splitext(name).1.to_lowercase();
            if cfg.ignore_suffixes.contains(&ext)
                || (!cfg.include_suffixes.is_empty() && !cfg.include_suffixes.contains(&ext))
            {
                continue;
            }
            let full = join(&dir, name);
            let Ok(md) = fs::metadata(&full) else {
                continue;
            };
            if (md.size() as f64) < cfg.min_bytes {
                continue;
            }
            found.push((name, file_stat(full, &md)));
        }
        if found.is_empty() {
            continue;
        }

        // 用整个目录的文件名判断控制文件，不再逐个去探
        let names: HashSet<&str> = listing.files.iter().map(String::as_str).collect();
        let paths: Vec<&str> = found.iter().map(|(_, f)| f.path.as_str()).collect();
        let known = store.scan_lookup(&paths)?;
        for (name, file) in found {
            let rec = known
                .get(&file.path)
                .filter(|r| r.size == file.size && r.mtime == file.mtime);
            let Some(rec) = rec else {
                n_new += 1;
                touched += 1;
                log!(target: LOG, each_level(n_new), "发现新文件：{} ({:.1} MB)",
                     file.path, file.size as f64 / 1024.0 / 1024.0);
                batch.new_files.push(file);
                continue;
            };
            let path = file.path.clone();
            if !rec.has_ino && file.ino.is_some() {
                batch.ino_fill.push(file);
            }
            if TERMINAL.contains(&rec.status.as_str()) {
                continue;
            }
            if has_sidecar(name, &names) {
                debug!(target: LOG, "还在下载（旁边有控制文件），暂不推进稳定计数：{name}");
                continue;
            }
            if rec.stable_count < cfg.stable_rounds {
                let count = rec.stable_count + 1;
                if count >= cfg.stable_rounds {
                    n_stable += 1;
                    log!(target: LOG, each_level(n_stable), "文件已稳定：{name}");
                }
                batch.bumps.push((path, count));
                touched += 1;
            }
        }
        if batch.len() >= FLUSH_EVERY {
            store.apply_scan(&batch)?;
            batch = ScanBatch::default();
        }
    }
    store.apply_scan(&batch)?;

    if n_new > LOG_EACH_MAX || n_stable > LOG_EACH_MAX {
        info!(target: LOG, "本轮扫描：发现新文件 {n_new} 个、文件已稳定 {n_stable} 个\
              （逐条只列前 {LOG_EACH_MAX} 个，其余见 DEBUG 日志）");
    }
    if bad_names > LOG_EACH_MAX {
        warn!(target: LOG, "共有 {bad_names} 个文件或目录的名字不是 UTF-8 编码，已跳过");
    }
    Ok(touched)
}
