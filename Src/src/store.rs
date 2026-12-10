use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{params, Connection, OptionalExtension};

use crate::error::{Error, Result};
use crate::paths;

pub const ST_QUEUE: &str = "排队";
pub const ST_DONE: &str = "完成";
pub const ST_FAIL: &str = "失败";
pub const ST_NOPDF: &str = "无PDF";

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Meta,
    Pdf,
    Convert,
    Index,
}

impl Stage {
    pub fn key(self) -> &'static str {
        match self {
            Stage::Meta => "meta",
            Stage::Pdf => "pdf",
            Stage::Convert => "convert",
            Stage::Index => "idx",
        }
    }

    pub fn column(self) -> &'static str {
        self.key()
    }

    pub fn error_column(self) -> &'static str {
        match self {
            Stage::Meta => "meta_error",
            Stage::Pdf => "pdf_error",
            Stage::Convert => "convert_error",
            Stage::Index => "idx_error",
        }
    }

    pub fn pause_key(self) -> &'static str {
        match self {
            Stage::Meta => "pause_meta",
            Stage::Pdf => "pause_pdf",
            Stage::Convert => "pause_convert",
            Stage::Index => "pause_idx",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Stage::Meta => "元数据",
            Stage::Pdf => "PDF",
            Stage::Convert => "转换",
            Stage::Index => "索引",
        }
    }
}

#[derive(Clone)]
pub struct Db(Arc<Mutex<Connection>>);

#[derive(Clone)]
pub struct JournalRow {
    pub navi_url: String,
    pub pykm: String,
    pub name: String,
    pub total: i64,
    pub stored: i64,
    pub failed: i64,
    pub years: Vec<YearStat>,
    pub note: String,
}

#[derive(Clone)]
pub struct YearStat {
    pub year: i32,
    pub papers: i64,
    pub meta_done: i64,
    pub pdf_done: i64,
    pub nopdf: i64,
    pub convert_done: i64,
    pub index_done: i64,
}

pub struct AddOutcome {
    pub restored: bool,
    pub name: String,
}

#[derive(Clone, Copy, Default)]
pub struct StageTotals {
    pub queued: i64,
    pub done: i64,
    pub failed: i64,
}

#[derive(Clone)]
pub struct Totals {
    pub papers: i64,
    pub meta: StageTotals,
    pub pdf: StageTotals,
    pub convert: StageTotals,
    pub index: StageTotals,
    pub pdf_none: i64,
}

pub struct FailItem {
    pub paper_id: String,
    pub title: String,
    pub error: String,
}

#[derive(Clone)]
pub struct QueueItem {
    pub year: i32,
    pub issue: String,
    pub title: String,
    pub error: String,
    pub busy: bool,
    pub state: String,
}

#[derive(Clone)]
pub struct PaperJob {
    pub pykm: String,
    pub name: String,
    pub paper_id: String,
    pub year: i32,
    pub issue: String,
    pub title: String,
    pub href: String,
    pub dbcode: String,
    pub state: String,
}

pub struct Finish {
    pub state: String,
    pub error: String,
    pub title: Option<String>,
    pub year: Option<i32>,
    pub issue: Option<String>,
    pub dbcode: Option<String>,
    pub href: Option<String>,
}

pub enum QueueKind {
    Meta,
    Pdf,
    Convert,
    Index,
}

pub struct ListedPaper {
    pub paper_id: String,
    pub year: i32,
    pub issue: String,
    pub title: String,
    pub href: String,
    pub dbcode: String,
}

