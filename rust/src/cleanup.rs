//! 洗版：云端同一集有好几份时，判断哪份最新、哪些是旧版。对应 `app/p115.py` 的
//! `cleanup_episode_newest` 和 `app/uploader.py` 的同集巡检。
//!
//! **目前只演练**：把本该清掉的旧版记到日志和状态库里，程序里没有任何删除云端文件的代码。

use std::collections::{HashMap, HashSet};
use std::hash::Hash;
use std::sync::Arc;
use std::thread;

use chrono::{Local, NaiveDateTime};
use log::{debug, info, warn};

use crate::cloud::{Cloud, base_name};
use crate::episode::{
    TitleMatch, episode_key, group_same_episode, parse_episode, titles_compatible, version_score,
};
use crate::error::{Error, Result, to_int};
use crate::store::{Store, Uploaded, now};
use crate::uploader::Uploader;
use crate::value::Value;

const LOG: &str = "upilot.cleanup";
/// 隔多久做一次全量巡检，其余只看上次之后有新上传的目录
const FULL_EVERY: f64 = 86400.0;
/// 增量巡检往回多看一点，免得漏掉正好在交界处的
const SINCE_SLACK: f64 = 60.0;
/// 全量巡检从入口目录往下看几层
const DEPTH: usize = 3;

/// 云端目录里的一项。
#[derive(Clone, Debug, Default)]
pub struct Entry {
    pub name: String,
    /// 文件自己的 id；文件夹没有
    pub fid: Option<String>,
    /// 文件夹自己的 id
    pub dir_id: Option<i64>,
    /// 可以用来认出「是不是刚传的那个」的标识：pickcode、fid、file_id
    pub marks: Vec<String>,
    pub size: Option<i64>,
    /// 115 记录的时间，没有就是 0
    pub time: f64,
}

impl Entry {
    pub fn new(row: &Value) -> Self {
        let text = |k: &str| row.dig(k).filter(|v| v.truthy()).map(Value::to_string);
        let fid = row.dig("fid").map(Value::to_string);
        let fid = fid.filter(|s| !s.is_empty() && row.dig("fid") != Some(&Value::Null));
        Self {
            name: text("n").or_else(|| text("name")).unwrap_or_default(),
            dir_id: match &fid {
                Some(_) => None,
                None => row.dig("cid").and_then(to_int).filter(|id| *id != 0),
            },
            fid,
            marks: ["pc", "fid", "file_id"]
                .into_iter()
                .filter_map(text)
                .collect(),
            size: match ["s", "size"]
                .iter()
                .find_map(|k| row.dig(k).filter(|v| v.truthy()))
            {
                Some(v) => to_int(v),
                None => Some(0),
            },
            time: cloud_time(row),
        }
    }
}

/// 条目的时间，秒。优先用精确到秒的 `te`；`t` 是只到分钟的本地时间，用来兜底。
fn cloud_time(row: &Value) -> f64 {
    const KEYS: [&str; 12] = [
        "te",
        "tp",
        "tu",
        "pt",
        "uppt",
        "user_ptime",
        "ptime",
        "user_utime",
        "utime",
        "mtime",
        "up_time",
        "t",
    ];
    KEYS.iter()
        .filter_map(|k| {
            let v = row.dig(k)?;
            v.to_f64().or_else(|| parse_time(v.as_str()?.trim()))
        })
        .find(|t| *t > 0.0)
        .unwrap_or(0.0)
}

fn parse_time(s: &str) -> Option<f64> {
    let format = match s.matches(':').count() {
        2 => "%Y-%m-%d %H:%M:%S",
        _ => "%Y-%m-%d %H:%M",
    };
    let t = NaiveDateTime::parse_from_str(s, format).ok()?;
    Some(t.and_local_timezone(Local).earliest()?.timestamp() as f64)
}

/// 云端条目 → 本地文件的 (修改时间, 入库时间)。同一个标识对应多个不同时间就当作不知道。
#[derive(Default)]
pub struct LocalTimes {
    by_mark: HashMap<String, Option<(f64, f64)>>,
    by_name: HashMap<(String, i64), Option<(f64, f64)>>,
}

