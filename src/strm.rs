//! 文件进了网盘就在本地生成一个 strm，媒体服务器照着里面的链接播放。
//!
//! 旁边的字幕、nfo、海报一起复制过去；洗版清掉云端旧版时，指向它的 strm 也删掉。
//! 默认关。输出目录要先挂载好，不会自己建：没挂上的话写进容器里，外面看不到。

use std::collections::HashSet;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, SystemTime};

use log::{debug, info, warn};

use crate::cipher::quote;
use crate::cloud::{base_name, normalize_cloud_path, upload_target};
use crate::config::{Config, UploadSettings};
use crate::episode::splitext;
use crate::error::Result;
use crate::http::unquote;
use crate::uploader::Uploader;

const LOG: &str = "upilot.strm";
/// 刚改过的可能还没写完，先放一放
const SETTLE: Duration = Duration::from_secs(10);
/// 有的文件系统只把时间记到秒，差这么一点不算更新过
const MTIME_SLACK: Duration = Duration::from_secs(2);

/// 链接里的 115 路径怎么写。
#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum Encode {
    /// 全部编码，包括 `/`。CloudDrive2 要这种
    #[default]
    All,
    /// 编码，但保留 `/`
    Path,
    /// 原样
    Raw,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct StrmSettings {
    enabled: bool,
    dir: String,
    /// 本地不再重复这一段 115 目录。空 = 完整保留
    root: String,
    url: String,
    prefix: String,
    encode: Encode,
    /// 给这些扩展名生成 strm
    videos: HashSet<String>,
    /// 跟着复制的字幕、图片、nfo。空 = 不复制
    extras: HashSet<String>,
    source: String,
}

/// CloudDrive2 只填 `主机:端口` 也行，后面的固定路径自动补全。
fn link_start(raw: &str, encode: Encode) -> String {
    let mut url = raw.trim().to_string();
    if url.is_empty() {
        return url;
    }
    if encode != Encode::All {
        return url.trim_end_matches('/').into(); // 115 路径自己以 / 开头
    }
    if !url.contains("://") {
        url.insert_str(0, "http://");
    }
    if let Some((scheme, host)) = url.trim_end_matches('/').split_once("://")
        && !host.contains('/')
    {
        return format!("{scheme}://{host}/static/{scheme}/{host}/False/");
    }
    if !url.ends_with(['/', '=']) {
        url.push('/');
    }
    url
}

fn extension(name: &str) -> String {
    splitext(name).1.to_lowercase()
}

/// 内核记的修改时间就在刚才。时钟不准、时间在很远的将来的不算。
pub(crate) fn just_written(mtime: SystemTime) -> bool {
    let now = SystemTime::now();
    let apart = now.duration_since(mtime).unwrap_or_else(|e| e.duration());
    apart < SETTLE
}

fn explain(what: &Path, e: &io::Error) -> String {
    let hint = match e.kind() {
        io::ErrorKind::PermissionDenied => "（没有权限，把这个目录交给 uid 1000）",
        _ => "",
    };
    format!("写不了 {}：{e}{hint}", what.display())
}

/// 先写临时文件再改名，媒体服务器不会读到半截。
fn replace(path: &Path, write: impl FnOnce(&mut File) -> io::Result<()>) -> io::Result<()> {
    let tmp = path.with_file_name(format!(".{:016x}.upilot-tmp", fastrand::u64(..)));
    File::create_new(&tmp)
        .and_then(|mut f| write(&mut f))
        .and_then(|()| fs::rename(&tmp, path))
        .inspect_err(|_| drop(fs::remove_file(&tmp)))
}

impl StrmSettings {
    pub fn new(cfg: &Config) -> Self {
        let encode = match cfg.text("strm.encode").as_str() {
            "path" => Encode::Path,
            "raw" => Encode::Raw,
            _ => Encode::All,
        };
        let root = normalize_cloud_path(&cfg.text("strm.root"));
        let lower = |list: Vec<String>| list.iter().map(|s| s.to_lowercase()).collect();
        let extras: HashSet<String> = lower(cfg.list("strm.extra_suffixes"));
        // 「包含的扩展名」可能留空，也可能加了字幕图片：只有视频才要 strm
        let mut videos: HashSet<String> = lower(Config::default_list("scan.include_suffixes"));
        videos.extend(lower(cfg.list("scan.include_suffixes")));
        videos.retain(|ext| !extras.contains(ext) && ext != ".strm");
        Self {
            enabled: cfg.flag("strm.enabled"),
            dir: cfg.text("strm.dir"),
            root: root.trim_end_matches('/').into(),
            url: link_start(&cfg.text("strm.url"), encode),
            prefix: cfg.text("strm.path_prefix").trim_end_matches('/').into(),
            encode,
            videos,
            extras,
            source: cfg.text("paths.source"),
        }
    }

