//! 目录扫描：稳定判定、扩展名和目录过滤、去重入队。
//!
//! 第一轮看遍整个目录树，之后只看内核说有动静的目录，和里面还有文件没写完的目录。

use std::collections::HashSet;
use std::fs::{self, Metadata};
use std::os::unix::fs::MetadataExt;
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use log::{Level, debug, info, log, warn};

use crate::cloud::base_name;
use crate::config::ScanSettings;
use crate::episode::splitext;
use crate::store::{FileStat, ScanBatch, Store};
use crate::strm::just_written;
use crate::watch::Watch;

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
/// 隔多久还是看遍一次：硬链接在别处被改写、用 mmap 写文件这些，内核不会通知
const FULL_EVERY: Duration = Duration::from_secs(3600);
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

/// 旁边还有下载器的控制文件，说明没写完，不能算 SHA1。
pub fn still_writing(path: &str) -> bool {
    SIDECAR_SUFFIXES
        .iter()
        .any(|sfx| fs::symlink_metadata(format!("{path}{sfx}")).is_ok())
}

fn join(dir: &str, name: &str) -> String {
    // 监控目录写成 `/media/` 时不能多出一个斜杠，路径是库里的主键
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
        // 换算办法不能改：库里按相等比较，差一位就会重算整个文件的 SHA1
        mtime: md.mtime() as f64 + 1e-9 * md.mtime_nsec() as f64,
        ino: (md.ino() != 0).then(|| format!("{}:{}", md.dev(), md.ino())),
    }
}

#[derive(Default)]
pub struct Scanner {
    cfg: ScanSettings,
    /// None 是没法用，每轮都看遍
    watch: Option<Watch>,
    /// 上次看遍是什么时候，和当时监控目录是哪一个：硬盘重新挂载后路径没变，里面的东西全变了
    full: Option<(Instant, (u64, u64))>,
    /// 里面还有文件没写完的目录，下一轮接着看
    unsettled: HashSet<Rc<str>>,
    told: bool,
    /// 看到的字幕、图片、nfo（`ScanSettings::extra_suffixes`），由调用方取走
    pub extras: HashSet<String>,
}

/// 一轮扫描攒下的东西。
#[derive(Default)]
struct Round {
    batch: ScanBatch,
    touched: usize,
    new: usize,
    stable: usize,
    bad_names: usize,
}

impl Scanner {
    /// 扫一轮，返回新入队或推进了计数的文件数。`full` 是要求看遍整个目录树。
    ///
    /// - 同 path+size+mtime 已在库里：不重建记录
    /// - 新文件：入队，之后每轮计数 +1，达到 `stable_rounds` 才算写完
    /// - 文件被改写（size/mtime 变了）：当作新文件重建，旧的 SHA1 和断点作废
    pub fn scan(
        &mut self,
        store: &Store,
        cfg: &ScanSettings,
        full: bool,
    ) -> rusqlite::Result<usize> {
        let source: Rc<str> = cfg.source.as_str().into();
        let Some(root) = fs::metadata(&*source).ok().filter(Metadata::is_dir) else {
            warn!(target: LOG, "监控目录不存在：{source}");
            self.full = None;
            return Ok(0);
        };
        let id = (root.dev(), root.ino());
        let rescan = store.rescan.swap(false, Ordering::Relaxed);
        let fresh = self
            .full
            .is_some_and(|(at, was)| at.elapsed() < FULL_EVERY && was == id);
        let changed = self.watch.as_ref().and_then(Watch::changed);
        let mut todo = match changed {
            Some(dirs) if fresh && !full && !rescan && self.cfg == *cfg => {
                &dirs | &std::mem::take(&mut self.unsettled)
            }
            _ => {
                self.cfg = cfg.clone();
                self.unsettled.clear();
                // 用不了的话先不再试，过一阵再说
                if self.watch.take().is_some() || !fresh {
                    let watch = Watch::new();
                    self.set_watch(watch);
                    self.full = Some((Instant::now(), id));
                }
                HashSet::from([source])
            }
        };
        let mut round = Round::default();
        // 深度优先，同一层按系统给的顺序
        let mut stack: Vec<Rc<str>> = todo.drain().collect();
        while let Some(dir) = stack.pop() {
            let done = self.look(&dir, store, &mut round, &mut stack);
            if done.is_err() {
                self.full = None; // 没看完，下一轮从头来
            }
            done?;
        }
        store
            .apply_scan(&round.batch)
            .inspect_err(|_| self.full = None)?;

        let Round {
            touched,
            new,
            stable,
            bad_names,
            ..
        } = round;
        if new > LOG_EACH_MAX || stable > LOG_EACH_MAX {
            info!(target: LOG, "本轮扫描：发现新文件 {new} 个、文件已稳定 {stable} 个\
                  （逐条只列前 {LOG_EACH_MAX} 个，其余见 DEBUG 日志）");
        }
        if bad_names > LOG_EACH_MAX {
            warn!(target: LOG, "共有 {bad_names} 个文件或目录的名字不是 UTF-8 编码，已跳过");
        }
        Ok(touched)
    }

