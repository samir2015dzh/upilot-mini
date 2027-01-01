//! 洗版：云端同一集有好几份时只留最新的，旧版移进 115 回收站（可以恢复）。
//!
//! 分不清哪份最新、旧版多得不正常时都不动手。开着 `upload.cleanup_dry_run` 就只记录、不删除。

use std::collections::{HashMap, HashSet};
use std::hash::Hash;
use std::sync::Arc;
use std::thread;

use chrono::{Local, NaiveDateTime};
use log::{debug, info, warn};

use crate::cloud::{Cloud, base_name};
use crate::episode::{
    TitleMatch, episode_key, group_same_episode, parse_episode, split_by_show, version_score,
};
use crate::error::{Error, Result};
use crate::store::{Store, Uploaded, now};
use crate::uploader::Uploader;
use crate::value::{Dig, Value};

const LOG: &str = "upilot.cleanup";
/// 隔多久做一次全量巡检，其余只看上次之后有新上传的目录
const FULL_EVERY: f64 = 86400.0;
/// 增量巡检往回多看一点，免得漏掉正好在交界处的
const SINCE_SLACK: f64 = 60.0;
/// 全量巡检从入口目录往下看几层
const DEPTH: usize = 3;

/// 云端目录里的一项。
#[derive(Clone, Debug, Default, PartialEq)]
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
        let fid = row.dig("fid").filter(|v| !v.is_null()).map(Dig::show);
        let fid = fid.filter(|s| !s.is_empty());
        let marks = ["pc", "fid", "file_id"].iter().map(|k| row.text(k));
        Self {
            name: row.first(&["n", "name"]).map(Dig::show).unwrap_or_default(),
            dir_id: match &fid {
                Some(_) => None,
                None => row.dig("cid").and_then(Dig::int).filter(|id| *id != 0),
            },
            fid,
            marks: marks.filter(|m| !m.is_empty()).collect(),
            size: row.first(&["s", "size"]).map_or(Some(0), Dig::int),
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
            v.num().or_else(|| parse_time(v.as_str()?.trim()))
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
    pub removed: Vec<Entry>,
    pub basis: &'static str,
}

