use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{params, Connection, OptionalExtension};

use crate::error::{Error, Result};
use crate::paths;

#[derive(Clone)]
pub struct Db(Arc<Mutex<Connection>>);

pub struct SubRow {
    pub pykm: String,
    pub name: String,
    pub year_from: i32,
    pub year_to: i32,
    pub total: i64,
    pub done: i64,
    pub failed: i64,
    pub scan_failed: i64,
}

pub struct JobRow {
    pub title: String,
    pub pykm: String,
    pub year: i32,
    pub stage: String,
    pub status: String,
    pub last_error: String,
}

pub struct Article {
    pub href: String,
    pub pykm: String,
    pub year: i32,
    pub title: String,
    pub dbcode: String,
    pub filename: String,
    pub stage: String,
}

pub struct ScanJob {
    pub pykm: String,
    pub name: String,
    pub year: i32,
    pub next_page: i32,
}

pub fn open() -> Result<Db> {
    let path = paths::runtime_dir().join("state.sqlite");
    let conn = Connection::open(path)?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS meta (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS subscription (
            pykm TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            year_from INTEGER NOT NULL,
            year_to INTEGER NOT NULL,
            created_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS scan (
            pykm TEXT NOT NULL,
            year INTEGER NOT NULL,
            next_page INTEGER NOT NULL,
            total_page INTEGER,
            status TEXT NOT NULL,
            last_error TEXT,
            PRIMARY KEY (pykm, year)
        );
        CREATE TABLE IF NOT EXISTS article (
            href TEXT PRIMARY KEY,
            pykm TEXT NOT NULL,
            year INTEGER,
            title TEXT NOT NULL DEFAULT '',
            dbcode TEXT,
            filename TEXT,
            stage TEXT NOT NULL,
            status TEXT NOT NULL,
            attempts INTEGER NOT NULL DEFAULT 0,
            lease_until INTEGER,
            last_error TEXT,
            updated_at INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS article_queue ON article (status, stage, updated_at);
        INSERT INTO meta (key, value) VALUES ('paused', '1') ON CONFLICT (key) DO NOTHING;
        ",
    )?;
    Ok(Db(Arc::new(Mutex::new(conn))))
}

pub fn recover(db: &Db) -> Result<()> {
    with(db, |conn| {
        conn.execute(
            "UPDATE article SET status = 'pending', lease_until = NULL WHERE status = 'running'",
            [],
        )?;
        conn.execute(
            "UPDATE scan SET status = 'pending' WHERE status = 'running'",
            [],
        )?;
        Ok(())
    })
}

pub fn is_paused(db: &Db) -> Result<bool> {
    with(db, |conn| {
        let value: String = conn
            .query_row("SELECT value FROM meta WHERE key = 'paused'", [], |row| row.get(0))
            .optional()?
            .unwrap_or_else(|| "1".to_string());
        Ok(value != "0")
    })
}

pub fn set_paused(db: &Db, paused: bool) -> Result<()> {
    let value = if paused { "1" } else { "0" };
    with(db, |conn| {
        conn.execute(
            "INSERT INTO meta (key, value) VALUES ('paused', ?1)
             ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            params![value],
        )?;
        Ok(())
    })
}

pub fn subscriptions(db: &Db) -> Result<Vec<SubRow>> {
    with(db, |conn| {
        let mut stmt = conn.prepare(
            "SELECT s.pykm, s.name, s.year_from, s.year_to,
                (SELECT count(*) FROM article a WHERE a.pykm = s.pykm),
                (SELECT count(*) FROM article a WHERE a.pykm = s.pykm AND a.status = 'done'),
                (SELECT count(*) FROM article a WHERE a.pykm = s.pykm AND a.status = 'failed'),
                (SELECT count(*) FROM scan c WHERE c.pykm = s.pykm AND c.status = 'failed')
             FROM subscription s
             ORDER BY s.pykm",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(SubRow {
                pykm: row.get(0)?,
                name: row.get(1)?,
                year_from: row.get(2)?,
                year_to: row.get(3)?,
                total: row.get(4)?,
                done: row.get(5)?,
                failed: row.get(6)?,
                scan_failed: row.get(7)?,
            })
        })?;
        rows.collect::<std::result::Result<Vec<_>, _>>().map_err(Error::from)
    })
}

pub fn jobs(db: &Db) -> Result<Vec<JobRow>> {
    with(db, |conn| {
        let mut stmt = conn.prepare(
            "SELECT title, pykm, coalesce(year, 0), stage, status, coalesce(last_error, '')
             FROM article
             WHERE status IN ('pending', 'running', 'failed')
             ORDER BY CASE status WHEN 'running' THEN 0 WHEN 'failed' THEN 1 ELSE 2 END,
                      updated_at DESC
             LIMIT 40",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(JobRow {
                title: row.get(0)?,
                pykm: row.get(1)?,
                year: row.get(2)?,
                stage: row.get(3)?,
                status: row.get(4)?,
                last_error: row.get(5)?,
            })
        })?;
        rows.collect::<std::result::Result<Vec<_>, _>>().map_err(Error::from)
    })
}