impl LocalTimes {
    pub fn new(records: &[Uploaded]) -> Self {
        fn put<K: Hash + Eq>(m: &mut HashMap<K, Option<(f64, f64)>>, k: K, t: (f64, f64)) {
            m.entry(k)
                .and_modify(|old| *old = old.filter(|o| *o == t))
                .or_insert(Some(t));
        }
        let mut out = Self::default();
        for r in records {
            let t = (r.mtime, r.created_at);
            let mark = r.file_id.trim();
            if !matches!(mark, "" | "0" | "None") {
                put(&mut out.by_mark, mark.to_string(), t);
            }
            put(
                &mut out.by_name,
                (base_name(&r.path).to_string(), r.size),
                t,
            );
        }
        out
    }

    fn get(&self, e: &Entry) -> Option<(f64, f64)> {
        match e.marks.iter().find_map(|m| self.by_mark.get(m)) {
            Some(t) => *t,
            None => *self.by_name.get(&(e.name.clone(), e.size?))?,
        }
    }
}

/// 读一次库就够了，而且只在真的有同集多份时才读。
fn local_times(store: &Store) -> LocalTimes {
    match store.uploaded() {
        Ok(r) => LocalTimes::new(&r),
        Err(e) => {
            warn!(target: LOG, "读取本地记录失败（洗版改用云端时间判新旧）：{e}");
            LocalTimes::default()
        }
    }
}

const BY_LOCAL: &str = "本地下载时间";
const BY_CLOUD: &str = "云端上传时间";
const BY_MARK: &str = "版本标记（PROPER/REPACK/v2）";

/// 同一集各份的新旧，数越大越新。
type Rank = [f64; 3];

/// 最大的那个，并列就返回 None。
fn unique_top(ranks: &[Rank]) -> Option<Rank> {
    let top = *ranks
        .iter()
        .max_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal))?;
    (ranks.iter().filter(|r| **r == top).count() == 1).then_some(top)
}

/// 同一集的多份谁最新。返回 (各份的新旧, 最新的, 依据)；分不清就返回说明，这一集不动。
///
/// 「最新」指最后下载的那份，所以优先看本地文件的时间：云端时间会骗人，老版本重新排队后
/// 反而是后传上去的。只要有一份对不上本地记录，就全部改用云端时间。
fn rank(
    group: &[&Entry],
    local: &LocalTimes,
) -> std::result::Result<(Vec<Rank>, Rank, &'static str), String> {
    let version = |e: &Entry| f64::from(version_score(&e.name));
    let times: Option<Vec<_>> = group.iter().map(|e| local.get(e)).collect();
    if let Some(times) = times {
        let ranks: Vec<Rank> = times
            .iter()
            .zip(group)
            .map(|((mtime, created), e)| [*mtime, version(e), *created])
            .collect();
        if let Some(top) = unique_top(&ranks) {
            let same_time = ranks.iter().filter(|r| r[0] == top[0]).count();
            let same_mark = ranks.iter().filter(|r| r[..2] == top[..2]).count();
            let by_mark = same_time > 1 && same_mark == 1 && top[1] > 0.0;
            return Ok((ranks, top, if by_mark { BY_MARK } else { BY_LOCAL }));
        }
    }
    let n = group.len();
    let newest = group.iter().map(|e| e.time).fold(0.0, f64::max);
    if newest <= 0.0 {
        return Err(format!(
            "云端同集 {n} 条，但条目没有可用时间字段，分不清哪条是后传的，本次不动手"
        ));
    }
    let ranks: Vec<Rank> = group.iter().map(|e| [e.time, version(e), 0.0]).collect();
    let ties = group.iter().filter(|e| e.time == newest).count();
    let top = unique_top(&ranks).ok_or_else(|| {
        format!("云端同集 {n} 条，最新那条的时间不唯一（{ties} 条并列），本次不动手")
    })?;
    Ok((ranks, top, if ties == 1 { BY_CLOUD } else { BY_MARK }))
}

/// 一次洗版：留哪份，清哪些。
#[derive(Debug, PartialEq)]
pub struct Plan {
    pub kept: String,
    pub removed: Vec<String>,
    pub basis: &'static str,
}

