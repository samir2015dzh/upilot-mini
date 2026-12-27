//! 面板用的查询和操作。返回的 JSON 与 `app/store.py` 的同名方法相同。

use rusqlite::types::ValueRef;
use rusqlite::{Params, Result, Row, ToSql, params, params_from_iter};
use serde_json::{Map, Value as Json, json};

use crate::store::{Store, now};

/// 整行转成 JSON 对象。
fn row_json(r: &Row) -> Result<Json> {
    let mut out = Map::new();
    for (i, name) in r.as_ref().column_names().enumerate() {
        let value = match r.get_ref(i)? {
            ValueRef::Null => Json::Null,
            ValueRef::Integer(n) => n.into(),
            ValueRef::Real(f) => f.into(),
            ValueRef::Text(b) | ValueRef::Blob(b) => String::from_utf8_lossy(b).into(),
        };
        out.insert(name.into(), value);
    }
    Ok(out.into())
}

impl Store {
    fn rows(&self, sql: &str, args: impl Params) -> Result<Vec<Json>> {
        self.db()
            .prepare_cached(sql)?
            .query_map(args, row_json)?
            .collect()
    }

    fn update(&self, sql: &str, args: impl Params) -> Result<usize> {
        self.db().prepare_cached(sql)?.execute(args)
    }

    /// 一个文件的全部信息。
    pub fn task(&self, path: &str) -> Result<Option<Json>> {
        Ok(self.rows("SELECT * FROM files WHERE path=?", [path])?.pop())
    }

    /// 最近有动静的文件。
    pub fn recent(&self, limit: i64) -> Result<Vec<Json>> {
        self.rows(
            "SELECT path,status,progress,message,updated_at,target_dir FROM files \
             ORDER BY updated_at DESC LIMIT ?",
            [limit],
        )
    }

    /// 正在处理的文件，含等待重试的。
    pub fn in_progress(&self, limit: i64) -> Result<Vec<Json>> {
        self.rows(
            "SELECT * FROM files WHERE status IN ('处理中','秒传中','待重试','上传中') \
             ORDER BY CASE status WHEN '秒传中' THEN 0 WHEN '上传中' THEN 1 \
             WHEN '处理中' THEN 2 ELSE 3 END, updated_at DESC LIMIT ?",
            [limit],
        )
    }

    /// 首页的统计数字。
    pub fn stats(&self) -> Result<Json> {
        let db = self.db();
        let sum = |filter: &str| -> Result<Json> {
            let sql = format!("SELECT COUNT(*), COALESCE(SUM(size),0) FROM files {filter}");
            db.prepare_cached(&sql)?.query_row([], |r| {
                Ok(json!({"count": r.get::<_, i64>(0)?, "bytes": r.get::<_, i64>(1)?}))
            })
        };
        let mut by_status = Map::new();
        let mut stmt = db.prepare_cached(
            "SELECT status, COUNT(*), COALESCE(SUM(size),0) FROM files GROUP BY status",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let item = json!({"count": r.get::<_, i64>(1)?, "bytes": r.get::<_, i64>(2)?});
            by_status.insert(r.get(0)?, item);
        }
        let retries: i64 = db
            .prepare_cached("SELECT COALESCE(SUM(retry_count),0) FROM files")?
            .query_row([], |r| r.get(0))?;
        Ok(json!({
            "total": sum("")?,
            "rapid": sum("WHERE upload_mode='rapid'")?,
            "normal": sum("WHERE upload_mode='normal'")?,
            "retry_total": retries,
            "by_status": by_status,
        }))
    }

    /// 最近的洗版记录，最新在前。
    pub fn recent_replacements(&self, limit: i64) -> Result<Vec<Json>> {
        let mut rows = self.rows(
            "SELECT at, dir, kept, removed, basis, dry FROM replacements \
             ORDER BY at DESC, id DESC LIMIT ?",
            [limit],
        )?;
        for r in &mut rows {
            let text = r["removed"].as_str().unwrap_or_default().to_string();
            r["removed"] = serde_json::from_str(&text).unwrap_or_else(|_| match text.as_str() {
                "" => json!([]),
                _ => json!([text]),
            });
            r["dry"] = (r["dry"].as_i64() != Some(0)).into();
        }
        Ok(rows)
    }