pub fn add_subscription(db: &Db, pykm: &str, name: &str, year_from: i32, year_to: i32) -> Result<()> {
    let pykm = pykm.trim().to_ascii_uppercase();
    let name = name.trim();
    if !pykm_ok(&pykm) {
        return Err(Error::msg("期刊代码需要 2 到 32 位字母, 数字或下划线"));
    }
    if name.is_empty() {
        return Err(Error::msg("期刊名不能为空"));
    }
    if !(1900..=2100).contains(&year_from) || !(1900..=2100).contains(&year_to) || year_from > year_to {
        return Err(Error::msg("年份范围无效"));
    }
    if year_to - year_from > 39 {
        return Err(Error::msg("一次最多订阅 40 年"));
    }
    with(db, |conn| {
        let now = now_secs();
        conn.execute(
            "INSERT INTO subscription (pykm, name, year_from, year_to, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (pykm) DO UPDATE SET
                name = excluded.name,
                year_from = excluded.year_from,
                year_to = excluded.year_to",
            params![pykm, name, year_from, year_to, now],
        )?;
        for year in year_from..=year_to {
            conn.execute(
                "INSERT INTO scan (pykm, year, next_page, status) VALUES (?1, ?2, 1, 'pending')
                 ON CONFLICT (pykm, year) DO NOTHING",
                params![pykm, year],
            )?;
        }
        Ok(())
    })
}

pub fn delete_subscription(db: &Db, pykm: &str) -> Result<()> {
    with(db, |conn| {
        conn.execute(
            "DELETE FROM article WHERE pykm = ?1 AND status != 'done'",
            params![pykm],
        )?;
        conn.execute("DELETE FROM scan WHERE pykm = ?1", params![pykm])?;
        conn.execute("DELETE FROM subscription WHERE pykm = ?1", params![pykm])?;
        Ok(())
    })
}

pub fn retry_failed(db: &Db) -> Result<()> {
    let now = now_secs();
    with(db, |conn| {
        conn.execute(
            "UPDATE article
             SET status = 'pending', last_error = NULL, lease_until = NULL, updated_at = ?1
             WHERE status = 'failed'",
            params![now],
        )?;
        conn.execute(
            "UPDATE scan SET status = 'pending', last_error = NULL WHERE status = 'failed'",
            [],
        )?;
        Ok(())
    })
}

pub fn pending_count(db: &Db) -> Result<i64> {
    with(db, |conn| {
        let count: i64 = conn.query_row(
            "SELECT count(*) FROM article WHERE status = 'pending'",
            [],
            |row| row.get(0),
        )?;
        Ok(count)
    })
}

pub fn next_scan(db: &Db) -> Result<Option<ScanJob>> {
    with(db, |conn| {
        let row = conn
            .query_row(
                "SELECT sc.pykm, su.name, sc.year, sc.next_page
                 FROM scan sc
                 JOIN subscription su ON su.pykm = sc.pykm
                 WHERE sc.status = 'pending'
                 ORDER BY sc.year, sc.pykm
                 LIMIT 1",
                [],
                |row| {
                    Ok(ScanJob {
                        pykm: row.get(0)?,
                        name: row.get(1)?,
                        year: row.get(2)?,
                        next_page: row.get(3)?,
                    })
                },
            )
            .optional()?;
        Ok(row)
    })
}

pub fn advance_scan(db: &Db, pykm: &str, year: i32, next_page: i32, total_page: i32, status: &str, error: Option<&str>) -> Result<()> {
    with(db, |conn| {
        conn.execute(
            "UPDATE scan
             SET next_page = ?1, total_page = ?2, status = ?3, last_error = ?4
             WHERE pykm = ?5 AND year = ?6",
            params![next_page, total_page, status, error, pykm, year],
        )?;
        Ok(())
    })
}

pub fn hold_scan(db: &Db, pykm: &str, year: i32, error: &str) -> Result<()> {
    with(db, |conn| {
        conn.execute(
            "UPDATE scan SET status = 'pending', last_error = ?1 WHERE pykm = ?2 AND year = ?3",
            params![error, pykm, year],
        )?;
        Ok(())
    })
}

pub fn insert_article(db: &Db, href: &str, pykm: &str, year: i32, title: &str) -> Result<bool> {
    let now = now_secs();
    with(db, |conn| {
        conn.execute(
            "INSERT INTO article (href, pykm, year, title, stage, status, updated_at)
             VALUES (?1, ?2, ?3, ?4, 'meta', 'pending', ?5)
             ON CONFLICT (href) DO UPDATE SET
                status = 'pending',
                stage = 'pdf',
                last_error = NULL,
                updated_at = excluded.updated_at
             WHERE article.status = 'skipped' AND article.stage = 'pdf'",
            params![href, pykm, year, title, now],
        )?;
        Ok(conn.changes() > 0)
    })
}

pub fn count_year(db: &Db, pykm: &str, year: i32) -> Result<i64> {
    with(db, |conn| {
        let count: i64 = conn.query_row(
            "SELECT count(*) FROM article WHERE pykm = ?1 AND year = ?2",
            params![pykm, year],
            |row| row.get(0),
        )?;
        Ok(count)
    })
}