/// 同一集的多份里该清掉哪些。`uploaded` 是刚传上去那份的标识（巡检时为空）。
/// Err 是不动手的原因。
fn plan(
    group: &[&Entry],
    uploaded: &str,
    max_delete: i64,
    local: &LocalTimes,
) -> std::result::Result<Plan, String> {
    let (ranks, top, basis) = rank(group, local)?;
    let mine = |e: &Entry| !uploaded.is_empty() && e.marks.iter().any(|m| m == uploaded);
    if basis != BY_LOCAL {
        // 只有云端时间可看，而刚传的不是最新：同集另有更新的版本，等它自己来处理
        let mut own = ranks.iter().zip(group).filter(|(_, e)| mine(e)).peekable();
        if own.peek().is_some() && own.all(|(r, _)| *r != top) {
            return Err(
                "本次上传那条不是最新的（同集另有更新的版本），交给它处理，本次不动手".into(),
            );
        }
    }
    let mut kept = String::new();
    let mut removed = Vec::new();
    for (r, e) in ranks.iter().zip(group) {
        if *r == top {
            kept = e.name.clone();
        } else {
            removed.push(e.name.clone());
        }
    }
    if max_delete > 0 && removed.len() as i64 > max_delete {
        return Err(format!(
            "同集旧版本 {} 个，超过上限 {max_delete}，本次不动手",
            removed.len()
        ));
    }
    Ok(Plan {
        kept,
        removed,
        basis,
    })
}

/// 刚传完 `name` 之后，它所在目录里该清掉哪些。Ok(None) 是没有旧版本。
pub fn after_upload(
    files: &[Entry],
    name: &str,
    uploaded: &str,
    max_delete: i64,
    mode: TitleMatch,
    local: impl FnOnce() -> LocalTimes,
) -> std::result::Result<Option<Plan>, String> {
    let Some(ep) = parse_episode(name) else {
        return Err(UNKNOWN_EPISODE.into());
    };
    let key = ep.key();
    let same = files
        .iter()
        .filter_map(|f| Some((f, parse_episode(&f.name).filter(|e| e.key() == key)?)));
    let (group, others): (Vec<_>, Vec<_>) =
        same.partition(|(_, e)| titles_compatible(&ep, e, mode));
    if group.is_empty()
        && let Some((other, _)) = others.first()
    {
        return Err(format!(
            "云端有同集（{key}）但剧名与本次上传的不兼容（{}），按不同剧处理、本次不动手；\
             确认是同一部剧的话把 upload.cleanup_title_match 设为 ignore",
            other.name
        ));
    }
    if group.len() < 2 {
        return Ok(None);
    }
    let group: Vec<_> = group.into_iter().map(|(f, _)| f).collect();
    plan(&group, uploaded.trim(), max_delete, &local()).map(Some)
}

const UNKNOWN_EPISODE: &str = "认不出季集（文件名里没有 SxxExx / 第N集 等），跳过";

/// 一个目录里所有「同一集有好几份」的情况。每组返回 (季集, 份数, 结果)。
pub fn duplicates(
    entries: &[Entry],
    max_delete: i64,
    mode: TitleMatch,
    local: impl FnOnce() -> LocalTimes,
) -> Vec<(String, usize, std::result::Result<Plan, String>)> {
    let files: Vec<&Entry> = entries.iter().filter(|e| e.fid.is_some()).collect();
    let names: Vec<&str> = files.iter().map(|e| e.name.as_str()).collect();
    let groups = group_same_episode(&names, mode);
    if groups.is_empty() {
        return Vec::new();
    }
    let local = local();
    groups
        .iter()
        .map(|g| {
            let group: Vec<&Entry> = g.iter().map(|i| files[*i]).collect();
            let key = episode_key(&group[0].name).unwrap_or_default();
            (key, g.len(), plan(&group, "", max_delete, &local))
        })
        .collect()
}

/// 巡检的进度。
#[derive(Default)]
pub struct SweepState {
    running: bool,
    /// 上次跑完的那轮是什么时候开始的
    since: Option<f64>,
    last_full: Option<f64>,
}