    /// dry-run 时命中是假的，不能生成。
    pub fn disable(&mut self) {
        self.enabled = false;
    }

    /// 要留意哪些跟着复制的文件。没开就是空的。
    pub fn extras(&self) -> HashSet<String> {
        if self.enabled {
            self.extras.clone()
        } else {
            HashSet::new()
        }
    }

    /// 开着却用不了的原因。
    pub fn problem(&self) -> Option<String> {
        if !self.enabled {
            return None;
        }
        if self.url.is_empty() && (self.encode != Encode::Raw || self.prefix.is_empty()) {
            return Some("还没填链接开头（strm.url），暂时不会生成".into());
        }
        let dir = Path::new(&self.dir);
        if self.dir.is_empty() || !dir.is_dir() {
            return Some(format!(
                "输出目录 {} 不存在，暂时不会生成。请先在 compose 里挂载一个可写的目录",
                self.dir
            ));
        }
        let real = |p: &Path| fs::canonicalize(p).unwrap_or_else(|_| p.into());
        if real(dir).starts_with(real(Path::new(&self.source))) {
            return Some("输出目录不能放在监控目录里面，暂时不会生成".into());
        }
        None
    }

    /// strm 里写的内容。
    pub fn link(&self, cloud_path: &str) -> String {
        let path = format!("{}{cloud_path}", self.prefix);
        let path = match self.encode {
            Encode::All => quote(&path).replace('/', "%2F"),
            Encode::Path => quote(&path),
            Encode::Raw => path,
        };
        format!("{}{path}", self.url)
    }

    /// 115 目录对应的本地目录。
    fn local_dir(&self, cloud_dir: &str) -> PathBuf {
        let dir = normalize_cloud_path(cloud_dir);
        let rest = dir.strip_prefix(&self.root);
        let rest = rest.filter(|r| r.is_empty() || r.starts_with('/'));
        Path::new(&self.dir).join(rest.unwrap_or(&dir).trim_start_matches('/'))
    }

    /// 云端文件对应的 strm。不用生成的返回 None。
    fn target(&self, cloud_path: &str) -> Option<PathBuf> {
        let (dir, name) = cloud_path.rsplit_once('/')?;
        let wanted = self.videos.contains(&extension(name));
        wanted.then(|| {
            self.local_dir(dir)
                .join(format!("{}.strm", splitext(name).0))
        })
    }

    /// 写好 strm，内容没变就不动。
    fn create(&self, cloud_path: &str) -> std::result::Result<(), String> {
        if let Some(why) = self.problem() {
            return Err(why);
        }
        let Some(path) = self.target(cloud_path) else {
            return Ok(());
        };
        let link = self.link(cloud_path);
        if fs::read_to_string(&path).is_ok_and(|old| old == link) {
            return Ok(());
        }
        let dir = path.parent().unwrap_or(Path::new("/"));
        fs::create_dir_all(dir)
            .and_then(|()| replace(&path, |f| io::Write::write_all(f, link.as_bytes())))
            .map_err(|e| explain(&path, &e))
    }

    /// 删掉指向这个云端文件的 strm。已经改指别的文件的不删；别的程序按同样目录生成的也认得。
    fn remove(&self, cloud_path: &str) -> bool {
        let Some(path) = self.target(cloud_path) else {
            return false;
        };
        let Ok(link) = fs::read_to_string(&path) else {
            return false;
        };
        let link = link.trim();
        if !link.ends_with(cloud_path) && !unquote(link).ends_with(cloud_path) {
            return false;
        }
        match fs::remove_file(&path) {
            Ok(()) => info!(target: LOG, "旧版已清，删除它的 strm：{}", path.display()),
            Err(e) => {
                warn!(target: LOG, "旧版的 strm 没删掉：{}：{e}", path.display());
                return false;
            }
        }
        true
    }
}

