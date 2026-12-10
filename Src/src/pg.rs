use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio_postgres::Client;

use crate::error::{Error, Result};
use crate::logbuf;
use crate::paper::PaperInfo;
use crate::paths;

const SCHEMA_VERSION: i32 = 3;

pub struct Pg {
    client: Client,
}

#[derive(Serialize, Deserialize)]
struct Snap {
    title: String,
    authors: Vec<String>,
    keywords: Vec<String>,
    #[serde(default)]
    abstract_text: String,
    #[serde(default)]
    year: i32,
    #[serde(default)]
    online_first: bool,
    #[serde(default)]
    journal: String,
    #[serde(default)]
    volume: String,
    #[serde(default)]
    issue: String,
    #[serde(default)]
    pages: String,
    #[serde(default)]
    doi: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    filename: String,
    #[serde(default)]
    dbcode: String,
    #[serde(default)]
    affiliations: Vec<String>,
    #[serde(default)]
    funds: Vec<String>,
    #[serde(default)]
    classifications: Vec<String>,
    #[serde(default)]
    corresponding: Vec<String>,
}

impl Pg {
    pub async fn connect(url: &str) -> Result<Self> {
        let mut config = url
            .parse::<tokio_postgres::Config>()
            .map_err(|err| Error::msg(format!("PostgreSQL 地址无效: {err}")))?;
        config.keepalives(true);
        config.keepalives_idle(Duration::from_secs(30));
        let (client, connection) = config
            .connect(tokio_postgres::NoTls)
            .await
            .map_err(|err| Error::msg(format!("连接 PostgreSQL 失败: {err}")))?;
        tokio::spawn(async move {
            if let Err(err) = connection.await {
                logbuf::line(format!("PostgreSQL 连接中断: {err}"));
            }
        });
        Ok(Self { client })
    }


    pub async fn ping(&self) -> Result<String> {
        let name: String = self.client.query_one("SELECT current_database()::text", &[]).await?.get(0);
        let version = self.version().await?;
        if version != SCHEMA_VERSION {
            return Err(Error::msg("数据库结构不是当前版本"));
        }
        Ok(name)
    }