impl Uploader {
    /// 秒传命中后看看有没有该清掉的旧版。出错不影响上传结果。
    pub(crate) fn clean_after_upload(
        &self,
        path: &str,
        dir: &str,
        dir_id: i64,
        file_id: &str,
        cloud: &dyn Cloud,
    ) -> Result<()> {
        let cfg = self.cfg();
        if !cfg.cleanup {
            return Ok(());
        }
        let name = base_name(path);
        let outcome = if parse_episode(name).is_none() {
            Err(UNKNOWN_EPISODE.into())
        } else {
            let entries = match cloud.list(dir_id) {
                Ok(l) => l,
                Err(e) => {
                    warn!(target: LOG, "洗版：列不出云端目录 {dir}（不影响上传）：{e}");
                    return Ok(());
                }
            };
            let files: Vec<_> = entries.into_iter().filter(|e| e.fid.is_some()).collect();
            let (max, mode) = (cfg.cleanup_max, cfg.title_match);
            after_upload(&files, name, file_id, max, mode, || {
                local_times(&self.store)
            })
        };
        let tail = match outcome {
            Ok(None) => return Ok(()),
            Ok(Some(plan)) => {
                self.record(dir, &plan)?;
                format!("｜洗版（仅记录）本该清：{}", plan.removed.join("、"))
            }
            Err(note) => {
                info!(target: LOG, "洗版：{name} —— {note}");
                format!("｜洗版清理：{note}")
            }
        };
        let old = self.store.get(path)?.map(|r| r.message).unwrap_or_default();
        self.store.set(path, &[("message", &(old + &tail))])?;
        Ok(())
    }

    fn record(&self, dir: &str, plan: &Plan) -> Result<()> {
        info!(target: LOG, "洗版【仅记录，未删除】：{} 是最新（{}），本该移入回收站：{}",
              plan.kept, plan.basis, plan.removed.join("、"));
        Ok(self
            .store
            .add_replacement(dir, &plan.kept, &plan.removed, plan.basis, true)?)
    }

    /// 在后台核对云端有没有同集多份。上一次还没跑完就跳过，返回 false。
    pub fn spawn_sweep(self: &Arc<Self>, full: bool) -> bool {
        if !self.cfg().cleanup {
            return false;
        }
        let started = now();
        let (cloud, since) = {
            let mut s = self.shared();
            let Some(cloud) = s.cloud.clone() else {
                return false;
            };
            let s = &mut s.sweep;
            if s.running {
                return false;
            }
            s.running = true;
            let full = full || s.last_full.is_none_or(|t| started - t >= FULL_EVERY);
            (cloud, s.since.filter(|_| !full).map(|t| t - SINCE_SLACK))
        };
        let up = self.clone();
        thread::spawn(move || {
            let result = up.sweep(&*cloud, since);
            let mut s = up.shared();
            s.sweep.running = false;
            match result {
                Ok(dirs) => {
                    debug!(target: LOG, "同集巡检：扫了 {dirs} 个云端目录");
                    s.sweep.since = Some(started);
                    if since.is_none() {
                        s.sweep.last_full = Some(started);
                    }
                }
                // 没跑完就不推进，下次重新看这一段
                Err(e) => warn!(target: LOG, "同集巡检中断（不影响上传）：{e}"),
            }
        });
        true
    }

    /// `since` 是 None 时全量：所有用过的云端目录加目标根目录，各往下 3 层；
    /// 否则只看这之后有新上传的目录。返回扫了多少个目录。
    pub fn sweep(&self, cloud: &dyn Cloud, since: Option<f64>) -> Result<usize> {
        let mut roots = self.store.target_dirs(since)?;
        let depth = if since.is_none() { DEPTH } else { 0 };
        let cfg = self.cfg();
        let base = cfg.target_root.trim();
        if since.is_none() && !base.is_empty() && !roots.iter().any(|r| r == base) {
            roots.push(base.into());
        }
        // 入口目录会互相包含，同一个云端目录只列一次
        let mut seen = HashSet::new();
        let mut scanned = 0;
        for root in &roots {
            // 只查缓存：早就不存在的目录不能因为巡检又被建出来
            let Some(id) = cloud.cached_dir(root)? else {
                continue;
            };
            // (目录, 第几层)，深度优先
            let mut todo = vec![(id, 0)];
            while let Some((id, level)) = todo.pop() {
                if self.shared().stopping || !seen.insert(id) {
                    continue;
                }
                if self.cooling_down() {
                    warn!(target: LOG, "同集巡检：115 正在限制访问，其余目录等下次再扫");
                    return Ok(scanned);
                }
                let entries = match cloud.list(id) {
                    Ok(l) => l,
                    Err(e) if e.is_rate_limited() => {
                        self.on_rate_limited("", &e)?;
                        continue;
                    }
                    // 登录失效或断网：剩下的几百个目录也一样，不用再一个个试
                    Err(e) if e.is_auth() || e.is_unreachable() => return Err(e),
                    Err(e) => {
                        warn!(target: LOG, "同集巡检：列云端目录 {id} 失败：{e}");
                        continue;
                    }
                };
                scanned += 1;
                self.sweep_dir(root, &entries)?;
                if level < depth {
                    let dirs = entries.iter().rev().filter_map(|e| e.dir_id);
                    todo.extend(dirs.map(|d| (d, level + 1)));
                }
            }
        }
        Ok(scanned)
    }