/// 把一个字幕、nfo 或图片复制到对应的 strm 目录。那边还没有目录（没生成过 strm）就不复制；
/// 已经有的只在源文件更新过时才换，媒体服务器自己改过的 nfo 不会被盖掉。
fn copy_extra(src: &str, cfg: &UploadSettings) -> std::result::Result<bool, String> {
    let dir = cfg.strm.local_dir(&upload_target(src, cfg));
    let dest = dir.join(base_name(src));
    let Ok(md) = fs::metadata(src) else {
        return Ok(false);
    };
    let Ok(mtime) = md.modified() else {
        return Ok(false);
    };
    if !dir.is_dir() || !md.is_file() || just_written(mtime) {
        return Ok(false);
    }
    let have = fs::metadata(&dest).and_then(|d| d.modified());
    if have.is_ok_and(|have| mtime <= have + MTIME_SLACK) {
        return Ok(false);
    }
    let copy = |to: &mut File| {
        io::copy(&mut File::open(src)?, to)?;
        // 有的挂载不支持改时间，那就是现在的时间，不影响判断
        let _ = to.set_modified(mtime);
        Ok(())
    };
    replace(&dest, copy).map_err(|e| explain(&dest, &e))?;
    debug!(target: LOG, "已复制 {}", dest.display());
    Ok(true)
}

/// 复制一批，返回复制了几个。出错只报第一个，多半都是同一个原因。
fn copy_all(
    files: impl IntoIterator<Item = String>,
    cfg: &UploadSettings,
    stop: impl Fn() -> bool,
) -> usize {
    let (mut done, mut failed) = (0, 0);
    for src in files {
        if stop() {
            break;
        }
        match copy_extra(&src, cfg) {
            Ok(copied) => done += usize::from(copied),
            Err(why) => {
                if failed == 0 {
                    warn!(target: LOG, "字幕、海报没复制成：{why}");
                }
                failed += 1;
            }
        }
    }
    if failed > 1 {
        warn!(target: LOG, "共有 {failed} 个字幕、海报没复制成，之后会再试");
    }
    done
}

/// 视频所在目录，到监控目录为止的各级上层目录里，要跟着复制的文件。
fn extras_beside(path: &str, cfg: &UploadSettings) -> Vec<String> {
    let source = Path::new(&cfg.source);
    let wanted = |name: &str| !name.starts_with('.') && cfg.strm.extras.contains(&extension(name));
    Path::new(path)
        .ancestors()
        .skip(1)
        .take_while(|dir| dir.starts_with(source))
        .filter_map(|dir| fs::read_dir(dir).ok())
        .flat_map(|entries| entries.flatten())
        .filter_map(|e| e.path().into_os_string().into_string().ok())
        .filter(|p| wanted(base_name(p)))
        .collect()
}

impl Uploader {
    /// 文件进了网盘，给它生成 strm。没写成的记在库里，之后每轮再试。
    pub(crate) fn make_strm(&self, path: &str, cloud_path: &str) -> Result<()> {
        let cfg = self.cfg();
        if !cfg.strm.enabled || cfg.strm.target(cloud_path).is_none() {
            return Ok(());
        }
        let note = match cfg.strm.create(cloud_path) {
            Ok(()) => {
                info!(target: LOG, "已生成 strm：{cloud_path}");
                copy_all(extras_beside(path, &cfg), &cfg, || false);
                "｜已生成 strm".into()
            }
            Err(why) => {
                warn!(target: LOG, "strm 没生成（不影响上传，之后自动再试）：{cloud_path}：{why}");
                self.store.add_pending_strm(cloud_path)?;
                format!("｜strm 没生成，之后自动再试：{why}")
            }
        };
        Ok(self.store.add_note(path, &note)?)
    }

    /// 补上之前没写成的。
    pub fn retry_strm(&self) -> Result<()> {
        let cfg = self.cfg();
        if !cfg.strm.enabled || cfg.strm.problem().is_some() {
            return Ok(());
        }
        for cloud_path in self.store.pending_strm()? {
            if let Err(why) = cfg.strm.create(&cloud_path) {
                debug!(target: LOG, "strm 还是写不了：{why}");
                break;
            }
            info!(target: LOG, "已补上 strm：{cloud_path}");
            // 它旁边的字幕和海报当时没地方放，重新看一遍
            self.store.rescan.store(true, Ordering::Relaxed);
            self.store.drop_pending_strm(&cloud_path)?;
        }
        Ok(())
    }