pub fn claim_one(db: &Db) -> Result<Option<Article>> {
    let now = now_secs();
    let lease = now + 180;
    with(db, |conn| {
        conn.execute("BEGIN IMMEDIATE", [])?;
        let found = match conn
            .query_row(
                "SELECT href, pykm, coalesce(year, 0), title, coalesce(dbcode, ''), coalesce(filename, ''), stage
                 FROM article
                 WHERE status = 'pending' AND stage IN ('meta', 'pdf', 'clean')
                 ORDER BY CASE stage WHEN 'pdf' THEN 0 WHEN 'meta' THEN 1 ELSE 2 END, updated_at
                 LIMIT 1",
                [],
                |row| {
                    Ok(Article {
                        href: row.get(0)?,
                        pykm: row.get(1)?,
                        year: row.get(2)?,
                        title: row.get(3)?,
                        dbcode: row.get(4)?,
                        filename: row.get(5)?,
                        stage: row.get(6)?,
                    })
                },
            )
            .optional()
        {
            Ok(value) => value,
            Err(err) => {
                let _ = conn.execute("ROLLBACK", []);
                return Err(err.into());
            }
        };
        let Some(article) = found else {
            conn.execute("ROLLBACK", [])?;
            return Ok(None);
        };
        conn.execute(
            "UPDATE article
             SET status = 'running', lease_until = ?1, attempts = attempts + 1, updated_at = ?2
             WHERE href = ?3",
            params![lease, now, article.href],
        )?;
        conn.execute("COMMIT", [])?;
        Ok(Some(article))
    })
}

pub fn claim_mineru(db: &Db, limit: usize) -> Result<Vec<Article>> {
    let now = now_secs();
    let lease = now + 1200;
    with(db, |conn| {
        conn.execute("BEGIN IMMEDIATE", [])?;
        let articles = match (|| -> Result<Vec<Article>> {
            let mut stmt = conn.prepare(
                "SELECT href, pykm, coalesce(year, 0), title, coalesce(dbcode, ''), coalesce(filename, ''), stage
                 FROM article
                 WHERE status = 'pending' AND stage = 'mineru'
                   AND coalesce(filename, '') != '' AND coalesce(dbcode, '') != ''
                 ORDER BY updated_at
                 LIMIT ?1",
            )?;
            let rows = stmt.query_map(params![limit as i64], |row| {
                Ok(Article {
                    href: row.get(0)?,
                    pykm: row.get(1)?,
                    year: row.get(2)?,
                    title: row.get(3)?,
                    dbcode: row.get(4)?,
                    filename: row.get(5)?,
                    stage: row.get(6)?,
                })
            })?;
            let articles = rows.collect::<std::result::Result<Vec<_>, _>>()?;
            drop(stmt);
            Ok(articles)
        })() {
            Ok(articles) => articles,
            Err(err) => {
                let _ = conn.execute("ROLLBACK", []);
                return Err(err);
            }
        };
        if articles.is_empty() {
            conn.execute("ROLLBACK", [])?;
            return Ok(articles);
        }
        for article in &articles {
            conn.execute(
                "UPDATE article
                 SET status = 'running', lease_until = ?1, attempts = attempts + 1, updated_at = ?2
                 WHERE href = ?3",
                params![lease, now, article.href],
            )?;
        }
        conn.execute("COMMIT", [])?;
        Ok(articles)
    })
}

pub fn save_identity(db: &Db, href: &str, dbcode: &str, filename: &str, year: i32, title: &str) -> Result<()> {
    let now = now_secs();
    with(db, |conn| {
        conn.execute(
            "UPDATE article
             SET dbcode = ?1, filename = ?2, year = ?3, title = ?4,
                 stage = 'pdf', status = 'pending', last_error = NULL,
                 lease_until = NULL, updated_at = ?5
             WHERE href = ?6",
            params![dbcode, filename, year, title, now, href],
        )?;
        Ok(())
    })
}

pub fn set_stage(db: &Db, href: &str, stage: &str, status: &str, error: Option<&str>) -> Result<()> {
    let now = now_secs();
    with(db, |conn| {
        conn.execute(
            "UPDATE article
             SET stage = ?1, status = ?2, last_error = ?3, lease_until = NULL, updated_at = ?4
             WHERE href = ?5",
            params![stage, status, error, now, href],
        )?;
        Ok(())
    })
}

pub fn journal_name(db: &Db, pykm: &str) -> Result<String> {
    with(db, |conn| {
        let name = conn
            .query_row(
                "SELECT name FROM subscription WHERE pykm = ?1",
                params![pykm],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .unwrap_or_else(|| pykm.to_string());
        Ok(name)
    })
}

fn with<T>(db: &Db, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
    let conn = db.0.lock().unwrap_or_else(|err| err.into_inner());
    f(&conn)
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn pykm_ok(pykm: &str) -> bool {
    let mut chars = pykm.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_uppercase()
        && (2..=32).contains(&pykm.len())
        && chars.all(|ch| ch.is_ascii_uppercase() || ch.is_ascii_digit() || ch == '_')
}