pub fn open() -> Result<Db> {
    let conn = Connection::open(paths::meta_db())?;
    conn.busy_timeout(std::time::Duration::from_secs(20))?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "FULL")?;
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS app (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS journals (
            navi_url TEXT PRIMARY KEY,
            pykm TEXT,
            name TEXT NOT NULL DEFAULT '',
            updated_at INTEGER NOT NULL
        );
        CREATE UNIQUE INDEX IF NOT EXISTS journals_pykm
            ON journals(pykm) WHERE pykm IS NOT NULL AND pykm != '';
        INSERT INTO app (key, value) VALUES ('pause_meta', '1') ON CONFLICT (key) DO NOTHING;
        INSERT INTO app (key, value) VALUES ('pause_pdf', '1') ON CONFLICT (key) DO NOTHING;
        INSERT INTO app (key, value) VALUES ('pause_convert', '1') ON CONFLICT (key) DO NOTHING;
        INSERT INTO app (key, value) VALUES ('pause_idx', '1') ON CONFLICT (key) DO NOTHING;
        CREATE TABLE IF NOT EXISTS plan_years (
            navi_url TEXT NOT NULL,
            year INTEGER NOT NULL,
            PRIMARY KEY (navi_url, year)
        );
        ",
    )?;
    ensure_hidden(&conn)?;
    ensure_note(&conn)?;
    drop_legacy_queues(&conn)?;
    Ok(Db(Arc::new(Mutex::new(conn))))
}

fn drop_legacy_queues(conn: &Connection) -> Result<()> {
    for name in paper_tables(conn)? {
        if column_exists(conn, &name, "sync")? || !column_exists(conn, &name, "idx")? {
            conn.execute(&format!("DROP TABLE {name}"), [])?;
            crate::logbuf::line(format!("已丢弃旧队列 {name}"));
        }
    }
    Ok(())
}

fn column_exists(conn: &Connection, table: &str, column: &str) -> Result<bool> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let names = stmt.query_map([], |row| row.get::<_, String>(1))?;
    for name in names {
        if name? == column {
            return Ok(true);
        }
    }
    Ok(false)
}

fn ensure_hidden(conn: &Connection) -> Result<()> {
    let mut stmt = conn.prepare("PRAGMA table_info(journals)")?;
    let names = stmt.query_map([], |row| row.get::<_, String>(1))?;
    for name in names {
        if name? == "hidden" {
            return Ok(());
        }
    }
    conn.execute(
        "ALTER TABLE journals ADD COLUMN hidden INTEGER NOT NULL DEFAULT 0",
        [],
    )?;
    Ok(())
}

fn ensure_note(conn: &Connection) -> Result<()> {
    let mut stmt = conn.prepare("PRAGMA table_info(journals)")?;
    let names = stmt.query_map([], |row| row.get::<_, String>(1))?;
    for name in names {
        if name? == "note" {
            return Ok(());
        }
    }
    conn.execute("ALTER TABLE journals ADD COLUMN note TEXT NOT NULL DEFAULT ''", [])?;
    Ok(())
}

pub fn recover(db: &Db) -> Result<()> {
    let resumed = with(db, |conn| {
        let mut resumed = 0usize;
        for name in paper_tables(conn)? {
            resumed += conn.execute(&format!("UPDATE {name} SET busy = '' WHERE busy != ''"), [])?;
        }
        Ok(resumed)
    })?;
    if resumed > 0 {
        crate::logbuf::line(format!("崩溃恢复, 放回 {resumed} 个中断任务"));
    }
    Ok(())
}

pub fn stage_paused(db: &Db, stage: Stage) -> Result<bool> {
    with(db, |conn| {
        let value: String = conn
            .query_row(
                "SELECT value FROM app WHERE key = ?1",
                [stage.pause_key()],
                |row| row.get(0),
            )
            .unwrap_or_else(|_| "1".to_string());
        Ok(value != "0")
    })
}

pub fn set_stage_paused(db: &Db, stage: Stage, paused: bool) -> Result<()> {
    let value = if paused { "1" } else { "0" };
    with(db, |conn| {
        conn.execute(
            "INSERT INTO app (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![stage.pause_key(), value],
        )?;
        Ok(())
    })
}