impl Plan {
    /// 要清掉的文件名
    pub fn names(&self) -> Vec<String> {
        self.removed.iter().map(|e| e.name.clone()).collect()
    }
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
            removed.push((*e).clone());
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
    let (same, mut eps): (Vec<_>, Vec<_>) = same.unzip();
    // 刚传的可能还没出现在列表里，放在最后一起分
    eps.push(ep);
    let show = split_by_show(&eps, mode)
        .into_iter()
        .find(|s| s.contains(&same.len()));
    let show = show.unwrap_or_default();
    let group: Vec<_> = show.iter().filter_map(|i| same.get(*i).copied()).collect();
    if group.is_empty()
        && let Some(other) = same.iter().find(|f| f.name != name)
    {
        return Err(format!(
            "云端有同集（{key}）但剧名对不上，或分不清是哪部剧的（{}），本次不动手；\
             确认是同一部剧的话把 upload.cleanup_title_match 设为 ignore",
            other.name
        ));
    }
    if group.len() < 2 {
        return Ok(None);
    }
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
        let mut trashed = self.trashed.lock().unwrap();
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
            let files = files_left(entries, &trashed);
            let (max, mode) = (cfg.cleanup_max, cfg.title_match);
            after_upload(&files, name, file_id, max, mode, || {
                local_times(&self.store)
            })
        };
        let tail = match outcome {
            Ok(None) => return Ok(()),
            Ok(Some(plan)) => {
                let names = plan.names().join("、");
                match self.carry_out(dir, &plan, cloud, &mut trashed)? {
                    None => format!("｜洗版（仅记录）本该清：{names}"),
                    Some(done) if done.is_empty() => "｜洗版清理：清掉 0 个同集旧版本".into(),
                    Some(done) => {
                        let (n, names) = (done.len(), done.join("、"));
                        format!("｜云端同集旧版本已清 {n} 个：{names}")
                    }
                }
            }
            Err(note) => {
                info!(target: LOG, "洗版：{name} —— {note}");
                format!("｜洗版清理：{note}")
            }
        };
        drop(trashed);
        Ok(self.store.add_note(path, &tail)?)
    }

    /// 照计划把旧版移进回收站，返回清掉的文件名；演练模式只记录，返回 None。
    /// 有一个没删掉不影响别的；登录失效、断网或限流时剩下的就不试了。
    fn carry_out(
        &self,
        dir: &str,
        plan: &Plan,
        cloud: &dyn Cloud,
        trashed: &mut HashSet<String>,
    ) -> Result<Option<Vec<String>>> {
        let Plan { kept, basis, .. } = plan;
        if self.cfg().cleanup_dry {
            let names = plan.names();
            info!(target: LOG, "洗版【仅记录，未删除】：{kept} 是最新（{basis}），本该移入回收站：{}", names.join("、"));
            self.store.add_replacement(dir, kept, &names, basis, true)?;
            return Ok(None);
        }
        let mut done = Vec::new();
        for old in &plan.removed {
            let (name, fid) = (&old.name, old.fid.as_deref().unwrap_or_default());
            match cloud.trash(fid) {
                Ok(()) => {
                    info!(target: LOG, "洗版替换：保留 {kept}，已把旧版 {name} 移入 115 回收站（判据：{basis}）");
                    trashed.insert(fid.into());
                    done.push(name.clone());
                }
                Err(e) => {
                    warn!(target: LOG, "洗版：旧版 {name} 没删掉（不影响上传）：{e}");
                    if e.is_rate_limited() {
                        self.on_rate_limited("", &e)?;
                        break;
                    }
                    if e.is_auth() || e.is_unreachable() {
                        break;
                    }
                }
            }
        }
        if !done.is_empty() {
            self.store.add_replacement(dir, kept, &done, basis, false)?;
            self.follow_cleanup(dir, kept, &done)?;
        }
        Ok(Some(done))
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
            // (目录, 路径, 第几层)，深度优先
            let mut todo = vec![(id, root.trim_end_matches('/').to_string(), 0)];
            while let Some((id, dir, level)) = todo.pop() {
                if self.shared().stopping || !seen.insert(id) {
                    continue;
                }
                if self.blocked() {
                    let why = "115 登录失效或正在限制访问，其余目录等下次再扫";
                    return Err(Error::Other(why.into())); // 不算跑完
                }
                let mut trashed = self.trashed.lock().unwrap();
                let entries = match cloud.list(id) {
                    Ok(l) => l,
                    Err(e) if e.is_rate_limited() => {
                        self.on_rate_limited("", &e)?;
                        return Err(e);
                    }
                    // 登录失效或断网：剩下的几百个目录也一样，不用再一个个试
                    Err(e) if e.is_auth() || e.is_unreachable() => return Err(e),
                    Err(e) => {
                        warn!(target: LOG, "同集巡检：列云端目录 {id} 失败：{e}");
                        continue;
                    }
                };
                self.sweep_ok();
                scanned += 1;
                if level < depth {
                    let dirs = entries.iter().rev();
                    let dirs = dirs.filter_map(|e| Some((e.dir_id?, format!("{dir}/{}", e.name))));
                    todo.extend(dirs.map(|(id, path)| (id, path, level + 1)));
                }
                self.sweep_dir(&dir, entries, cloud, &mut trashed)?;
            }
        }
        Ok(scanned)
    }

    fn sweep_dir(
        &self,
        dir: &str,
        entries: Vec<Entry>,
        cloud: &dyn Cloud,
        trashed: &mut HashSet<String>,
    ) -> Result<()> {
        let cfg = self.cfg();
        let (max, mode) = (cfg.cleanup_max, cfg.title_match);
        let files = files_left(entries, trashed);
        for (key, n, outcome) in duplicates(&files, max, mode, || local_times(&self.store)) {
            // 巡检要跑一阵子，中途可能停止程序、在面板上关掉洗版，或者被限流
            if self.shared().stopping || !self.cfg().cleanup || self.blocked() {
                break;
            }
            match outcome {
                Ok(plan) => {
                    self.carry_out(dir, &plan, cloud, trashed)?;
                }
                Err(note) => {
                    info!(target: LOG, "同集巡检：{key}（目录 {dir}）有 {n} 条同集文件：{note}");
                }
            }
        }
        Ok(())
    }
}

/// 只留文件，去掉已经移进回收站的：115 的列表可能晚一步，把它们当成还在会误删剩下的那份。
fn files_left(entries: Vec<Entry>, trashed: &HashSet<String>) -> Vec<Entry> {
    let left = |e: &Entry| e.fid.as_ref().is_some_and(|id| !trashed.contains(id));
    entries.into_iter().filter(left).collect()
}

/// 列目录时用来判断「服务器反复返回同一批」和去重。
pub(crate) fn collect_page(rows: &[Value], seen: &mut HashSet<String>, out: &mut Vec<Entry>) {
    for e in rows.iter().filter(|r| r.is_object()).map(Entry::new) {
        if e.fid.as_ref().is_none_or(|id| seen.insert(id.clone())) {
            out.push(e);
        }
    }
}