    pub async fn install(&self) -> Result<bool> {
        let version = self.version().await?;
        if version == SCHEMA_VERSION {
            return Ok(false);
        }
        let present: bool = self
            .client
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM pg_extension WHERE extname = 'vector')",
                &[],
            )
            .await?
            .get(0);
        if !present {
            self.client
                .batch_execute("CREATE EXTENSION vector")
                .await
                .map_err(|err| {
                    Error::msg(format!(
                        "PostgreSQL 没有 vector 扩展. 请用超级用户执行 CREATE EXTENSION vector: {err}"
                    ))
                })?;
        }
        self.client
            .batch_execute(INSTALL_SQL)
            .await
            .map_err(|err| Error::msg(format!("重建数据库失败: {err}")))?;
        logbuf::line("已清空 cnki 库, 使用 schema 3");
        Ok(true)
    }

    pub async fn save_metadata(&mut self, pykm: &str, journal: &str, info: &PaperInfo) -> Result<()> {
        let source = if info.journal.trim().is_empty() {
            journal.to_string()
        } else {
            info.journal.trim().to_string()
        };
        let year = (info.year > 0).then_some(info.year);
        let rel = paths::paper_rel(pykm, info.year, &info.issue, &info.filename);
        let tx = self.client.transaction().await?;
        tx.execute(
            "INSERT INTO journals (pykm, name) VALUES ($1, $2)
             ON CONFLICT (pykm) DO UPDATE SET name = EXCLUDED.name, updated_at = now()",
            &[&pykm, &source],
        )
        .await?;
        tx.execute(
            "INSERT INTO papers (
                pykm, paper_id, dbcode, title, source_name, year, online_first,
                volume, issue, pages, doi, url, abstract, keywords, funds, classifications,
                authors, corresponding, affiliations, relpath
             ) VALUES (
                $1, $2, $3, $4, $5, $6, $7,
                $8, $9, $10, $11, $12, $13, $14, $15, $16,
                $17, $18, $19, $20
             )
             ON CONFLICT (pykm, paper_id) DO UPDATE SET
                dbcode = EXCLUDED.dbcode,
                title = EXCLUDED.title,
                source_name = EXCLUDED.source_name,
                year = EXCLUDED.year,
                online_first = EXCLUDED.online_first,
                volume = EXCLUDED.volume,
                issue = EXCLUDED.issue,
                pages = EXCLUDED.pages,
                doi = EXCLUDED.doi,
                url = EXCLUDED.url,
                abstract = EXCLUDED.abstract,
                keywords = EXCLUDED.keywords,
                funds = EXCLUDED.funds,
                classifications = EXCLUDED.classifications,
                authors = EXCLUDED.authors,
                corresponding = EXCLUDED.corresponding,
                affiliations = EXCLUDED.affiliations,
                relpath = EXCLUDED.relpath,
                updated_at = now()",
            &[
                &pykm,
                &info.filename,
                &info.dbcode,
                &info.title,
                &source,
                &year,
                &info.online_first,
                &blank_owned(&info.volume),
                &blank_owned(&info.issue),
                &blank_owned(&info.pages),
                &blank_owned(&info.doi),
                &blank_owned(&info.url),
                &blank_owned(&info.abstract_text),
                &info.keywords,
                &info.funds,
                &info.classifications,
                &info.authors,
                &info.corresponding,
                &info.affiliations,
                &rel,
            ],
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn version(&self) -> Result<i32> {
        let row = self
            .client
            .query_one("SELECT to_regclass('public.schema_meta')::text", &[])
            .await?;
        let name: Option<String> = row.get(0);
        if name.is_none() {
            return Ok(0);
        }
        let row = self
            .client
            .query_one("SELECT coalesce((SELECT version FROM schema_meta LIMIT 1), 0)", &[])
            .await?;
        Ok(row.get(0))
    }

    pub fn client(&self) -> &Client {
        &self.client
    }

    pub fn client_mut(&mut self) -> &mut Client {
        &mut self.client
    }
}

pub fn load_snapshot(pykm: &str, year: i32, issue: &str, paper_id: &str) -> Result<Option<PaperInfo>> {
    let path = snap_path(pykm, year, issue, paper_id)?;
    if !path.is_file() {
        return Ok(None);
    }
    let text = std::fs::read_to_string(&path)?;
    let snap: Snap = match serde_json::from_str(&text) {
        Ok(snap) => snap,
        Err(err) => {
            logbuf::line(format!("本地题录无法读取 {paper_id}: {err}"));
            return Ok(None);
        }
    };
    if snap.title.trim().is_empty() {
        return Ok(None);
    }
    let mut info = PaperInfo::blank();
    info.title = snap.title;
    info.authors = snap.authors;
    info.keywords = snap.keywords;
    info.abstract_text = snap.abstract_text;
    info.year = snap.year;
    info.online_first = snap.online_first;
    info.journal = snap.journal;
    info.volume = snap.volume;
    info.issue = snap.issue;
    info.pages = snap.pages;
    info.doi = snap.doi;
    info.url = snap.url;
    info.filename = if snap.filename.is_empty() {
        paper_id.to_string()
    } else {
        snap.filename
    };
    info.dbcode = snap.dbcode;
    info.affiliations = snap.affiliations;
    info.funds = snap.funds;
    info.classifications = snap.classifications;
    info.corresponding = snap.corresponding;
    Ok(Some(info))
}

pub fn store_snapshot(pykm: &str, year: i32, paper_id: &str, info: &PaperInfo) -> Result<()> {
    let snap = Snap {
        title: info.title.clone(),
        authors: info.authors.clone(),
        keywords: info.keywords.clone(),
        abstract_text: info.abstract_text.clone(),
        year: info.year,
        online_first: info.online_first,
        journal: info.journal.clone(),
        volume: info.volume.clone(),
        issue: info.issue.clone(),
        pages: info.pages.clone(),
        doi: info.doi.clone(),
        url: info.url.clone(),
        filename: info.filename.clone(),
        dbcode: info.dbcode.clone(),
        affiliations: info.affiliations.clone(),
        funds: info.funds.clone(),
        classifications: info.classifications.clone(),
        corresponding: info.corresponding.clone(),
    };
    write_snap(pykm, year, paper_id, &snap)
}