pub fn add_journal(db: &Db, navi_url: &str) -> Result<AddOutcome> {
    let navi_url = navi_url.trim();
    if !navi_url.contains("cnki.net") {
        return Err(Error::msg("需要知网期刊导航链接"));
    }
    with(db, |conn| {
        let existing: Option<(i64, String)> = conn
            .query_row(
                "SELECT hidden, name FROM journals WHERE navi_url = ?1",
                [navi_url],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if let Some((hidden, name)) = existing {
            if hidden == 0 {
                return Ok(AddOutcome { restored: false, name });
            }
            conn.execute(
                "UPDATE journals SET hidden = 0, updated_at = ?1 WHERE navi_url = ?2",
                params![now(), navi_url],
            )?;
            return Ok(AddOutcome { restored: true, name });
        }
        conn.execute(
            "INSERT INTO journals (navi_url, pykm, name, updated_at, hidden) VALUES (?1, NULL, '', ?2, 0)",
            params![navi_url, now()],
        )?;
        Ok(AddOutcome {
            restored: false,
            name: String::new(),
        })
    })
}

pub fn delete_journal(db: &Db, navi_url: &str) -> Result<()> {
    with(db, |conn| {
        conn.execute(
            "UPDATE journals SET hidden = 1 WHERE navi_url = ?1",
            [navi_url],
        )?;
        Ok(())
    })
}

pub fn journals(db: &Db) -> Result<Vec<JournalRow>> {
    with(db, |conn| {
        let mut stmt = conn.prepare(
            "SELECT navi_url, coalesce(pykm, ''), name, coalesce(note, '') FROM journals
             WHERE hidden = 0
             ORDER BY updated_at DESC, navi_url",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?;
        let mut listed = Vec::new();
        for row in rows {
            listed.push(row?);
        }
        drop(stmt);
        let mut out = Vec::new();
        for (navi_url, pykm, name, note) in listed {
            let (total, stored, failed) = counts(conn, &pykm)?;
            let years = listed_years(conn, &navi_url, &pykm)?;
            out.push(JournalRow {
                navi_url,
                pykm,
                name,
                total,
                stored,
                failed,
                years,
                note,
            });
        }
        Ok(out)
    })
}

pub fn queue(db: &Db, kind: QueueKind) -> Result<(i64, Vec<QueueItem>)> {
    let stage = kind.stage();
    let column = stage.column();
    let error = stage.error_column();
    let filter = format!("{column} IN ('{ST_QUEUE}', '{ST_FAIL}') OR busy = '{column}'");
    with(db, |conn| {
        let mut total = 0i64;
        let mut items = Vec::new();
        for name in visible_tables(conn)? {
            let count: i64 =
                conn.query_row(&format!("SELECT count(*) FROM {name} WHERE {filter}"), [], |row| row.get(0))?;
            total += count;
            let mut stmt = conn.prepare(&format!(
                "SELECT year, issue, title, {error}, busy, {column} FROM {name}
                 WHERE {filter}
                 ORDER BY year DESC, paper_id DESC
                 LIMIT 40"
            ))?;
            let rows = stmt.query_map([], |row| {
                let busy: String = row.get(4)?;
                Ok(QueueItem {
                    year: row.get(0)?,
                    issue: row.get(1)?,
                    title: row.get(2)?,
                    error: row.get(3)?,
                    busy: !busy.is_empty(),
                    state: row.get(5)?,
                })
            })?;
            for row in rows {
                items.push(row?);
            }
        }
        items.sort_by(|a, b| b.year.cmp(&a.year).then_with(|| b.issue.cmp(&a.issue)));
        items.truncate(40);
        Ok((total, items))
    })
}

impl QueueKind {
    fn stage(self) -> Stage {
        match self {
            QueueKind::Meta => Stage::Meta,
            QueueKind::Pdf => Stage::Pdf,
            QueueKind::Convert => Stage::Convert,
            QueueKind::Index => Stage::Index,
        }
    }
}

pub fn totals(db: &Db) -> Result<Totals> {
    with(db, |conn| {
        let mut totals = Totals {
            papers: 0,
            meta: StageTotals::default(),
            pdf: StageTotals::default(),
            convert: StageTotals::default(),
            index: StageTotals::default(),
            pdf_none: 0,
        };
        for name in visible_tables(conn)? {
            let row = conn.query_row(
                &format!(
                    "SELECT count(*),
                            count(CASE WHEN meta = '{ST_QUEUE}' THEN 1 END),
                            count(CASE WHEN meta = '{ST_DONE}' THEN 1 END),
                            count(CASE WHEN meta = '{ST_FAIL}' THEN 1 END),
                            count(CASE WHEN pdf = '{ST_QUEUE}' THEN 1 END),
                            count(CASE WHEN pdf = '{ST_DONE}' THEN 1 END),
                            count(CASE WHEN pdf = '{ST_FAIL}' THEN 1 END),
                            count(CASE WHEN pdf = '{ST_NOPDF}' THEN 1 END),
                            count(CASE WHEN convert = '{ST_QUEUE}' THEN 1 END),
                            count(CASE WHEN convert = '{ST_DONE}' THEN 1 END),
                            count(CASE WHEN convert = '{ST_FAIL}' THEN 1 END),
                            count(CASE WHEN idx = '{ST_QUEUE}' THEN 1 END),
                            count(CASE WHEN idx = '{ST_DONE}' THEN 1 END),
                            count(CASE WHEN idx = '{ST_FAIL}' THEN 1 END)
                     FROM {name}"
                ),
                [],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, i64>(4)?,
                        row.get::<_, i64>(5)?,
                        row.get::<_, i64>(6)?,
                        row.get::<_, i64>(7)?,
                        row.get::<_, i64>(8)?,
                        row.get::<_, i64>(9)?,
                        row.get::<_, i64>(10)?,
                        row.get::<_, i64>(11)?,
                        row.get::<_, i64>(12)?,
                        row.get::<_, i64>(13)?,
                    ))
                },
            )?;
            totals.papers += row.0;
            totals.meta.queued += row.1;
            totals.meta.done += row.2;
            totals.meta.failed += row.3;
            totals.pdf.queued += row.4;
            totals.pdf.done += row.5;
            totals.pdf.failed += row.6;
            totals.pdf_none += row.7;
            totals.convert.queued += row.8;
            totals.convert.done += row.9;
            totals.convert.failed += row.10;
            totals.index.queued += row.11;
            totals.index.done += row.12;
            totals.index.failed += row.13;
        }
        Ok(totals)
    })
}