    /// 等待重试的总数、已经到点的，以及按云端目录分组。
    pub fn retry_pending(&self) -> Result<Json> {
        let now = now();
        let mut total = self.rows(
            "SELECT COUNT(*) total, \
             COALESCE(SUM(next_retry_at IS NULL OR next_retry_at<=?),0) due \
             FROM files WHERE status='待重试'",
            [now],
        )?;
        let by_dir = self.rows(
            "SELECT COALESCE(target_dir,'') dir, COUNT(*) count, \
             SUM(next_retry_at IS NULL OR next_retry_at<=?) due \
             FROM files WHERE status='待重试' GROUP BY 1 ORDER BY 2 DESC, 1 LIMIT 50",
            [now],
        )?;
        let mut out = total.pop().unwrap_or_default();
        out["by_dir"] = by_dir.into();
        Ok(out)
    }

    /// 按状态、关键词翻页查文件，返回 (这一页, 总数)。
    pub fn list_tasks(
        &self,
        status: &str,
        q: &str,
        limit: i64,
        offset: i64,
    ) -> Result<(Vec<Json>, i64)> {
        let like = format!("%{q}%");
        let mut filters = Vec::new();
        let mut args: Vec<&dyn ToSql> = Vec::new();
        match status {
            "" | "全部" | "all" => {}
            "进行中" => filters.push("status IN ('处理中','秒传中','上传中','待重试')"),
            "待上传" => filters.push("status IN ('待处理','待秒传','待上传')"),
            "已完成" => filters.push("status='已上传'"),
            _ => {
                filters.push("status=?");
                args.push(&status);
            }
        }
        if !q.is_empty() {
            filters.push("(path LIKE ? OR target_dir LIKE ? OR message LIKE ?)");
            args.extend([&like as &dyn ToSql; 3]);
        }
        let filter = match filters.is_empty() {
            true => String::new(),
            false => format!("WHERE {}", filters.join(" AND ")),
        };
        let total = self
            .db()
            .prepare_cached(&format!("SELECT COUNT(*) FROM files {filter}"))?
            .query_row(params_from_iter(&args), |r| r.get(0))?;
        args.extend([&limit as &dyn ToSql, &offset]);
        let rows = self.rows(
            &format!("SELECT * FROM files {filter} ORDER BY updated_at DESC LIMIT ? OFFSET ?"),
            params_from_iter(&args),
        )?;
        Ok((rows, total))
    }

    /// 「错误」的文件全部重新排队。
    pub fn requeue_failed(&self) -> Result<usize> {
        self.update(
            "UPDATE files SET status='待处理', retry_count=0, first_failed_at=NULL, \
             next_retry_at=NULL, message='手动重新入队', updated_at=? WHERE status='错误'",
            [now()],
        )
    }

    /// 等待重试的全部马上到期。
    pub fn retry_all_now(&self) -> Result<usize> {
        self.update(
            "UPDATE files SET next_retry_at=0, updated_at=? WHERE status='待重试'",
            [now()],
        )
    }

    /// 一个文件重新排队，算好的 SHA1 留着。
    pub fn requeue_one(&self, path: &str) -> Result<usize> {
        self.update(
            "UPDATE files SET status='待处理', retry_count=0, first_failed_at=NULL, \
             next_retry_at=NULL, stable_count=999, message='界面重新入队', updated_at=? \
             WHERE path=?",
            params![now(), path],
        )
    }

    /// 跳过稳定等待，马上可以处理。
    pub fn mark_ready(&self, path: &str) -> Result<usize> {
        self.update(
            "UPDATE files SET stable_count=999, message='界面触发立即上传', updated_at=? \
             WHERE path=? AND status IN ('待处理', '待秒传', '待上传', '错误', '待重试')",
            params![now(), path],
        )
    }

    /// 删掉记录，文件不动，下次扫描会重新入队。
    pub fn forget(&self, path: &str) -> Result<usize> {
        self.update("DELETE FROM files WHERE path=?", [path])
    }
}