fn write_snap(pykm: &str, year: i32, paper_id: &str, snap: &Snap) -> Result<()> {
    let path = snap_path(pykm, year, &snap.issue, paper_id)?;
    let text = serde_json::to_string_pretty(snap).map_err(|err| Error::msg(format!("题录无法保存: {err}")))?;
    write_atomic(&path, text.as_bytes())
}

fn snap_path(pykm: &str, year: i32, issue: &str, paper_id: &str) -> Result<std::path::PathBuf> {
    Ok(paths::paper_dir(pykm, year, issue, paper_id)?.join("meta.json"))
}

pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let name = path.file_name().and_then(|item| item.to_str()).unwrap_or("part");
    let tmp = path.with_file_name(format!("{name}.part"));
    {
        let mut file = std::fs::File::create(&tmp)?;
        use std::io::Write;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    if path.exists() {
        std::fs::remove_file(path)?;
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn blank_owned(value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty() {
        None
    } else {
        Some(value.to_string())
    }
}

const INSTALL_SQL: &str = "
DROP TABLE IF EXISTS chunks CASCADE;
DROP TABLE IF EXISTS paper_references CASCADE;
DROP TABLE IF EXISTS paper_images CASCADE;
DROP TABLE IF EXISTS paper_affiliations CASCADE;
DROP TABLE IF EXISTS paper_authors CASCADE;
DROP TABLE IF EXISTS papers CASCADE;
DROP TABLE IF EXISTS journal_years CASCADE;
DROP TABLE IF EXISTS journals CASCADE;
DROP TABLE IF EXISTS schema_meta CASCADE;
DROP FUNCTION IF EXISTS ensure_journal(text, text);
DROP FUNCTION IF EXISTS text_array_join(text[], text);
CREATE TABLE schema_meta (
    version integer PRIMARY KEY
);
INSERT INTO schema_meta (version) VALUES (3);
CREATE TABLE journals (
    pykm text PRIMARY KEY,
    name text NOT NULL,
    updated_at timestamptz NOT NULL DEFAULT now()
);
CREATE TABLE papers (
    pykm text NOT NULL REFERENCES journals (pykm),
    paper_id text NOT NULL,
    dbcode text NOT NULL DEFAULT '',
    title text NOT NULL DEFAULT '',
    source_name text NOT NULL DEFAULT '',
    year integer,
    online_first boolean NOT NULL DEFAULT false,
    volume text,
    issue text,
    pages text,
    doi text,
    url text,
    abstract text,
    keywords text[] NOT NULL DEFAULT '{}',
    funds text[] NOT NULL DEFAULT '{}',
    classifications text[] NOT NULL DEFAULT '{}',
    authors text[] NOT NULL DEFAULT '{}',
    corresponding text[] NOT NULL DEFAULT '{}',
    affiliations text[] NOT NULL DEFAULT '{}',
    headings text[] NOT NULL DEFAULT '{}',
    relpath text NOT NULL DEFAULT '',
    updated_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (pykm, paper_id)
);
CREATE INDEX papers_year ON papers (pykm, year);
CREATE TABLE chunks (
    pykm text NOT NULL,
    paper_id text NOT NULL,
    ordinal integer NOT NULL,
    section text NOT NULL DEFAULT '',
    body text NOT NULL,
    terms tsvector NOT NULL,
    embedding halfvec(1024),
    PRIMARY KEY (pykm, paper_id, ordinal)
);
CREATE INDEX chunks_terms ON chunks USING gin (terms);
CREATE INDEX chunks_embedding ON chunks USING hnsw (embedding halfvec_cosine_ops);
";