    /// 洗版清掉了云端的旧版：删掉它们的 strm，并保证留下的那份有。115 可能给新文件改过名，
    /// 所以按云端的名字来。
    pub(crate) fn follow_cleanup(&self, dir: &str, kept: &str, removed: &[String]) -> Result<()> {
        let cfg = self.cfg();
        let full = |name: &str| format!("{}/{name}", dir.trim_end_matches('/'));
        let mut replaced = false;
        for name in removed.iter().filter(|n| *n != kept) {
            let old = full(name);
            replaced |= self.store.drop_pending_strm(&old)?;
            replaced |= cfg.strm.enabled && cfg.strm.remove(&old);
        }
        if replaced && cfg.strm.enabled {
            let new = full(kept);
            if let Err(why) = cfg.strm.create(&new) {
                warn!(target: LOG, "strm 没生成（之后自动再试）：{new}：{why}");
                self.store.add_pending_strm(&new)?;
            }
        }
        Ok(())
    }

    /// 在后台复制扫描时看到的字幕、图片、nfo。上一批还没完就先留着，下一轮再来。
    pub fn copy_extras(self: &Arc<Self>, files: &mut HashSet<String>) {
        let cfg = self.cfg();
        if !cfg.strm.enabled || cfg.strm.problem().is_some() {
            files.clear();
        }
        if files.is_empty() || self.copying.swap(true, Ordering::Relaxed) {
            return;
        }
        let (up, files) = (self.clone(), std::mem::take(files));
        thread::spawn(move || {
            let done = copy_all(files, &cfg, || up.shared().stopping);
            if done > 0 {
                info!(target: LOG, "已复制 {done} 个字幕、海报或 nfo 到 strm 目录");
            }
            up.copying.store(false, Ordering::Relaxed);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Side {
        home: tempfile::TempDir,
        cfg: UploadSettings,
    }

    fn side(settings: &[(&str, &str)]) -> Side {
        let home = tempfile::tempdir().unwrap();
        let (src, out) = (home.path().join("src"), home.path().join("out"));
        fs::create_dir(&src).unwrap();
        fs::create_dir(&out).unwrap();
        let file = home.path().join("config.yaml");
        fs::write(&file, "").unwrap();
        let mut cfg = Config::load_from(&file).unwrap();
        cfg.set("paths.source", src.to_str().unwrap().into());
        cfg.set("paths.target_root", "/T".into());
        cfg.set("strm.enabled", true.into());
        cfg.set("strm.dir", out.to_str().unwrap().into());
        cfg.set("strm.url", "h:1".into());
        for (key, value) in settings {
            cfg.set(key, (*value).into());
        }
        let cfg = UploadSettings::new(&cfg);
        Side { home, cfg }
    }

    impl Side {
        fn read(&self, name: &str) -> Option<String> {
            fs::read_to_string(self.home.path().join("out").join(name)).ok()
        }

        fn write(&self, name: &str, text: &str, age: u64) -> String {
            let path = self.home.path().join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, text).unwrap();
            let time = SystemTime::now() - Duration::from_secs(age);
            let file = File::options().write(true).open(&path).unwrap();
            file.set_modified(time).unwrap();
            path.to_str().unwrap().into()
        }
    }

    #[test]
    fn links_are_written_the_way_each_player_wants() {
        let link = |settings: &[(&str, &str)]| side(settings).cfg.strm.link("/T/剧 1/a%.mkv");
        let all = "%2F115open%2FT%2F%E5%89%A7%201%2Fa%25.mkv";
        let prefix = ("strm.path_prefix", "/115open/");
        let full = format!("http://h:1/static/http/h:1/False/{all}");
        assert_eq!(link(&[prefix]), full);
        for url in ["http://h:1/", "http://h:1/static/http/h:1/False"] {
            assert_eq!(link(&[prefix, ("strm.url", url)]), full);
        }
        let https = link(&[prefix, ("strm.url", "https://c.example.com")]);
        let start = "https://c.example.com/static/https/c.example.com/False/%2F115open";
        assert!(https.starts_with(start), "{https}");
        let query = link(&[prefix, ("strm.url", "http://h/?p=")]);
        assert_eq!(query, format!("http://h/?p={all}"));
        assert_eq!(
            link(&[("strm.encode", "path"), ("strm.url", "http://h/d/")]),
            "http://h/d/T/%E5%89%A7%201/a%25.mkv"
        );
        assert_eq!(
            link(&[("strm.encode", "raw"), ("strm.url", ""), prefix]),
            "/115open/T/剧 1/a%.mkv"
        );
    }

    #[test]
    fn files_land_in_the_mirrored_directory() {
        let s = side(&[("strm.root", "/T/")]);
        for path in ["/T/剧/a.b.MKV", "/TV/a.mkv", "/T/x.mp4"] {
            s.cfg.strm.create(path).unwrap();
        }
        let link = s.cfg.strm.link("/T/剧/a.b.MKV");
        assert_eq!(s.read("剧/a.b.strm"), Some(link));
        assert!(
            s.read("TV/a.strm").is_some(),
            "只是开头几个字一样的目录不能省掉"
        );
        assert!(s.read("x.strm").is_some());
        for path in ["/T/a.srt", "/T/a.zip", "/T/a.strm", "/T/a"] {
            assert_eq!(s.cfg.strm.target(path), None, "{path}");
        }
        let out = s.home.path().join("out");
        let left: Vec<_> = fs::read_dir(out).unwrap().flatten().collect();
        assert_eq!(left.len(), 3, "不该留下临时文件");
    }

    #[test]
    fn only_a_strm_of_the_removed_file_is_deleted() {
        let s = side(&[]);
        let (old, new) = ("/T/a%41 b.mkv", "/T/a%41 b.mp4");
        s.cfg.strm.create(old).unwrap();
        s.cfg.strm.create(new).unwrap();
        assert!(!s.cfg.strm.remove(old), "已经改指新版了");
        assert_eq!(s.read("T/a%41 b.strm"), Some(s.cfg.strm.link(new)));
        // 别的程序生成的：地址不一样，或者写的是挂载路径
        for text in [
            "http://x/False/%2F9%2FT%2Fa%2541%20b.mkv\n",
            "/mnt/T/a%41 b.mkv",
        ] {
            s.write("out/T/a%41 b.strm", text, 0);
            assert!(!s.cfg.strm.remove("/T/b.mkv"));
            assert!(!s.cfg.strm.remove(new));
            assert!(s.cfg.strm.remove(old), "{text}");
        }
    }

    #[test]
    fn extras_are_copied_once_and_never_over_newer_files() {
        let s = side(&[]);
        let nfo = s.write("src/剧/S01/a.nfo", "一", 1000);
        assert_eq!(
            copy_extra(&nfo, &s.cfg),
            Ok(false),
            "没有 strm 的目录不复制"
        );
        s.cfg.strm.create("/T/剧/S01/a.mkv").unwrap();
        s.write("src/剧/tvshow.nfo", "剧", 1000);
        s.write("src/剧/S01/a.zip", "", 1000);
        s.write("src/剧/S01/.b.nfo", "", 1000);
        s.write("src/剧/S01/刚写.srt", "", 0);
        s.write("src/别的剧/b.nfo", "", 1000);
        let video = s.home.path().join("src/剧/S01/a.mkv");
        let found = || extras_beside(video.to_str().unwrap(), &s.cfg);
        assert_eq!(copy_all(found(), &s.cfg, || false), 2);
        assert_eq!(copy_all(found(), &s.cfg, || false), 0);
        assert_eq!(s.read("T/剧/tvshow.nfo").as_deref(), Some("剧"));
        assert_eq!(s.read("T/剧/S01/刚写.srt"), None);
        // 媒体服务器改过的留着，源文件更新过的才换
        s.write("out/T/剧/S01/a.nfo", "改过", 500);
        assert_eq!(copy_extra(&nfo, &s.cfg), Ok(false));
        s.write("src/剧/S01/a.nfo", "二", 100);
        assert_eq!(copy_extra(&nfo, &s.cfg), Ok(true));
        assert_eq!(s.read("T/剧/S01/a.nfo").as_deref(), Some("二"));
    }

    #[test]
    fn bad_settings_are_explained_and_nothing_is_written() {
        let why = |settings: &[(&str, &str)]| side(settings).cfg.strm.problem().unwrap_or_default();
        assert_eq!(why(&[]), "");
        assert!(why(&[("strm.url", " ")]).contains("链接开头"));
        assert!(why(&[("strm.url", ""), ("strm.encode", "raw")]).contains("链接开头"));
        assert!(why(&[("strm.dir", "/没有这个目录")]).contains("不存在"));
        assert_eq!(why(&[("strm.dir", "/没有"), ("strm.enabled", "false")]), "");
        let mut s = side(&[]);
        let inside = s.home.path().join("src/strm");
        fs::create_dir(&inside).unwrap();
        s.cfg.strm.dir = inside.to_str().unwrap().into();
        assert!(
            s.cfg
                .strm
                .create("/T/a.mkv")
                .unwrap_err()
                .contains("监控目录里面")
        );
        assert_eq!(fs::read_dir(inside).unwrap().count(), 0);
    }
}
