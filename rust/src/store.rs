//! SQLite 状态库。表结构与 Python 版的 `app/store.py` 完全相同（parity.py 会比对），
//! 同一个 state.db 可以在两版之间来回换。目前只移植了扫描用到的部分。

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, Result, params, params_from_iter};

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

pub struct Store {
    db: Connection,
}

fn now() -> f64 {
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
        let store = Self { db };
        store.migrate()?;
        store.db.execute_batch(SCHEMA_POST)?;
        Ok(store)
    }

    /// 老库补列：按建表语句全量对齐，新增字段不用再单独登记。
    fn migrate(&self) -> Result<()> {
        let have: HashSet<String> = self
            .db
            .prepare("PRAGMA table_info(files)")?
            .query_map([], |r| r.get("name"))?
            .collect::<Result<_>>()?;
        for (name, decl) in files_columns() {
            // SQLite 不能给已有的表加「NOT NULL 且没有默认值」的列；这类列是最初建表就有的
            let addable = !decl.contains("PRIMARY KEY")
                && (!decl.contains("NOT NULL") || decl.contains("DEFAULT"));
            if !have.contains(name) && addable {
                self.db
                    .execute_batch(&format!("ALTER TABLE files ADD COLUMN {decl}"))?;
            }
        }
        Ok(())
    }

    /// 批量查 path → 已有记录，只返回库里有的。
    pub fn scan_lookup(&self, paths: &[&str]) -> Result<HashMap<String, Known>> {
        let mut out = HashMap::with_capacity(paths.len());
        for batch in paths.chunks(LOOKUP_BATCH) {
            let marks = vec!["?"; batch.len()].join(",");
            let mut stmt = self.db.prepare_cached(&format!(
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
    pub fn apply_scan(&mut self, batch: &ScanBatch) -> Result<()> {
        if batch.is_empty() {
            return Ok(());
        }
        let now = now();
        let tx = self.db.transaction()?;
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
        self.db
            .prepare_cached("SELECT status, COUNT(*) FROM files GROUP BY status")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect()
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
        let mut s = Store::open(dir.path().join("a/state.db").to_str().unwrap()).unwrap();
        let new = ScanBatch {
            new_files: vec![file("/x")],
            ..Default::default()
        };
        s.apply_scan(&new).unwrap();
        s.db.execute("UPDATE files SET stable_count=999", [])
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
        let mut s = Store::open(":memory:").unwrap();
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
