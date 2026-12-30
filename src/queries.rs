//! 面板用的查询和操作。

use std::sync::Arc;
use std::sync::atomic::Ordering;

use rusqlite::types::ValueRef;
use rusqlite::{Params, Result, Row, ToSql, params, params_from_iter};
use serde_json::{Map, Value, json};

use crate::store::{Store, now};

/// 首页统计的缓存：(算的时候库改过多少次, 用到什么时候, 内容)
pub(crate) type Cache = Option<(u64, f64, Arc<str>)>;

/// 整行转成 JSON 对象。
fn row_json(r: &Row) -> Result<Value> {
    let mut out = Map::new();
    for (i, name) in r.as_ref().column_names().enumerate() {
        let value = match r.get_ref(i)? {
            ValueRef::Null => Value::Null,
            ValueRef::Integer(n) => n.into(),
            ValueRef::Real(f) => f.into(),
            ValueRef::Text(b) | ValueRef::Blob(b) => String::from_utf8_lossy(b).into(),
        };
        out.insert(name.into(), value);
    }
    Ok(out.into())
}

impl Store {
    fn rows(&self, sql: &str, args: impl Params) -> Result<Vec<Value>> {
        self.db()
            .prepare_cached(sql)?
            .query_map(args, row_json)?
            .collect()
    }

    fn update(&self, sql: &str, args: impl Params) -> Result<usize> {
        self.db().prepare_cached(sql)?.execute(args)
    }

    /// 一个文件的全部信息。
    pub fn task(&self, path: &str) -> Result<Option<Value>> {
        Ok(self.rows("SELECT * FROM files WHERE path=?", [path])?.pop())
    }

    /// 首页要的全部统计和列表，写成一段 JSON 对象。面板每几秒问一次，库没变就用上次的结果。
    pub fn overview(&self) -> Result<Arc<str>> {
        let mut cache = self.cache.lock().unwrap();
        let (version, now) = (self.db().total_changes(), now());
        if let Some((v, until, text)) = &*cache
            && *v == version
            && now < *until
        {
            return Ok(text.clone());
        }
        // 等待重试的到了时间，「已到点」的个数会变
        let next = self.rows(
            "SELECT MIN(next_retry_at) t FROM files WHERE status='待重试' AND next_retry_at>?",
            [now],
        )?;
        let until = next[0]["t"].as_f64().unwrap_or(f64::INFINITY);
        let text: Arc<str> = self.fresh_overview(now)?.to_string().into();
        *cache = Some((version, until, text.clone()));
        Ok(text)
    }

    fn fresh_overview(&self, now: f64) -> Result<Value> {
        // 各状态、各上传方式的个数和大小，一次扫完索引，其余的加起来就有
        let groups = self.rows(
            "SELECT status, upload_mode mode, COUNT(*) count, COALESCE(SUM(size),0) bytes, \
             COALESCE(SUM(retry_count),0) retries FROM files GROUP BY 1, 2",
            [],
        )?;
        let int = |r: &Value, k: &str| r[k].as_i64().unwrap_or(0);
        let sum = |pick: &dyn Fn(&Value) -> bool| {
            let picked: Vec<_> = groups.iter().filter(|r| pick(r)).collect();
            let sum = |k| picked.iter().map(|r| int(r, k)).sum::<i64>();
            json!({"count": sum("count"), "bytes": sum("bytes")})
        };
        let (mut by_status, mut queue) = (Map::new(), Map::new());
        for status in groups.iter().filter_map(|r| r["status"].as_str()) {
            let total = sum(&|r| r["status"] == status);
            queue.insert(status.into(), total["count"].clone());
            by_status.insert(status.into(), total);
        }
        let mut pending = self.rows(
            "SELECT COUNT(*) total, \
             COALESCE(SUM(next_retry_at IS NULL OR next_retry_at<=?),0) due \
             FROM files WHERE status='待重试'",
            [now],
        )?;
        pending[0]["by_dir"] = self
            .rows(
                "SELECT COALESCE(target_dir,'') dir, COUNT(*) count, \
                 SUM(next_retry_at IS NULL OR next_retry_at<=?) due \
                 FROM files WHERE status='待重试' GROUP BY 1 ORDER BY 2 DESC, 1 LIMIT 50",
                [now],
            )?
            .into();
        let mut replacements = self.rows(
            "SELECT at, dir, kept, removed, basis, dry FROM replacements \
             ORDER BY at DESC, id DESC LIMIT 50",
            [],
        )?;
        for r in &mut replacements {
            let removed = r["removed"].as_str().unwrap_or_default();
            r["removed"] = serde_json::from_str(removed).unwrap_or_else(|_| json!([]));
            r["dry"] = (r["dry"] != 0).into();
        }
        Ok(json!({
            "stats": {
                "total": sum(&|_| true),
                "rapid": sum(&|r| r["mode"] == "rapid"),
                "normal": sum(&|r| r["mode"] == "normal"),
                "retry_total": groups.iter().map(|r| int(r, "retries")).sum::<i64>(),
                "by_status": by_status,
            },
            "queue": queue,
            "retry_pending": pending.pop(),
            "replacements": replacements,
            // 正在处理的，含等待重试的
            "active": self.rows(
                "SELECT * FROM files WHERE status IN ('处理中','秒传中','待重试','上传中') \
                 ORDER BY CASE status WHEN '秒传中' THEN 0 WHEN '上传中' THEN 1 \
                 WHEN '处理中' THEN 2 ELSE 3 END, updated_at DESC LIMIT 50",
                [],
            )?,
            "recent": self.rows(
                "SELECT path,status,progress,message,updated_at,target_dir FROM files \
                 ORDER BY updated_at DESC LIMIT 25",
                [],
            )?,
        }))
    }

    /// 按状态、关键词翻页查文件，返回 (这一页, 总数)。
    pub fn list_tasks(
        &self,
        status: &str,
        q: &str,
        limit: i64,
        offset: i64,
    ) -> Result<(Vec<Value>, i64)> {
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
        self.rescan.store(true, Ordering::Relaxed);
        self.update("DELETE FROM files WHERE path=?", [path])
    }
}