    fn sweep_dir(&self, root: &str, entries: &[Entry]) -> Result<()> {
        let cfg = self.cfg();
        let (max, mode) = (cfg.cleanup_max, cfg.title_match);
        for (key, n, outcome) in duplicates(entries, max, mode, || local_times(&self.store)) {
            match outcome {
                Ok(plan) => self.record(root, &plan)?,
                Err(note) => {
                    info!(target: LOG, "同集巡检：{key}（目录 {root}）有 {n} 条同集文件：{note}");
                }
            }
        }
        Ok(())
    }
}

/// 列目录时用来判断「服务器反复返回同一批」和去重。
pub(crate) fn collect_page(rows: &[Value], seen: &mut HashSet<String>, out: &mut Vec<Entry>) {
    for e in rows.iter().filter(|r| r.as_map().is_some()).map(Entry::new) {
        if e.fid.as_ref().is_none_or(|id| seen.insert(id.clone())) {
            out.push(e);
        }
    }
}

/// 应答里的条目和总数。
pub(crate) fn page_of(resp: &Value) -> Result<(&[Value], Option<i64>)> {
    let data = resp.dig("data");
    let rows = match data {
        Some(Value::List(l)) => Some(l),
        _ => match resp.dig("data.list").or_else(|| resp.dig("list")) {
            Some(Value::List(l)) => Some(l),
            _ => None,
        },
    };
    let Some(rows) = rows else {
        return Err(Error::Other(format!("列目录的应答看不懂：{resp}")));
    };
    let count = ["data.count", "count"]
        .iter()
        .find_map(|k| to_int(resp.dig(k)?).filter(|n| *n > 0));
    Ok((rows, count))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cloud::Rapid;
    use crate::config::UploadSettings;
    use crate::store::{FileStat, Record, ScanBatch};
    use std::sync::Mutex;

    type Listing = Box<dyn Fn(i64) -> Result<Vec<Entry>> + Send + Sync>;

    struct Fake {
        listing: Listing,
        asked: Mutex<Vec<i64>>,
    }

    impl Cloud for Fake {
        fn ensure_dir(&self, _: &str) -> Result<i64> {
            panic!("巡检不能建目录")
        }
        fn forget_dir(&self, _: &str) {}
        fn cached_dir(&self, dir: &str) -> Result<Option<i64>> {
            Ok(dir.strip_prefix("/T/").and_then(|n| n.parse().ok()))
        }
        fn list(&self, id: i64) -> Result<Vec<Entry>> {
            self.asked.lock().unwrap().push(id);
            (self.listing)(id)
        }
        fn rapid(&self, _: &str, _: i64, _: &str, _: i64) -> Result<Rapid> {
            unreachable!()
        }
        fn upload(&self, _: &Record, _: &str, _: i64) -> Result<String> {
            unreachable!()
        }
    }

    fn fake(listing: impl Fn(i64) -> Result<Vec<Entry>> + Send + Sync + 'static) -> Arc<Fake> {
        Arc::new(Fake {
            listing: Box::new(listing),
            asked: Mutex::default(),
        })
    }

    fn file(name: &str, time: f64) -> Entry {
        Entry {
            name: name.into(),
            fid: Some(name.into()),
            time,
            ..Default::default()
        }
    }

    fn refused(code: i64, errno: i32) -> Error {
        let resp = serde_json::json!({"state": false, "errno": code}).into();
        Error::Api { errno, resp }
    }

    /// 库里有三个传过东西的目录 /T/1 /T/2 /T/3。
    fn uploader(dir: &tempfile::TempDir) -> Arc<Uploader> {
        let store = Arc::new(Store::open(dir.path().join("s.db").to_str().unwrap()).unwrap());
        for i in 1..=3 {
            let path = format!("/src/{i}/x.mkv");
            let batch = ScanBatch {
                new_files: vec![FileStat {
                    path: path.clone(),
                    size: 1,
                    mtime: 1.0,
                    ino: None,
                }],
                ..Default::default()
            };
            store.apply_scan(&batch).unwrap();
            let target = format!("/T/{i}");
            store
                .set(&path, &[("status", &"已上传"), ("target_dir", &target)])
                .unwrap();
        }
        let cfg = UploadSettings {
            cleanup: true,
            cleanup_max: 3,
            ..Default::default()
        };
        Uploader::start(cfg, store)
    }

    #[test]
    fn sweep_stops_when_login_is_lost_or_offline() {
        let dir = tempfile::tempdir().unwrap();
        let up = uploader(&dir);
        for lost in [true, false] {
            let cloud = fake(move |_| {
                Err(if lost {
                    refused(99, 137)
                } else {
                    Error::Network("断了".into())
                })
            });
            assert!(up.sweep(&*cloud, None).is_err());
            assert_eq!(
                *cloud.asked.lock().unwrap(),
                [1],
                "不该把剩下的目录逐个试完"
            );
        }
    }

    #[test]
    fn sweep_pauses_uploads_when_rate_limited() {
        let dir = tempfile::tempdir().unwrap();
        let up = uploader(&dir);
        let cloud = fake(|_| Err(refused(590075, 16)));
        assert_eq!(up.sweep(&*cloud, None).unwrap(), 0);
        assert_eq!(*cloud.asked.lock().unwrap(), [1]);
        assert!(up.cooling_down());
        let rec = up.store.get("/src/1/x.mkv").unwrap().unwrap();
        assert_eq!(rec.status, "已上传", "不能把传完的打回去");
    }

    /// 一个目录列不出来不影响别的；中断的那轮下次要重来，跑完的才只看新上传的。
    #[test]
    fn unfinished_sweep_is_repeated() {
        let dir = tempfile::tempdir().unwrap();
        let up = uploader(&dir);
        let run = |cloud: Arc<Fake>| {
            up.connect(Some(cloud.clone()));
            assert!(up.spawn_sweep(false));
            while up.shared().sweep.running {
                thread::yield_now();
            }
            cloud.asked.lock().unwrap().clone()
        };
        assert_eq!(run(fake(|_| Err(Error::Network("断了".into())))), [1]);
        let partial = fake(|id| match id {
            2 => Err(Error::Other("坏了".into())),
            _ => Ok(vec![
                file("剧 S01E01.mkv", 1.0),
                file("剧 S01E01.v2.mkv", 2.0),
            ]),
        });
        assert_eq!(run(partial), [1, 2, 3]);
        // 库里的记录都是几毫秒前更新的，把它们改旧，增量就没有要看的了
        for i in 1..=3 {
            up.store.age_for_test(&format!("/src/{i}/x.mkv"));
        }
        assert!(run(fake(|_| Ok(Vec::new()))).is_empty());
    }

    #[test]
    fn failed_listing_keeps_the_upload_result() {
        let dir = tempfile::tempdir().unwrap();
        let up = uploader(&dir);
        let path = "/src/1/剧 S01E01.mkv";
        up.store
            .apply_scan(&ScanBatch {
                new_files: vec![FileStat {
                    path: path.into(),
                    size: 1,
                    mtime: 1.0,
                    ino: None,
                }],
                ..Default::default()
            })
            .unwrap();
        up.store
            .set(path, &[("status", &"已上传"), ("message", &"命中")])
            .unwrap();
        let cloud = fake(|_| Err(refused(20001, 22)));
        up.clean_after_upload(path, "/T/1", 1, "pc", &*cloud)
            .unwrap();
        let rec = up.store.get(path).unwrap().unwrap();
        assert_eq!((&*rec.status, &*rec.message), ("已上传", "命中"));
    }
}