    fn set_watch(&mut self, watch: Result<Watch, String>) {
        if let Err(why) = &watch
            && !std::mem::replace(&mut self.told, true)
        {
            info!(target: LOG, "不能只看有改动的目录，改为每轮全部扫一遍：{why}");
        }
        self.watch = watch.ok();
    }

    /// 看一个目录，还没看过的子目录放进 `stack`。
    fn look(
        &mut self,
        dir: &Rc<str>,
        store: &Store,
        round: &mut Round,
        stack: &mut Vec<Rc<str>>,
    ) -> rusqlite::Result<()> {
        if let Some(mut watch) = self.watch.take() {
            let added = fs::metadata(&**dir).map(|md| watch.add(dir, &md));
            match added {
                Ok(Err(why)) => self.set_watch(Err(why)),
                _ => self.watch = Some(watch),
            }
        }
        let entries = match fs::read_dir(&**dir) {
            Ok(e) => e,
            Err(e) => {
                debug!(target: LOG, "读不了目录，跳过：{dir}（{e}）");
                return Ok(());
            }
        };
        let cfg = &self.cfg;
        let (mut subdirs, mut names, mut files) = (Vec::new(), HashSet::new(), Vec::new());
        let mut extras = Vec::new();
        let mut settled = true;
        for entry in entries.flatten() {
            let name = match entry.file_name().into_string() {
                Ok(n) => n,
                Err(raw) => {
                    round.bad_names += 1;
                    if round.bad_names <= LOG_EACH_MAX {
                        warn!(target: LOG, "文件名不是 UTF-8 编码，跳过：{dir}/{}", raw.to_string_lossy());
                    }
                    continue;
                }
            };
            if name.starts_with('.') || name == "@eaDir" {
                continue;
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let path = join(dir, &name);
            if kind.is_dir() {
                if excluded(cfg, &path) {
                    debug!(target: LOG, "按 exclude_dirs 跳过目录：{path}");
                } else if self.watch.as_ref().is_none_or(|w| !w.knows(&path)) {
                    subdirs.push(path.into());
                }
                continue;
            }
            let ext = splitext(&name).1.to_lowercase();
            let wanted = cfg.include_suffixes.is_empty() || cfg.include_suffixes.contains(&ext);
            if wanted && !cfg.ignore_suffixes.contains(&ext) {
                // 软链接指着的东西在别处，那边有改动内核不会告诉我们
                let md = if kind.is_symlink() {
                    settled = false;
                    fs::metadata(&path)
                } else {
                    entry.metadata()
                };
                // 指向目录的软链接不走进去，避免绕圈
                if let Ok(md) = md
                    && md.is_file()
                    && md.size() as f64 >= cfg.min_bytes
                {
                    files.push(file_stat(path, &md));
                }
            }
            if cfg.extra_suffixes.contains(&ext) {
                extras.push(name.clone());
            }
            names.insert(name);
        }
        stack.extend(subdirs.into_iter().rev());

        let writing = |name: &str| {
            let mut sidecars = SIDECAR_SUFFIXES.iter();
            sidecars.any(|sfx| names.contains(&format!("{name}{sfx}")))
        };
        for name in extras {
            let path = join(dir, &name);
            let Ok(mtime) = fs::metadata(&path).and_then(|md| md.modified()) else {
                continue;
            };
            if writing(&name) || just_written(mtime) {
                settled = false; // 下一轮再看
            } else {
                self.extras.insert(path);
            }
        }

        let known = store.lookup(&files)?;
        for (file, rec) in files.into_iter().zip(known) {
            let same = rec.filter(|r| r.size == file.size && r.mtime == file.mtime);
            let Some(rec) = same else {
                settled = false;
                round.new += 1;
                round.touched += 1;
                log!(target: LOG, each_level(round.new), "发现新文件：{} ({:.1} MB)",
                     file.path, file.size as f64 / 1024.0 / 1024.0);
                round.batch.new_files.push(file);
                continue;
            };
            if rec.gone {
                settled = false;
                info!(target: LOG, "文件又出现了，重新排队：{}", file.path);
                round.touched += 1;
                round.batch.back.push(file.path);
                continue;
            }
            let path = file.path.clone();
            if rec.no_ino && file.ino.is_some() {
                round.batch.ino_fill.push(file);
            }
            if rec.done || rec.stable_count >= cfg.stable_rounds {
                continue;
            }
            let name = base_name(&path);
            if writing(name) {
                settled = false;
                debug!(target: LOG, "还在下载（旁边有控制文件），暂不推进稳定计数：{name}");
                continue;
            }
            let count = rec.stable_count + 1;
            if count >= cfg.stable_rounds {
                round.stable += 1;
                log!(target: LOG, each_level(round.stable), "文件已稳定：{name}");
            } else {
                settled = false;
            }
            round.touched += 1;
            round.batch.bumps.push((path, count));
        }
        if !settled {
            self.unsettled.insert(dir.clone());
        }
        if round.batch.len() >= FLUSH_EVERY {
            store.apply_scan(&round.batch)?;
            round.batch = ScanBatch::default();
        }
        Ok(())
    }
}

/// `exclude_dirs` 按相对监控目录的路径逐段匹配。
fn excluded(cfg: &ScanSettings, path: &str) -> bool {
    let rel = path
        .strip_prefix(&cfg.source)
        .unwrap_or(path)
        .trim_start_matches('/');
    let mut dirs = cfg
        .exclude_dirs
        .iter()
        .filter_map(|d| rel.strip_prefix(d.as_str()));
    dirs.any(|rest| rest.is_empty() || rest.starts_with('/'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::path::{Path, PathBuf};

    struct Side {
        store: Store,
        scanner: Scanner,
    }

    impl Side {
        fn new(dir: &Path, name: &str) -> Self {
            let db = dir.join(name);
            Self {
                store: Store::open(db.to_str().unwrap()).unwrap(),
                scanner: Scanner::default(),
            }
        }

        fn rows(&self) -> Vec<String> {
            let db = self.store.db();
            let sql = "SELECT path||'|'||size||'|'||mtime||'|'||stable_count||'|'||status FROM files ORDER BY 1";
            let mut stmt = db.prepare(sql).unwrap();
            let rows = stmt.query_map([], |r| r.get(0)).unwrap();
            rows.map(Result::unwrap).collect()
        }
    }

    fn settings(src: &Path) -> ScanSettings {
        ScanSettings {
            source: src.to_string_lossy().into(),
            stable_rounds: 2,
            exclude_dirs: vec!["d1/跳过".into()],
            ignore_suffixes: HashSet::from([".part".into(), ".aria2".into()]),
            ..Default::default()
        }
    }

    /// 只看有动静的目录，结果必须和每轮全看一遍完全相同。
    #[test]
    fn watching_finds_exactly_what_a_full_scan_finds() {
        let tmp = tempfile::tempdir().unwrap();
        let (src, away) = (tmp.path().join("src"), tmp.path().join("away"));
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&away).unwrap();
        let cfg = settings(&src);
        let (mut watching, mut full) =
            (Side::new(tmp.path(), "a.db"), Side::new(tmp.path(), "b.db"));
        let mut rnd = fastrand::Rng::with_seed(7);
        let mut quiet = 0;
        for step in 0..600 {
            let dir = |rnd: &mut fastrand::Rng| -> PathBuf {
                let depth = rnd.usize(0..4);
                (0..depth).fold(src.clone(), |d, _| {
                    d.join(["d1", "d2", "跳过", ".隐藏"][rnd.usize(0..4)])
                })
            };
            for _ in 0..rnd.usize(0..4) {
                let (a, b) = (dir(&mut rnd), dir(&mut rnd));
                let name =
                    ["甲.mkv", "乙.mkv", "丙.mkv", "丙.mkv.aria2", "丁.part"][rnd.usize(0..5)];
                let file = a.join(name);
                // 随便乱动，不成功就算了
                let _ = match rnd.usize(0..12) {
                    0..=3 => fs::create_dir_all(&a)
                        .and_then(|()| fs::write(&file, vec![1; rnd.usize(1..99)])),
                    4 => fs::remove_file(&file),
                    5 => fs::rename(&file, b.join(name)),
                    6 if a != src => fs::rename(&a, &b),
                    7 if a != src => fs::remove_dir_all(&a),
                    8 if a != src => fs::rename(&a, away.join(step.to_string())),
                    9 => fs::write(away.join(name), vec![2; rnd.usize(1..99)]),
                    10 => symlink(away.join(name), &file),
                    _ => fs::File::options()
                        .append(true)
                        .open(&file)
                        .and_then(|mut f| std::io::Write::write_all(&mut f, b"x")),
                };
            }
            let before = watching.scanner.full;
            watching.scanner.scan(&watching.store, &cfg, false).unwrap();
            quiet += usize::from(before == watching.scanner.full);
            full.scanner.scan(&full.store, &cfg, true).unwrap();
            assert_eq!(watching.rows(), full.rows(), "第 {step} 步");
        }
        assert!(
            watching.scanner.watch.is_some(),
            "临时目录不在本机文件系统上，这个测试没意义"
        );
        assert!(quiet > 200, "几乎每轮都全看了：{quiet}");
    }

    #[test]
    fn a_new_disk_at_the_same_place_is_scanned_again() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        let cfg = settings(&src);
        let mut side = Side::new(tmp.path(), "a.db");
        assert_eq!(side.scanner.scan(&side.store, &cfg, false).unwrap(), 0);
        for name in ["甲.mkv", "乙.mkv", "丙.mkv"] {
            // 目录整个换掉，和硬盘掉线再挂上一样；中间不一定正好扫到「目录不存在」
            let _ = fs::rename(&src, tmp.path().join(name));
            if name == "丙.mkv" {
                side.scanner.scan(&side.store, &cfg, false).unwrap();
            }
            fs::create_dir(&src).unwrap();
            fs::write(src.join(name), "x").unwrap();
            assert_eq!(
                side.scanner.scan(&side.store, &cfg, false).unwrap(),
                1,
                "{name}"
            );
            for _ in 0..3 {
                side.scanner.scan(&side.store, &cfg, false).unwrap(); // 都写完了，不用再看
            }
        }
    }

    #[test]
    fn pipes_are_not_files() {
        let tmp = tempfile::tempdir().unwrap();
        let fifo = tmp.path().join("管道.mkv");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(fifo)
                .status()
                .unwrap()
                .success()
        );
        let mut side = Side::new(tmp.path(), "a.db");
        side.scanner
            .scan(&side.store, &settings(tmp.path()), true)
            .unwrap();
        assert!(!side.rows().iter().any(|r| r.contains("管道")));
    }
}
