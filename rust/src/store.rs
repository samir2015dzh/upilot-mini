//! SQLite 状态库。表结构与 Python 版的 `app/store.py` 完全相同（parity.py 会比对），
//! 同一个 state.db 可以在两版之间来回换。面板用的查询在 `queries.rs`。

use std::collections::{HashMap, HashSet};
use std::fs;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::backup::Backup;
use rusqlite::{Connection, OptionalExtension, Result, Row, ToSql, params, params_from_iter};

use crate::value::str_repr;

const SCHEMA: &str = include_str!("schema.sql");
/// 依赖补列之后才存在的列的索引，必须在 `migrate` 之后建。
const SCHEMA_POST: &str = include_str!("schema_post.sql");
/// 一条 IN 查询最多带多少个路径。
const LOOKUP_BATCH: usize = 500;

/// 扫描时从库里读回来的几列。
#[derive(Clone, Debug, PartialEq)]
pub struct Known {
    pub size: i64,
    pub mtime: f64,
    pub status: String,
    pub stable_count: i64,
    pub has_ino: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct FileStat {
    pub path: String,
    pub size: i64,
    pub mtime: f64,
    /// `设备:inode`，用来认出「同一个文件换了路径」
    pub ino: Option<String>,
}

/// 一批扫描结果，攒够了整批写回。
#[derive(Default)]
pub struct ScanBatch {
    pub new_files: Vec<FileStat>,
    /// (路径, 新的稳定计数)
    pub bumps: Vec<(String, i64)>,
    /// 升级前入库、还没有 inode 的记录
    pub ino_fill: Vec<FileStat>,
}

impl ScanBatch {
    pub fn len(&self) -> usize {
        self.new_files.len() + self.bumps.len() + self.ino_fill.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// 一条文件记录里上传流程要用的列。
#[derive(Clone, Debug)]
pub struct Record {
    pub path: String,
    pub size: i64,
    pub mtime: f64,
    pub ino: Option<String>,
    pub sha1: Option<String>,
    pub status: String,
    pub stable_count: i64,
    pub retry_count: i64,
    pub first_failed_at: Option<f64>,
    pub message: String,
    /// 上次没传完的普通上传
    pub breakpoint: Option<Breakpoint>,
}

/// 普通上传的断点，几项都有才算数。
#[derive(Clone, Debug)]
pub struct Breakpoint {
    pub upload_id: String,
    pub url: String,
    /// 115 给的回调信息，JSON
    pub callback: String,
    pub part_size: i64,
}

impl Record {
    const COLUMNS: &str = "path, size, mtime, ino, sha1, status, stable_count, retry_count, \
                           first_failed_at, COALESCE(message, ''), COALESCE(upload_id, ''), \
                           COALESCE(upload_oss_url, ''), COALESCE(upload_callback, ''), \
                           COALESCE(upload_partsize, 0)";

    fn read(r: &Row) -> Result<Self> {
        let point = Breakpoint {
            upload_id: r.get(10)?,
            url: r.get(11)?,
            callback: r.get(12)?,
            part_size: r.get(13)?,
        };
        let whole = [&point.upload_id, &point.url, &point.callback];
        Ok(Self {
            breakpoint: whole.iter().all(|s| !s.is_empty()).then_some(point),
            path: r.get(0)?,
            size: r.get(1)?,
            mtime: r.get(2)?,
            ino: r.get(3)?,
            sha1: r.get(4)?,
            status: r.get(5)?,
            stable_count: r.get(6)?,
            retry_count: r.get(7)?,
            first_failed_at: r.get(8)?,
            message: r.get(9)?,
        })
    }
}

/// 已上传的文件，用来判断云端同一集哪份最新。
pub struct Uploaded {
    pub path: String,
    pub size: i64,
    pub mtime: f64,
    pub created_at: f64,
    pub file_id: String,
}

fn json_string(s: &str) -> String {
    serde_json::Value::from(s).to_string()
}

/// 扫描线程和上传线程共用一个连接，每次操作单独加锁。
pub struct Store {
    db: Mutex<Connection>,
}

pub fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

/// 从建表语句里取出 files 表的 (列名, 定义)，给老库补列用。
fn files_columns() -> impl Iterator<Item = (&'static str, &'static str)> {
    let body = SCHEMA
        .split_once("CREATE TABLE IF NOT EXISTS files(")
        .and_then(|(_, rest)| rest.split_once(");"))
        .map_or("", |(body, _)| body);
    body.split(',')
        .map(str::trim)
        .filter_map(|decl| Some((decl.split_whitespace().next()?, decl)))
}

/// 老库补列：按建表语句全量对齐，新增字段不用再单独登记。
fn migrate(db: &Connection) -> Result<()> {
    let have: HashSet<String> = db
        .prepare("PRAGMA table_info(files)")?
        .query_map([], |r| r.get("name"))?
        .collect::<Result<_>>()?;
    for (name, decl) in files_columns() {
        // SQLite 不能给已有的表加「NOT NULL 且没有默认值」的列；这类列是最初建表就有的
        let addable = !decl.contains("PRIMARY KEY")
            && (!decl.contains("NOT NULL") || decl.contains("DEFAULT"));
        if !have.contains(name) && addable {
            db.execute_batch(&format!("ALTER TABLE files ADD COLUMN {decl}"))?;
        }
    }
    Ok(())
}

impl Store {
    pub fn open(path: &str) -> Result<Self> {
        if let Some(dir) = Path::new(path).parent() {
            // 建不出目录时，下面打开数据库会报出具体原因
            let _ = std::fs::create_dir_all(dir);
        }
        let db = Connection::open(path)?;
        db.busy_timeout(Duration::from_secs(30))?;
        db.pragma_update_and_check(None, "journal_mode", "WAL", |_| Ok(()))?;
        db.pragma_update(None, "synchronous", "NORMAL")?;
        db.execute_batch(SCHEMA)?;
        migrate(&db)?;
        db.execute_batch(SCHEMA_POST)?;
        Ok(Self { db: Mutex::new(db) })
    }

    pub(crate) fn db(&self) -> MutexGuard<'_, Connection> {
        self.db.lock().unwrap()
    }

    /// 批量查 path → 已有记录，只返回库里有的。
    pub fn scan_lookup(&self, paths: &[&str]) -> Result<HashMap<String, Known>> {
        let db = self.db();
        let mut out = HashMap::with_capacity(paths.len());
        for batch in paths.chunks(LOOKUP_BATCH) {
            let marks = vec!["?"; batch.len()].join(",");
            let mut stmt = db.prepare_cached(&format!(
                "SELECT path, size, mtime, status, stable_count, ino IS NOT NULL \
                 FROM files WHERE path IN ({marks})"
            ))?;
            let mut rows = stmt.query(params_from_iter(batch))?;
            while let Some(r) = rows.next()? {
                out.insert(
                    r.get(0)?,
                    Known {
                        size: r.get(1)?,
                        mtime: r.get(2)?,
                        status: r.get(3)?,
                        stable_count: r.get(4)?,
                        has_ino: r.get(5)?,
                    },
                );
            }
        }
        Ok(out)
    }

    /// 一个事务写回一批扫描结果。
    pub fn apply_scan(&self, batch: &ScanBatch) -> Result<()> {
        if batch.is_empty() {
            return Ok(());
        }
        let now = now();
        let mut db = self.db();
        let tx = db.transaction()?;
        {
            // 新文件或被改写的文件：整行重建，旧的 SHA1 和断点随之作废
            let mut insert = tx.prepare_cached(
                "INSERT OR REPLACE INTO files(path,size,mtime,ino,status,created_at,updated_at) \
                 VALUES(?,?,?,?,'待处理',?,?)",
            )?;
            for f in &batch.new_files {
                insert.execute(params![f.path, f.size, f.mtime, f.ino, now, now])?;
            }
            // 只在计数还是读到时那个值才推进：扫描期间用户点了「立即处理」（置成 999）就别盖回去
            let mut bump = tx.prepare_cached(
                "UPDATE files SET stable_count=?, updated_at=? WHERE path=? AND stable_count=?",
            )?;
            for (path, n) in &batch.bumps {
                bump.execute(params![n, now, path, n - 1])?;
            }
            // 只补空值，也不动 updated_at，免得顶到面板「最近活动」
            let mut fill = tx.prepare_cached(
                "UPDATE files SET ino=? WHERE path=? AND ino IS NULL AND size=? AND mtime=?",
            )?;
            for f in &batch.ino_fill {
                fill.execute(params![f.ino, f.path, f.size, f.mtime])?;
            }
        }
        tx.commit()
    }

    /// 各状态的文件数。
    pub fn counts(&self) -> Result<Vec<(String, i64)>> {
        self.db()
            .prepare_cached("SELECT status, COUNT(*) FROM files GROUP BY status")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect()
    }

    /// 各状态的文件数，写成 `{'待重试': 3, '已上传': 5}`。
    pub fn counts_text(&self) -> Result<String> {
        let counts: Vec<_> = self
            .counts()?
            .iter()
            .map(|(status, n)| format!("{}: {n}", str_repr(status)))
            .collect();
        Ok(format!("{{{}}}", counts.join(", ")))
    }

    pub fn get(&self, path: &str) -> Result<Option<Record>> {
        self.db()
            .prepare_cached(&format!(
                "SELECT {} FROM files WHERE path=?",
                Record::COLUMNS
            ))?
            .query_row([path], Record::read)
            .optional()
    }

    /// 改一条记录的若干列，同时刷新 `updated_at`。记录不存在就什么也不做。
    pub fn set(&self, path: &str, columns: &[(&str, &dyn ToSql)]) -> Result<()> {
        let names: Vec<_> = columns.iter().map(|(k, _)| format!("{k}=?")).collect();
        let now = now();
        let mut args: Vec<&dyn ToSql> = columns.iter().map(|(_, v)| *v).collect();
        args.extend([&now as &dyn ToSql, &path]);
        self.db()
            .prepare_cached(&format!(
                "UPDATE files SET {}, updated_at=? WHERE path=?",
                names.join(", ")
            ))?
            .execute(&args[..])?;
        Ok(())
    }

    /// 在已上传的记录后面补一句说明。通知和删源文件可能同时要补，所以一条语句写完；
    /// 文件这时已经换了新内容、重新排队的话就不补。
    pub fn add_note(&self, path: &str, note: &str) -> Result<()> {
        self.db()
            .prepare_cached(
                "UPDATE files SET message=COALESCE(message, '')||?, updated_at=? \
                 WHERE path=? AND status='已上传'",
            )?
            .execute(params![note, now(), path])?;
        Ok(())
    }

    #[cfg(test)]
    pub fn age_for_test(&self, path: &str) {
        let sql = "UPDATE files SET updated_at=0 WHERE path=?";
        self.db().execute(sql, [path]).unwrap();
    }

    /// 某个状态的文件，先入队的在前。`due` 只要已经到了重试时间的。
    pub fn by_status(&self, status: &str, limit: usize, due: bool) -> Result<Vec<String>> {
        let due_before = if due { now() } else { f64::INFINITY };
        self.db()
            .prepare_cached(
                "SELECT path FROM files WHERE status=? \
                 AND (next_retry_at IS NULL OR next_retry_at<=?) \
                 ORDER BY created_at ASC, rowid ASC LIMIT ?",
            )?
            .query_map(params![status, due_before, limit as i64], |r| r.get(0))?
            .collect()
    }

    pub fn uploaded(&self) -> Result<Vec<Uploaded>> {
        self.db()
            .prepare_cached(
                "SELECT path, size, mtime, created_at, COALESCE(file_id, '') \
                 FROM files WHERE status='已上传'",
            )?
            .query_map([], |r| {
                Ok(Uploaded {
                    path: r.get(0)?,
                    size: r.get(1)?,
                    mtime: r.get(2)?,
                    created_at: r.get(3)?,
                    file_id: r.get(4)?,
                })
            })?
            .collect()
    }

    /// 用过的云端目录。给了 `since` 就只要这之后有文件传上去的。
    pub fn target_dirs(&self, since: Option<f64>) -> Result<Vec<String>> {
        // 只认「已上传」：等待重试的文件每问一次都会刷新 updated_at
        let dirs: Vec<String> = self
            .db()
            .prepare_cached(
                "SELECT DISTINCT target_dir FROM files \
                 WHERE target_dir IS NOT NULL AND target_dir<>'' \
                 AND (?1 IS NULL OR (status='已上传' AND updated_at>=?1)) ORDER BY target_dir",
            )?
            .query_map([since], |r| r.get(0))?
            .collect::<Result<_>>()?;
        Ok(dirs
            .iter()
            .map(|d| d.trim().to_string())
            .filter(|d| !d.is_empty())
            .collect())
    }

    /// 记一条洗版，只留最近 200 条。
    pub fn add_replacement(
        &self,
        dir: &str,
        kept: &str,
        removed: &[String],
        basis: &str,
        dry: bool,
    ) -> Result<()> {
        let removed: Vec<_> = removed.iter().map(|n| json_string(n)).collect();
        let removed = format!("[{}]", removed.join(", "));
        let db = self.db();
        db.prepare_cached(
            "INSERT INTO replacements(at, dir, kept, removed, basis, dry) VALUES(?,?,?,?,?,?)",
        )?
        .execute(params![now(), dir, kept, removed, basis, dry])?;
        db.prepare_cached(
            "DELETE FROM replacements WHERE id NOT IN \
             (SELECT id FROM replacements ORDER BY at DESC, id DESC LIMIT 200)",
        )?
        .execute([])?;
        Ok(())
    }

    /// 同一份数据（设备:inode、大小、修改时间都相同）在别的路径下算好的 SHA1。
    pub fn find_sha1(&self, ino: &str, rec: &Record) -> Result<Option<String>> {
        self.db()
            .prepare_cached(
                "SELECT sha1 FROM files WHERE ino=? AND size=? AND abs(mtime-?)<=1e-6 \
                 AND sha1 IS NOT NULL AND sha1<>'' AND path<>? LIMIT 1",
            )?
            .query_row(params![ino, rec.size, rec.mtime, rec.path], |r| r.get(0))
            .optional()
    }

    // ---------- 云端目录 id 缓存 ----------

    pub fn dir_id(&self, cloud_path: &str) -> Result<Option<i64>> {
        let v: Option<String> = self
            .db()
            .prepare_cached("SELECT v FROM meta WHERE k=?")?
            .query_row([format!("cid:{cloud_path}")], |r| r.get(0))
            .optional()?;
        Ok(v.and_then(|s| s.parse().ok()))
    }

    pub fn set_dir_id(&self, cloud_path: &str, id: i64) -> Result<()> {
        self.db().execute(
            "INSERT OR REPLACE INTO meta(k,v) VALUES(?,?)",
            params![format!("cid:{cloud_path}"), id.to_string()],
        )?;
        Ok(())
    }

    pub fn forget_dir_id(&self, cloud_path: &str) -> Result<()> {
        self.db()
            .execute("DELETE FROM meta WHERE k=?", [format!("cid:{cloud_path}")])?;
        Ok(())
    }

    /// 把整个库拷到 `dest`，返回字节数。先写临时文件再替换，中途失败不会弄坏上一份备份。
    pub fn backup(&self, dest: &str) -> std::result::Result<u64, Box<dyn std::error::Error>> {
        let tmp = format!("{dest}.{}.tmp", std::process::id());
        let result = self.copy_to(&tmp).and_then(|size| {
            fs::rename(&tmp, dest)?;
            Ok(size)
        });
        if result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        result
    }

    fn copy_to(&self, path: &str) -> std::result::Result<u64, Box<dyn std::error::Error>> {
        // 库里有文件名和云端路径，备份只让本人可读
        fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        let mut out = Connection::open(path)?;
        Backup::new(&self.db(), &mut out)?.run_to_completion(1024, Duration::ZERO, None)?;
        out.close().map_err(|(_, e)| e)?;
        Ok(fs::metadata(path)?.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str) -> FileStat {
        FileStat {
            path: path.into(),
            size: 1,
            mtime: 1.5,
            ino: Some("1:2".into()),
        }
    }

    #[test]
    fn click_during_scan_is_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path().join("a/state.db").to_str().unwrap()).unwrap();
        let new = ScanBatch {
            new_files: vec![file("/x")],
            ..Default::default()
        };
        s.apply_scan(&new).unwrap();
        s.db()
            .execute("UPDATE files SET stable_count=999", [])
            .unwrap();
        let bump = ScanBatch {
            bumps: vec![("/x".into(), 1)],
            ..Default::default()
        };
        s.apply_scan(&bump).unwrap();
        assert_eq!(s.scan_lookup(&["/x"]).unwrap()["/x"].stable_count, 999);
    }

    #[test]
    fn lookup_spans_batches() {
        let s = Store::open(":memory:").unwrap();
        let paths: Vec<String> = (0..1203).map(|i| format!("/{i}")).collect();
        let batch = ScanBatch {
            new_files: paths.iter().map(|p| file(p)).collect(),
            ..Default::default()
        };
        s.apply_scan(&batch).unwrap();
        let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
        assert_eq!(s.scan_lookup(&refs).unwrap().len(), 1203);
        assert_eq!(s.counts().unwrap(), [("待处理".to_string(), 1203)]);
    }
}
