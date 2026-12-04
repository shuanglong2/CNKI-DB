use tokio_postgres::Client;

use crate::error::{Error, Result};
use crate::paper::PaperInfo;

pub struct Pg {
    client: Client,
}

pub struct ImageMeta {
    pub name: String,
    pub rel_path: String,
    pub mime: String,
    pub sha256: String,
    pub byte_size: i64,
}

impl Pg {
    pub async fn connect(url: &str) -> Result<Self> {
        let (client, connection) = tokio_postgres::connect(url, tokio_postgres::NoTls)
            .await
            .map_err(|err| Error::msg(format!("连接 PostgreSQL 失败: {err}")))?;
        tokio::spawn(async move {
            if let Err(err) = connection.await {
                crate::logbuf::line(format!("PostgreSQL 连接中断: {err}"));
            }
        });
        Ok(Self { client })
    }

    pub async fn ping(&self) -> Result<String> {
        let row = self
            .client
            .query_one(
                "SELECT current_database()::text, coalesce(to_regclass('public.papers')::text, '')",
                &[],
            )
            .await?;
        let name: String = row.get(0);
        let papers: String = row.get(1);
        if papers.is_empty() {
            return Err(Error::msg("数据库里没有 papers 表"));
        }
        Ok(name)
    }

    pub async fn ensure_journal(&self, pykm: &str, name: &str) -> Result<()> {
        self.client
            .query("SELECT ensure_journal($1, $2)", &[&pykm, &name])
            .await?;
        Ok(())
    }