pub fn recent_failures(db: &Db, limit: usize) -> Result<Vec<FailItem>> {
    with(db, |conn| {
        let mut items = Vec::new();
        for name in visible_tables(conn)? {
            let mut stmt = conn.prepare(&format!(
                "SELECT paper_id, title,
                        CASE
                            WHEN meta_error != '' THEN meta_error
                            WHEN pdf_error != '' THEN pdf_error
                            WHEN convert_error != '' THEN convert_error
                            ELSE idx_error
                        END
                 FROM {name}
                 WHERE meta_error != '' OR pdf_error != '' OR convert_error != '' OR idx_error != ''
                 ORDER BY rowid DESC
                 LIMIT ?1"
            ))?;
            let rows = stmt.query_map(params![limit as i64], |row| {
                Ok(FailItem {
                    paper_id: row.get(0)?,
                    title: row.get(1)?,
                    error: row.get(2)?,
                })
            })?;
            for row in rows {
                items.push(row?);
            }
        }
        items.truncate(limit);
        Ok(items)
    })
}

pub fn filled_issues(db: &Db, navi_url: &str, from_year: i32, to_year: i32) -> Result<HashSet<(i32, String)>> {
    with(db, |conn| {
        let pykm: Option<String> = conn
            .query_row(
                "SELECT coalesce(pykm, '') FROM journals WHERE navi_url = ?1",
                [navi_url],
                |row| row.get(0),
            )
            .optional()?;
        let mut found = HashSet::new();
        let Some(pykm) = pykm.filter(|item| !item.is_empty()) else {
            return Ok(found);
        };
        let table = table_name(&pykm)?;
        if !table_exists(conn, &table)? {
            return Ok(found);
        }
        let mut stmt = conn.prepare(&format!(
            "SELECT year, issue FROM {table} WHERE year BETWEEN ?1 AND ?2 AND issue != '' GROUP BY year, issue"
        ))?;
        let rows = stmt.query_map(params![from_year, to_year], |row| {
            Ok((row.get::<_, i32>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (year, issue) = row?;
            if year <= 0 || issue.is_empty() {
                continue;
            }
            if let Ok(number) = issue.parse::<i32>() {
                found.insert((year, number.to_string()));
                found.insert((year, format!("{number:02}")));
            }
            found.insert((year, issue));
        }
        Ok(found)
    })
}

pub fn latest_issues(db: &Db, navi_url: &str, from_year: i32, to_year: i32) -> Result<HashMap<i32, String>> {
    with(db, |conn| {
        let pykm: Option<String> = conn
            .query_row(
                "SELECT coalesce(pykm, '') FROM journals WHERE navi_url = ?1",
                [navi_url],
                |row| row.get(0),
            )
            .optional()?;
        let mut found = HashMap::new();
        let Some(pykm) = pykm.filter(|item| !item.is_empty()) else {
            return Ok(found);
        };
        let table = table_name(&pykm)?;
        if !table_exists(conn, &table)? {
            return Ok(found);
        }
        let mut stmt = conn.prepare(&format!(
            "SELECT year, max(issue) FROM {table} WHERE year BETWEEN ?1 AND ?2 AND issue != '' GROUP BY year"
        ))?;
        let rows = stmt.query_map(params![from_year, to_year], |row| {
            Ok((row.get::<_, i32>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (year, issue) = row?;
            if year > 0 && !issue.is_empty() {
                found.insert(year, issue);
            }
        }
        Ok(found)
    })
}

pub fn remember_years(db: &Db, navi_url: &str, years: &[i32]) -> Result<()> {
    with(db, |conn| {
        for year in years {
            if !(1900..=2100).contains(year) {
                continue;
            }
            conn.execute(
                "INSERT OR IGNORE INTO plan_years (navi_url, year) VALUES (?1, ?2)",
                params![navi_url, year],
            )?;
        }
        Ok(())
    })
}

pub fn set_note(db: &Db, navi_url: &str, note: &str) -> Result<()> {
    with(db, |conn| {
        conn.execute(
            "UPDATE journals SET note = ?1 WHERE navi_url = ?2",
            params![note, navi_url],
        )?;
        Ok(())
    })
}

pub fn bind_journal(db: &Db, navi_url: &str, pykm: &str, name: &str) -> Result<()> {
    let pykm = check_pykm(pykm)?;
    let name = name.trim();
    with(db, |conn| {
        let current: Option<String> = conn
            .query_row(
                "SELECT coalesce(pykm, '') FROM journals WHERE navi_url = ?1",
                [navi_url],
                |row| row.get(0),
            )
            .optional()?;
        let Some(current) = current else {
            return Err(Error::msg("请先添加期刊链接"));
        };
        if current.is_empty() {
            let taken: i64 = conn.query_row(
                "SELECT count(*) FROM journals WHERE pykm = ?1",
                [&pykm],
                |row| row.get(0),
            )?;
            if taken > 0 {
                return Err(Error::msg(format!("{pykm} 已经绑定在别的期刊链接上")));
            }
        } else if current != pykm {
            return Err(Error::msg(format!("这个链接已经绑定 {current}, 这次解析到 {pykm}")));
        }
        conn.execute(
            "UPDATE journals SET pykm = ?1, name = CASE WHEN ?2 = '' THEN name ELSE ?2 END, updated_at = ?3
             WHERE navi_url = ?4",
            params![pykm, name, now(), navi_url],
        )?;
        create_paper_table(conn, &pykm)?;
        Ok(())
    })
}

pub fn upsert_papers(db: &Db, pykm: &str, papers: &[ListedPaper]) -> Result<i64> {
    let table = table_name(pykm)?;
    with(db, |conn| {
        create_paper_table(conn, pykm)?;
        let before = table_count(conn, &table)?;
        conn.execute_batch("BEGIN IMMEDIATE")?;
        let inserted = (|| -> Result<()> {
            for paper in papers {
                conn.execute(
                    &format!(
                        "INSERT INTO {table} (paper_id, year, issue, title, href, dbcode)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                         ON CONFLICT(paper_id) DO UPDATE SET
                            year = excluded.year,
                            issue = excluded.issue,
                            title = excluded.title,
                            href = excluded.href,
                            dbcode = excluded.dbcode"
                    ),
                    params![
                        paper.paper_id,
                        paper.year,
                        paper.issue,
                        paper.title,
                        paper.href,
                        paper.dbcode
                    ],
                )?;
            }
            Ok(())
        })();
        if inserted.is_ok() {
            conn.execute_batch("COMMIT")?;
        } else {
            let _ = conn.execute_batch("ROLLBACK");
            inserted?;
        }
        let after = table_count(conn, &table)?;
        Ok(after - before)
    })
}

pub fn enqueue(db: &Db, stage: Stage, pykm: Option<&str>, years: &[i32]) -> Result<i64> {
    let years: Vec<i32> = years.iter().copied().filter(|year| *year > 0).collect();
    let year_sql = if years.is_empty() {
        String::new()
    } else {
        format!(
            " AND year IN ({})",
            years.iter().map(|year| year.to_string()).collect::<Vec<_>>().join(", ")
        )
    };
    let column = stage.column();
    let error = stage.error_column();
    let ready = match stage {
        Stage::Meta => format!("{column} IN ('', '{ST_FAIL}')"),
        Stage::Pdf => format!("meta = '{ST_DONE}' AND {column} IN ('', '{ST_FAIL}')"),
        Stage::Convert => format!("pdf = '{ST_DONE}' AND {column} IN ('', '{ST_FAIL}')"),
        Stage::Index => format!("convert = '{ST_DONE}' AND {column} IN ('', '{ST_FAIL}')"),
    };
    with(db, |conn| {
        let mut changed = 0i64;
        let tables = match pykm {
            Some(code) => vec![table_name(code)?],
            None => visible_tables(conn)?,
        };
        for table in tables {
            if !table_exists(conn, &table)? {
                continue;
            }
            changed += conn.execute(
                &format!(
                    "UPDATE {table} SET {column} = '{ST_QUEUE}', {error} = ''
                     WHERE busy = '' AND {ready}{year_sql}"
                ),
                [],
            )? as i64;
        }
        Ok(changed)
    })
}

pub fn claim(db: &Db, stage: Stage) -> Result<Option<PaperJob>> {
    let conn = lock(db)?;
    conn.execute_batch("BEGIN IMMEDIATE")?;
    let result = claim_one_stage(&conn, stage);
    if result.is_ok() {
        conn.execute_batch("COMMIT")?;
    } else {
        let _ = conn.execute_batch("ROLLBACK");
    }
    result
}

pub fn complete(db: &Db, pykm: &str, paper_id: &str, stage: Stage, finish: &Finish) -> Result<()> {
    let table = table_name(pykm)?;
    let column = stage.column();
    let error = stage.error_column();
    with(db, |conn| {
        conn.execute(
            &format!(
                "UPDATE {table} SET
                    {column} = ?1,
                    {error} = ?2,
                    busy = '',
                    title = coalesce(?3, title),
                    year = coalesce(?4, year),
                    issue = coalesce(?5, issue),
                    dbcode = coalesce(?6, dbcode),
                    href = coalesce(?7, href)
                 WHERE paper_id = ?8"
            ),
            params![
                finish.state,
                finish.error,
                finish.title,
                finish.year,
                finish.issue,
                finish.dbcode,
                finish.href,
                paper_id
            ],
        )?;
        Ok(())
    })
}

pub fn fail(db: &Db, pykm: &str, paper_id: &str, stage: Stage, error: &str) -> Result<()> {
    let table = table_name(pykm)?;
    let error = clip_err(error);
    let column = stage.column();
    let error_column = stage.error_column();
    with(db, |conn| {
        conn.execute(
            &format!(
                "UPDATE {table} SET busy = '', {column} = '{ST_FAIL}', {error_column} = ?2 WHERE paper_id = ?1"
            ),
            params![paper_id, error],
        )?;
        Ok(())
    })
}

pub fn release(db: &Db, pykm: &str, paper_id: &str) -> Result<()> {
    let table = table_name(pykm)?;
    with(db, |conn| {
        conn.execute(&format!("UPDATE {table} SET busy = '' WHERE paper_id = ?1"), [paper_id])?;
        Ok(())
    })
}

pub fn retry_stage(db: &Db, stage: Stage) -> Result<()> {
    let column = stage.column();
    let error = stage.error_column();
    let extra = if stage == Stage::Pdf {
        format!(" OR {column} = '{ST_NOPDF}'")
    } else {
        String::new()
    };
    with(db, |conn| {
        for name in visible_tables(conn)? {
            conn.execute(
                &format!(
                    "UPDATE {name} SET {column} = '{ST_QUEUE}', {error} = '', busy = ''
                     WHERE {column} = '{ST_FAIL}'{extra}"
                ),
                [],
            )?;
        }
        Ok(())
    })
}

fn claim_one_stage(conn: &Connection, stage: Stage) -> Result<Option<PaperJob>> {
    let column = stage.column();
    for (pykm, name) in journal_keys(conn)? {
        let table = table_name(&pykm)?;
        if !table_exists(conn, &table)? {
            continue;
        }
        let found = {
            let mut stmt = conn.prepare(&format!(
                "SELECT paper_id, year, issue, title, href, dbcode, {column} FROM {table}
                 WHERE {column} = '{ST_QUEUE}' AND busy = ''
                 ORDER BY year DESC, paper_id DESC
                 LIMIT 1"
            ))?;
            let mut rows = stmt.query([])?;
            if let Some(row) = rows.next()? {
                Some(PaperJob {
                    pykm: pykm.clone(),
                    name: if name.is_empty() { pykm.clone() } else { name },
                    paper_id: row.get(0)?,
                    year: row.get(1)?,
                    issue: row.get(2)?,
                    title: row.get(3)?,
                    href: row.get(4)?,
                    dbcode: row.get(5)?,
                    state: row.get(6)?,
                })
            } else {
                None
            }
        };
        if let Some(job) = found.clone() {
            conn.execute(
                &format!("UPDATE {table} SET busy = '{column}' WHERE paper_id = ?1"),
                [&job.paper_id],
            )?;
            return Ok(Some(job));
        }
    }
    Ok(None)
}

fn journal_keys(conn: &Connection) -> Result<Vec<(String, String)>> {
    let mut stmt = conn.prepare(
        "SELECT pykm, name FROM journals
         WHERE pykm IS NOT NULL AND pykm != '' AND hidden = 0
         ORDER BY updated_at DESC",
    )?;
    let rows = stmt.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

fn counts(conn: &Connection, pykm: &str) -> Result<(i64, i64, i64)> {
    if pykm.is_empty() {
        return Ok((0, 0, 0));
    }
    let table = table_name(pykm)?;
    if !table_exists(conn, &table)? {
        return Ok((0, 0, 0));
    }
    let row = conn.query_row(
        &format!(
            "SELECT count(*),
                    count(CASE WHEN idx = '{ST_DONE}' THEN 1 END),
                    count(CASE WHEN meta_error != '' OR pdf_error != '' OR convert_error != '' OR idx_error != '' THEN 1 END)
             FROM {table}"
        ),
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    Ok(row)
}

fn listed_years(conn: &Connection, navi_url: &str, pykm: &str) -> Result<Vec<YearStat>> {
    let mut years = year_stats(conn, pykm)?;
    let mut stmt = conn.prepare("SELECT year FROM plan_years WHERE navi_url = ?1")?;
    let rows = stmt.query_map([navi_url], |row| row.get::<_, i32>(0))?;
    for row in rows {
        let year = row?;
        if years.iter().any(|item| item.year == year) {
            continue;
        }
        years.push(YearStat {
            year,
            papers: 0,
            meta_done: 0,
            pdf_done: 0,
            nopdf: 0,
            convert_done: 0,
            index_done: 0,
        });
    }
    years.sort_by(|left, right| right.year.cmp(&left.year));
    Ok(years)
}

fn year_stats(conn: &Connection, pykm: &str) -> Result<Vec<YearStat>> {
    if pykm.is_empty() {
        return Ok(Vec::new());
    }
    let table = table_name(pykm)?;
    if !table_exists(conn, &table)? {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare(&format!(
        "SELECT year, count(*),
                count(CASE WHEN meta = '{ST_DONE}' THEN 1 END),
                count(CASE WHEN pdf = '{ST_DONE}' THEN 1 END),
                count(CASE WHEN pdf = '{ST_NOPDF}' THEN 1 END),
                count(CASE WHEN convert = '{ST_DONE}' THEN 1 END),
                count(CASE WHEN idx = '{ST_DONE}' THEN 1 END)
         FROM {table}
         WHERE year > 0
         GROUP BY year
         ORDER BY year DESC"
    ))?;
    let rows = stmt.query_map([], |row| {
        Ok(YearStat {
            year: row.get(0)?,
            papers: row.get(1)?,
            meta_done: row.get(2)?,
            pdf_done: row.get(3)?,
            nopdf: row.get(4)?,
            convert_done: row.get(5)?,
            index_done: row.get(6)?,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

fn visible_tables(conn: &Connection) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for (pykm, _) in journal_keys(conn)? {
        let table = table_name(&pykm)?;
        if table_exists(conn, &table)? {
            out.push(table);
        }
    }
    Ok(out)
}

fn create_paper_table(conn: &Connection, pykm: &str) -> Result<()> {
    let table = table_name(pykm)?;
    conn.execute_batch(&format!(
        "CREATE TABLE IF NOT EXISTS {table} (
            paper_id TEXT PRIMARY KEY,
            year INTEGER NOT NULL,
            issue TEXT NOT NULL,
            title TEXT NOT NULL,
            href TEXT NOT NULL,
            dbcode TEXT NOT NULL,
            meta TEXT NOT NULL DEFAULT '',
            pdf TEXT NOT NULL DEFAULT '',
            convert TEXT NOT NULL DEFAULT '',
            idx TEXT NOT NULL DEFAULT '',
            meta_error TEXT NOT NULL DEFAULT '',
            pdf_error TEXT NOT NULL DEFAULT '',
            convert_error TEXT NOT NULL DEFAULT '',
            idx_error TEXT NOT NULL DEFAULT '',
            busy TEXT NOT NULL DEFAULT ''
         );
         CREATE INDEX IF NOT EXISTS idx_{table}_meta ON {table} (meta, busy);
         CREATE INDEX IF NOT EXISTS idx_{table}_pdf ON {table} (pdf, busy);
         CREATE INDEX IF NOT EXISTS idx_{table}_convert ON {table} (convert, busy);
         CREATE INDEX IF NOT EXISTS idx_{table}_idx ON {table} (idx, busy);"
    ))?;
    Ok(())
}

fn paper_tables(conn: &Connection) -> Result<Vec<String>> {
    let mut stmt = conn.prepare("SELECT name FROM sqlite_master WHERE type = 'table'")?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
    let mut out = Vec::new();
    for row in rows {
        let name = row?;
        if name.starts_with("j_") && name.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_') {
            out.push(name);
        }
    }
    Ok(out)
}

fn table_exists(conn: &Connection, name: &str) -> Result<bool> {
    let count: i64 = conn.query_row(
        "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
        [name],
        |row| row.get(0),
    )?;
    Ok(count > 0)
}

fn table_count(conn: &Connection, table: &str) -> Result<i64> {
    let count = conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |row| row.get(0))?;
    Ok(count)
}

fn table_name(pykm: &str) -> Result<String> {
    Ok(format!("j_{}", check_pykm(pykm)?))
}

fn check_pykm(pykm: &str) -> Result<String> {
    let pykm = pykm.trim().to_ascii_uppercase();
    let ok = (2..=32).contains(&pykm.len())
        && pykm.chars().next().is_some_and(|ch| ch.is_ascii_alphabetic())
        && pykm.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_');
    if !ok {
        return Err(Error::msg(format!("期刊代码无效: {pykm}")));
    }
    Ok(pykm)
}

fn with<T>(db: &Db, op: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
    let conn = lock(db)?;
    op(&conn)
}

fn lock(db: &Db) -> Result<std::sync::MutexGuard<'_, Connection>> {
    db.0.lock().map_err(|_| Error::msg("Meta.db 锁中断"))
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|item| i64::try_from(item.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

fn clip_err(text: &str) -> String {
    let mut out: String = text.chars().take(240).collect();
    if text.chars().count() > 240 {
        out.push_str("...");
    }
    out
}