/// 应答里的条目和总数。
pub(crate) fn page_of(resp: &Value) -> Result<(&[Value], Option<i64>)> {
    let rows = ["data", "data.list", "list"]
        .iter()
        .find_map(|k| resp.dig(k)?.as_array());
    let rows = rows.ok_or_else(|| Error::Other(format!("列目录的应答看不懂：{resp}")))?;
    let count = ["data.count", "count"]
        .iter()
        .find_map(|k| resp.dig(k)?.int().filter(|n| *n > 0));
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
    type Trashing = Box<dyn Fn(&str) -> Result<()> + Send + Sync>;

    struct Fake {
        listing: Listing,
        asked: Mutex<Vec<i64>>,
        trashing: Trashing,
        trashed: Mutex<Vec<String>>,
    }

    impl Cloud for Fake {
        fn ensure_dir(&self, _: &str) -> Result<i64> {
            panic!("巡检不能建目录")
        }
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
        fn trash(&self, id: &str) -> Result<()> {
            self.trashed.lock().unwrap().push(id.into());
            (self.trashing)(id)
        }
    }

    fn fake(listing: impl Fn(i64) -> Result<Vec<Entry>> + Send + Sync + 'static) -> Arc<Fake> {
        fake_trash(listing, |_| Ok(()))
    }

    fn fake_trash(
        listing: impl Fn(i64) -> Result<Vec<Entry>> + Send + Sync + 'static,
        trashing: impl Fn(&str) -> Result<()> + Send + Sync + 'static,
    ) -> Arc<Fake> {
        Arc::new(Fake {
            listing: Box::new(listing),
            asked: Mutex::default(),
            trashing: Box::new(trashing),
            trashed: Mutex::default(),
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

    fn refused(code: i64) -> Error {
        Error::Api(serde_json::json!({"state": false, "errno": code}))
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
                    refused(99)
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
        let cloud = fake(|_| Err(refused(590075)));
        assert!(up.sweep(&*cloud, None).is_err());
        assert_eq!(*cloud.asked.lock().unwrap(), [1]);
        assert!(up.blocked());
        let rec = up.store.get("/src/1/x.mkv").unwrap().unwrap();
        assert_eq!(rec.status, "已上传", "不能把传完的打回去");
    }

    #[test]
    fn a_limit_hit_by_the_sweep_is_lifted_by_the_sweep() {
        let dir = tempfile::tempdir().unwrap();
        let up = uploader(&dir);
        // 只有最后一个目录撞上，也不能算查完了
        let last = fake(|id| match id {
            3 => Err(refused(590075)),
            _ => Ok(Vec::new()),
        });
        assert!(up.sweep(&*last, None).is_err());
        assert!(up.blocked());
        up.shared().probe_now();
        assert_eq!(up.sweep(&*fake(|_| Ok(Vec::new())), None).unwrap(), 3);
        assert!(
            up.rate_status().is_null(),
            "没有文件要传，面板会一直显示限流"
        );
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
            let sql = "UPDATE files SET updated_at=0 WHERE path=?";
            up.store
                .db()
                .execute(sql, [format!("/src/{i}/x.mkv")])
                .unwrap();
        }
        assert!(run(fake(|_| Ok(Vec::new()))).is_empty());
    }

    /// 往库里加一个已经传完的文件。
    fn uploaded(up: &Uploader, path: &str, mtime: f64, file_id: &str) {
        let new = FileStat {
            path: path.into(),
            size: 1,
            mtime,
            ino: None,
        };
        let batch = ScanBatch {
            new_files: vec![new],
            ..Default::default()
        };
        up.store.apply_scan(&batch).unwrap();
        let fields: [(&str, &dyn rusqlite::ToSql); 3] = [
            ("status", &"已上传"),
            ("message", &"命中"),
            ("file_id", &file_id),
        ];
        up.store.set(path, &fields).unwrap();
    }

    /// 洗版记录：(留下的, 清掉的, 是不是只记录)
    fn replacements(up: &Uploader) -> Vec<(String, String, bool)> {
        let db = up.store.db();
        let mut q = db
            .prepare("SELECT kept, removed, dry FROM replacements ORDER BY id")
            .unwrap();
        let rows = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)));
        rows.unwrap().map(std::result::Result::unwrap).collect()
    }

    fn three_versions(_: i64) -> Result<Vec<Entry>> {
        let mut folder = file("剧 S01E01.mkv", 9.0);
        (folder.fid, folder.dir_id) = (None, Some(77));
        Ok(vec![
            folder,
            file("剧 S01E01.a.mkv", 1.0),
            file("剧 S01E01.b.mkv", 3.0),
            file("剧 S01E01.c.mkv", 2.0),
            file("剧 S01E02.mkv", 1.0),
        ])
    }

    #[test]
    fn dry_run_deletes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let up = uploader(&dir);
        let cfg = UploadSettings {
            cleanup_dry: true,
            ..(*up.cfg()).clone()
        };
        up.configure(cfg);
        let cloud = fake(three_versions);
        up.sweep(&*cloud, Some(0.0)).unwrap();
        let path = "/src/1/剧 S01E01.b.mkv";
        uploaded(&up, path, 1.0, "剧 S01E01.b.mkv");
        up.clean_after_upload(path, "/T/1", 1, "剧 S01E01.b.mkv", &*cloud)
            .unwrap();
        assert!(cloud.trashed.lock().unwrap().is_empty());
        let rows = replacements(&up);
        assert_eq!(rows.len(), 4);
        assert!(rows.iter().all(|r| r.2));
        let message = up.store.get(path).unwrap().unwrap().message;
        assert!(message.contains("仅记录"), "{message}");
    }

    /// 没删掉的不能记成已删；一个失败不影响下一个，但登录失效、断网、限流时要停手。
    #[test]
    fn failed_deletion_is_not_recorded() {
        let cases: [(fn() -> Error, usize); 4] = [
            (|| Error::Other("不行".into()), 2),
            (|| refused(99), 1),
            (|| Error::Network("断了".into()), 1),
            (|| refused(590075), 1),
        ];
        for (error, tried) in cases {
            let dir = tempfile::tempdir().unwrap();
            let up = uploader(&dir);
            let cloud = fake_trash(three_versions, move |id| match id {
                "剧 S01E01.a.mkv" => Err(error()),
                _ => Ok(()),
            });
            let path = "/src/1/剧 S01E01.b.mkv";
            uploaded(&up, path, 1.0, "b");
            up.clean_after_upload(path, "/T/1", 1, "b", &*cloud)
                .unwrap();
            assert_eq!(cloud.trashed.lock().unwrap().len(), tried);
            let removed: Vec<_> = replacements(&up).into_iter().map(|r| r.1).collect();
            let want: &[&str] = &["[\"剧 S01E01.c.mkv\"]"];
            assert_eq!(removed, &want[..tried - 1]);
            let rec = up.store.get(path).unwrap().unwrap();
            assert_eq!(rec.status, "已上传");
        }
    }

    /// 巡检按云端时间删了 old，上传后的清理按本地时间认为 new 才是旧的：不能把两份都删掉，
    /// 哪怕 115 的列表里还看得到已经删掉的那份。
    #[test]
    fn the_last_copy_is_never_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let up = uploader(&dir);
        let (old, new) = ("剧 S01E01.old.mkv", "剧 S01E01.new.mkv");
        let cloud = fake(move |id| match id {
            1 => Ok(vec![file(old, 1.0), file(new, 2.0)]),
            _ => Ok(Vec::new()),
        });
        up.sweep(&*cloud, None).unwrap();
        uploaded(&up, "/src/1/剧 S01E01.old.mkv", 200.0, old);
        uploaded(&up, "/src/1/剧 S01E01.new.mkv", 100.0, new);
        up.clean_after_upload("/src/1/剧 S01E01.new.mkv", "/T/1", 1, new, &*cloud)
            .unwrap();
        assert_eq!(*cloud.trashed.lock().unwrap(), [old]);
    }

    #[test]
    fn switching_cleanup_off_stops_a_running_sweep() {
        let dir = tempfile::tempdir().unwrap();
        let up = uploader(&dir);
        let other = up.clone();
        let cloud = fake(move |id| {
            if id == 2 {
                other.configure(UploadSettings::default());
            }
            let mut entries = three_versions(id)?;
            for fid in entries.iter_mut().filter_map(|e| e.fid.as_mut()) {
                fid.push_str(&id.to_string());
            }
            Ok(entries)
        });
        up.sweep(&*cloud, Some(0.0)).unwrap();
        assert_eq!(cloud.trashed.lock().unwrap().len(), 2, "只该清第一个目录");
    }

    #[test]
    fn failed_listing_keeps_the_upload_result() {
        let dir = tempfile::tempdir().unwrap();
        let up = uploader(&dir);
        let path = "/src/1/剧 S01E01.mkv";
        uploaded(&up, path, 1.0, "pc");
        let cloud = fake(|_| Err(refused(20001)));
        up.clean_after_upload(path, "/T/1", 1, "pc", &*cloud)
            .unwrap();
        let rec = up.store.get(path).unwrap().unwrap();
        assert_eq!((&*rec.status, &*rec.message), ("已上传", "命中"));
    }
}