    pub async fn save_metadata(&mut self, pykm: &str, journal: &str, info: &PaperInfo) -> Result<()> {
        let source = if info.journal.trim().is_empty() {
            journal.to_string()
        } else {
            info.journal.trim().to_string()
        };
        let year = (info.year > 0).then_some(info.year);
        let volume = blank_owned(&info.volume);
        let issue = blank_owned(&info.issue);
        let pages = blank_owned(&info.pages);
        let doi = blank_owned(&info.doi);
        let url = blank_owned(&info.url);
        let abstract_text = blank_owned(&info.abstract_text);
        self.ensure_journal(pykm, journal).await?;
        let tx = self.client.transaction().await?;
        tx.execute(
            "INSERT INTO papers (
                pykm, dbcode, filename, title, source_name, year, online_first,
                volume, issue, pages, doi, url, abstract, keywords, funds, classifications, stage
             ) VALUES (
                $1, $2, $3, $4, $5, $6, $7,
                $8, $9, $10, $11, $12, $13, $14, $15, $16, 'metadata'
             )
             ON CONFLICT (pykm, dbcode, filename) DO UPDATE SET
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
                stage = CASE
                    WHEN papers.stage IN ('pdf', 'markdown', 'cleaned') THEN papers.stage
                    ELSE EXCLUDED.stage
                END,
                updated_at = now()",
            &[
                &pykm,
                &info.dbcode,
                &info.filename,
                &info.title,
                &source,
                &year,
                &info.online_first,
                &volume,
                &issue,
                &pages,
                &doi,
                &url,
                &abstract_text,
                &info.keywords,
                &info.funds,
                &info.classifications,
            ],
        )
        .await?;
        tx.execute(
            "DELETE FROM paper_authors WHERE pykm = $1 AND dbcode = $2 AND filename = $3",
            &[&pykm, &info.dbcode, &info.filename],
        )
        .await?;
        tx.execute(
            "DELETE FROM paper_affiliations WHERE pykm = $1 AND dbcode = $2 AND filename = $3",
            &[&pykm, &info.dbcode, &info.filename],
        )
        .await?;
        for (index, name) in info.authors.iter().enumerate() {
            let seq = seq_of(index);
            let is_first = index == 0;
            let is_corresponding = info.corresponding.iter().any(|item| item == name);
            tx.execute(
                "INSERT INTO paper_authors (pykm, dbcode, filename, seq, name, is_first, is_corresponding)
                 VALUES ($1, $2, $3, $4, $5, $6, $7)",
                &[&pykm, &info.dbcode, &info.filename, &seq, name, &is_first, &is_corresponding],
            )
            .await?;
        }
        for (index, name) in info.affiliations.iter().enumerate() {
            let seq = seq_of(index);
            let author_seq: Option<i16> = None;
            tx.execute(
                "INSERT INTO paper_affiliations (pykm, dbcode, filename, seq, author_seq, name)
                 VALUES ($1, $2, $3, $4, $5, $6)",
                &[&pykm, &info.dbcode, &info.filename, &seq, &author_seq, name],
            )
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    pub async fn save_pdf(&self, pykm: &str, dbcode: &str, filename: &str, rel_path: &str, sha256: &str, bytes: i64) -> Result<()> {
        self.client
            .execute(
                "UPDATE papers
                 SET pdf_relpath = $4, pdf_sha256 = $5, pdf_bytes = $6,
                     stage = CASE WHEN stage IN ('markdown', 'cleaned') THEN stage ELSE 'pdf' END,
                     updated_at = now()
                 WHERE pykm = $1 AND dbcode = $2 AND filename = $3",
                &[&pykm, &dbcode, &filename, &rel_path, &sha256, &bytes],
            )
            .await?;
        Ok(())
    }

    pub async fn save_markdown(
        &mut self,
        pykm: &str,
        dbcode: &str,
        filename: &str,
        markdown: &str,
        headings: &[String],
        images: &[ImageMeta],
    ) -> Result<()> {
        let tx = self.client.transaction().await?;
        tx.execute(
            "UPDATE papers
             SET markdown_raw = $4, headings = $5,
                 stage = CASE WHEN stage = 'cleaned' THEN stage ELSE 'markdown' END,
                 updated_at = now()
             WHERE pykm = $1 AND dbcode = $2 AND filename = $3",
            &[&pykm, &dbcode, &filename, &markdown, &headings],
        )
        .await?;
        tx.execute(
            "DELETE FROM paper_images WHERE pykm = $1 AND dbcode = $2 AND filename = $3",
            &[&pykm, &dbcode, &filename],
        )
        .await?;
        for (index, image) in images.iter().enumerate() {
            let seq = seq_of(index);
            tx.execute(
                "INSERT INTO paper_images (pykm, dbcode, filename, seq, name, rel_path, mime, sha256, byte_size)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
                &[
                    &pykm,
                    &dbcode,
                    &filename,
                    &seq,
                    &image.name,
                    &image.rel_path,
                    &image.mime,
                    &image.sha256,
                    &image.byte_size,
                ],
            )
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    pub async fn save_clean(&self, pykm: &str, dbcode: &str, filename: &str, markdown: &str, model: &str, prompt: &str) -> Result<()> {
        self.client
            .execute(
                "UPDATE papers
                 SET markdown_clean = $4, clean_model = $5, clean_prompt = $6,
                     stage = 'cleaned', updated_at = now()
                 WHERE pykm = $1 AND dbcode = $2 AND filename = $3",
                &[&pykm, &dbcode, &filename, &markdown, &model, &prompt],
            )
            .await?;
        Ok(())
    }

    pub async fn save_year(&self, pykm: &str, year: i32, paper_count: i32) -> Result<()> {
        self.client
            .execute(
                "INSERT INTO journal_years (pykm, year, paper_count, scanned_at)
                 VALUES ($1, $2, $3, now())
                 ON CONFLICT (pykm, year) DO UPDATE SET
                    paper_count = EXCLUDED.paper_count,
                    scanned_at = now()",
                &[&pykm, &year, &paper_count],
            )
            .await?;
        Ok(())
    }
}

fn blank_owned(value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty() {
        None
    } else {
        Some(value.to_string())
    }
}

fn seq_of(index: usize) -> i16 {
    i16::try_from(index + 1).unwrap_or(i16::MAX)
}
