use std::path::{Path, PathBuf};
use std::time::Duration;

use sha2::{Digest, Sha256};

use crate::clean;
use crate::download;
use crate::error::{Error, Result};
use crate::logbuf;
use crate::mineru::{self, ConvertJob};
use crate::paper;
use crate::paths::{self, TaskDir};
use crate::pg::{ImageMeta, Pg};
use crate::search::{self, Paper};
use crate::session;
use crate::store::{self, Article, Db, ScanJob};

pub async fn run(db: Db) {
    logbuf::line("队列已就绪. 按 s 开始同步");
    let mut pg_slot: Option<Pg> = None;
    let mut quiet_mineru = 0u32;
    loop {
        if store::is_paused(&db).unwrap_or(true) {
            tokio::time::sleep(Duration::from_millis(300)).await;
            continue;
        }
        if pg_slot.is_none() {
            match connect_pg().await {
                Ok(pg) => pg_slot = Some(pg),
                Err(err) => {
                    logbuf::line(err.to_string());
                    tokio::time::sleep(Duration::from_secs(10)).await;
                    continue;
                }
            }
        }
        let Some(pg) = pg_slot.as_mut() else {
            continue;
        };
        let pending = store::pending_count(&db).unwrap_or(0);
        if pending < 30 {
            if let Some(scan) = store::next_scan(&db).unwrap_or(None) {
                discover(&db, pg, scan).await;
                continue;
            }
        }
        if mineru_ready() {
            quiet_mineru = 0;
            match store::claim_mineru(&db, 8) {
                Ok(jobs) if !jobs.is_empty() => {
                    run_mineru(&db, pg, jobs).await;
                    continue;
                }
                Ok(_) => {}
                Err(err) => logbuf::line(format!("领取解析任务失败: {err}")),
            }
        } else {
            quiet_mineru += 1;
            if quiet_mineru == 1 || quiet_mineru % 30 == 0 {
                logbuf::line("没有 MINERU_TOKEN, PDF 转 Markdown 在等待");
            }
        }
        match store::claim_one(&db) {
            Ok(Some(article)) => {
                step(&db, pg, article).await;
                continue;
            }
            Ok(None) => {}
            Err(err) => logbuf::line(format!("领取任务失败: {err}")),
        }
        if let Some(scan) = store::next_scan(&db).unwrap_or(None) {
            discover(&db, pg, scan).await;
            continue;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

async fn connect_pg() -> Result<Pg> {
    let url = std::env::var("CNKI_PG_URL")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| Error::msg("没有 CNKI_PG_URL, PostgreSQL 尚未连接"))?;
    let pg = Pg::connect(&url).await?;
    let name = pg.ping().await?;
    logbuf::line(format!("PostgreSQL 已连接: {name}"));
    Ok(pg)
}

fn mineru_ready() -> bool {
    std::env::var("MINERU_TOKEN")
        .ok()
        .is_some_and(|value| !value.trim().is_empty())
}

async fn discover(db: &Db, pg: &mut Pg, scan: ScanJob) {
    logbuf::line(format!(
        "扫描 {} {} 第 {} 页",
        scan.name, scan.year, scan.next_page
    ));
    match discover_page(db, pg, &scan).await {
        Ok(()) => {}
        Err(Error::Blocked) => {
            let _ = store::hold_scan(db, &scan.pykm, scan.year, "触发知网验证或限流");
            let _ = store::set_paused(db, true);
            logbuf::line("触发知网验证或限流, 已暂停. 按 s 继续");
        }
        Err(err) => {
            let message = err.to_string();
            let _ = store::advance_scan(db, &scan.pykm, scan.year, scan.next_page, 0, "failed", Some(&message));
            logbuf::line(format!("扫描失败: {message}"));
        }
    }
}

async fn discover_page(db: &Db, pg: &mut Pg, scan: &ScanJob) -> Result<()> {
    session::check_login().await?;
    pg.ensure_journal(&scan.pykm, &scan.name).await?;
    let page = search::journal_year_page_relogin(&scan.name, scan.year, scan.next_page).await?;
    if !page.papers.is_empty()
        && page
            .papers
            .iter()
            .all(|paper| paper.year != 0 && paper.year != scan.year)
    {
        return Err(Error::msg("知网这一页的年份和订阅年份不一致"));
    }
    let mut added = 0i32;
    for paper in &page.papers {
        if !belongs(paper, scan.year) || paper.href.is_empty() {
            continue;
        }
        let year = if paper.year > 0 { paper.year } else { scan.year };
        if store::insert_article(db, &paper.href, &scan.pykm, year, &paper.title)? {
            added += 1;
        }
    }
    let total = if page.total_page > 0 {
        page.total_page
    } else if page.papers.len() < 50 {
        scan.next_page
    } else {
        scan.next_page + 1
    };
    let done = page.papers.is_empty() || scan.next_page >= total || scan.next_page >= 200;
    let next = if done { scan.next_page } else { scan.next_page + 1 };
    let status = if done { "done" } else { "pending" };
    store::advance_scan(db, &scan.pykm, scan.year, next, total, status, None)?;
    if done {
        let count = i32::try_from(store::count_year(db, &scan.pykm, scan.year)?).unwrap_or(i32::MAX);
        pg.save_year(&scan.pykm, scan.year, count).await?;
    }
    logbuf::line(format!(
        "{} {} 第 {}/{} 页, 新任务 {added}",
        scan.name, scan.year, scan.next_page, total
    ));
    Ok(())
}

fn belongs(paper: &Paper, year: i32) -> bool {
    paper.year == year || (paper.online_first && (paper.year == 0 || paper.year == year))
}

async fn step(db: &Db, pg: &mut Pg, article: Article) {
    let href = article.href.clone();
    let outcome = match article.stage.as_str() {
        "meta" => fetch_meta(db, pg, &article).await,
        "pdf" => fetch_pdf(db, pg, &article).await,
        "clean" => fetch_clean(db, pg, &article).await,
        other => Err(Error::msg(format!("未知阶段 {other}"))),
    };
    if let Err(err) = outcome {
        react(db, &href, &article.stage, err);
    }
}

fn react(db: &Db, href: &str, stage: &str, err: Error) {
    match err {
        Error::Blocked => {
            let _ = store::set_stage(db, href, stage, "pending", Some("触发知网验证或限流"));
            let _ = store::set_paused(db, true);
            logbuf::line("触发知网验证或限流, 已暂停. 按 s 继续");
        }
        Error::NotSubscribed => {
            let _ = store::set_stage(db, href, "pdf", "skipped", Some("当前机构未订购 PDF"));
            logbuf::line(format!("未订购, 跳过 {href}"));
        }
        other => {
            let message = other.to_string();
            logbuf::line(format!("任务失败: {message}"));
            let _ = store::set_stage(db, href, stage, "failed", Some(&message));
        }
    }
}

async fn fetch_meta(db: &Db, pg: &mut Pg, article: &Article) -> Result<()> {
    session::check_login().await?;
    let task = TaskDir::create()?;
    let info = paper::paper_info_kept(&article.href, &task).await?;
    let journal = store::journal_name(db, &article.pykm)?;
    pg.save_metadata(&article.pykm, &journal, &info).await?;
    let year = if info.year > 0 { info.year } else { article.year };
    let title = if info.title.is_empty() {
        article.title.clone()
    } else {
        info.title.clone()
    };
    store::save_identity(db, &article.href, &info.dbcode, &info.filename, year, &title)?;
    logbuf::line(format!("题录 {} {}", info.filename, title));
    Ok(())
}

async fn fetch_pdf(db: &Db, pg: &mut Pg, article: &Article) -> Result<()> {
    if article.filename.is_empty() || article.dbcode.is_empty() {
        return Err(Error::msg("缺少 filename, 无法下载 PDF"));
    }
    let dir = paths::paper_dir(&article.pykm, article.year, &article.filename)?;
    let pdf_path = dir.join("paper.pdf");
    if !is_pdf_file(&pdf_path) {
        session::check_login().await?;
        let task = TaskDir::create()?;
        let info = paper::paper_info_kept(&article.href, &task).await?;
        if info.pdf.trim().is_empty() {
            store::set_stage(db, &article.href, "pdf", "skipped", Some("页面没有 PDF 下载按钮"))?;
            logbuf::line(format!("没有 PDF: {}", article.title));
            return Ok(());
        }
        let body = match download::fetch_pdf(&info.pdf, &article.href, &task).await {
            Err(Error::CookieExpired) => {
                session::refresh().await?;
                let info = paper::paper_info_kept(&article.href, &task).await?;
                download::fetch_pdf(&info.pdf, &article.href, &task).await?
            }
            other => other?,
        };
        std::fs::write(&pdf_path, &body)?;
    }
    let (sha, bytes) = file_sha256(&pdf_path)?;
    let rel = paths::rel_to_runtime(&pdf_path);
    pg.save_pdf(&article.pykm, &article.dbcode, &article.filename, &rel, &sha, bytes).await?;
    store::set_stage(db, &article.href, "mineru", "pending", None)?;
    logbuf::line(format!("PDF {} {}", article.filename, bytes));
    Ok(())
}

async fn fetch_clean(db: &Db, pg: &mut Pg, article: &Article) -> Result<()> {
    let Some(config) = clean::configured() else {
        store::set_stage(db, &article.href, "clean", "done", None)?;
        return Ok(());
    };
    let dir = paths::paper_dir(&article.pykm, article.year, &article.filename)?;
    let clean_path = dir.join("paper.clean.md");
    let text = if clean_path.is_file() {
        std::fs::read_to_string(&clean_path)?
    } else {
        let raw = std::fs::read_to_string(dir.join("paper.md"))?;
        let cleaned = match clean::clean_markdown(&config, &raw).await {
            Ok(text) => text,
            Err(err) if err.to_string().contains("跳过 AI 清洗") => {
                logbuf::line(format!("{} {err}", article.title));
                store::set_stage(db, &article.href, "clean", "done", Some(&err.to_string()))?;
                return Ok(());
            }
            Err(err) => return Err(err),
        };
        clean::write_clean(&dir, &cleaned)?;
        cleaned
    };
    pg.save_clean(
        &article.pykm,
        &article.dbcode,
        &article.filename,
        &text,
        &config.model,
        clean::prompt_version(),
    )
    .await?;
    store::set_stage(db, &article.href, "clean", "done", None)?;
    logbuf::line(format!("清洗 {}", article.title));
    Ok(())
}

async fn run_mineru(db: &Db, pg: &mut Pg, articles: Vec<Article>) {
    let mut jobs = Vec::new();
    let mut ready: Vec<Article> = Vec::new();
    for article in articles {
        match prepare_mineru(db, pg, &article).await {
            Ok(Some(job)) => {
                jobs.push(job);
                ready.push(article);
            }
            Ok(None) => {}
            Err(err) => react(db, &article.href, "mineru", err),
        }
    }
    if jobs.is_empty() {
        return;
    }
    logbuf::line(format!("MinerU 批量 {} 篇", jobs.len()));
    let converted = match mineru::convert_many(&jobs).await {
        Ok(items) => items,
        Err(err) => {
            let message = err.to_string();
            for article in &ready {
                let _ = store::set_stage(db, &article.href, "mineru", "failed", Some(&message));
            }
            logbuf::line(format!("MinerU 批量失败: {message}"));
            return;
        }
    };
    for (article, result) in ready.into_iter().zip(converted) {
        match result {
            Ok(exported) => {
                if let Err(err) = store_markdown(db, pg, &article, &exported.path).await {
                    react(db, &article.href, "mineru", err);
                }
            }
            Err(err) => react(db, &article.href, "mineru", err),
        }
    }
}

async fn prepare_mineru(db: &Db, pg: &mut Pg, article: &Article) -> Result<Option<ConvertJob>> {
    let dir = paths::paper_dir(&article.pykm, article.year, &article.filename)?;
    let md_path = dir.join("paper.md");
    if md_path.is_file() && std::fs::metadata(&md_path)?.len() > 0 {
        store_markdown(db, pg, article, &md_path.to_string_lossy()).await?;
        return Ok(None);
    }
    let pdf_path = dir.join("paper.pdf");
    if !is_pdf_file(&pdf_path) {
        return Err(Error::msg("PDF 不存在, 无法解析"));
    }
    Ok(Some(ConvertJob {
        href: article.href.clone(),
        pdf_path,
        dir,
    }))
}

async fn store_markdown(db: &Db, pg: &mut Pg, article: &Article, md_path: &str) -> Result<()> {
    let path = PathBuf::from(md_path);
    let markdown = std::fs::read_to_string(&path)?;
    let dir = path.parent().unwrap_or(Path::new("."));
    let headings = markdown_headings(&markdown);
    let images = image_rows(dir)?;
    pg.save_markdown(
        &article.pykm,
        &article.dbcode,
        &article.filename,
        &markdown,
        &headings,
        &images,
    )
    .await?;
    let stage = if clean::configured().is_some() { "clean" } else { "done" };
    let status = if stage == "done" { "done" } else { "pending" };
    store::set_stage(db, &article.href, stage, status, None)?;
    logbuf::line(format!("Markdown {} 图 {}", article.filename, images.len()));
    Ok(())
}

fn markdown_headings(markdown: &str) -> Vec<String> {
    markdown
        .lines()
        .filter_map(|line| {
            let text = line.trim();
            text.starts_with('#').then(|| text.trim_start_matches('#').trim().to_string())
        })
        .filter(|text| !text.is_empty())
        .take(40)
        .collect()
}

fn image_rows(dir: &Path) -> Result<Vec<ImageMeta>> {
    let folder = dir.join("images");
    if !folder.is_dir() {
        return Ok(Vec::new());
    }
    let mut paths = Vec::new();
    for entry in std::fs::read_dir(folder)? {
        let entry = entry?;
        if entry.file_type()?.is_file() {
            paths.push(entry.path());
        }
    }
    paths.sort();
    let mut images = Vec::new();
    for path in paths {
        let (sha, bytes) = file_sha256(&path)?;
        let name = path
            .file_name()
            .map(|item| item.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mime = match path.extension().and_then(|ext| ext.to_str()).unwrap_or("").to_ascii_lowercase().as_str() {
            "jpg" | "jpeg" => "image/jpeg",
            "gif" => "image/gif",
            "webp" => "image/webp",
            _ => "image/png",
        };
        images.push(ImageMeta {
            name: format!("images/{name}"),
            rel_path: paths::rel_to_runtime(&path),
            mime: mime.to_string(),
            sha256: sha,
            byte_size: bytes,
        });
    }
    Ok(images)
}

fn is_pdf_file(path: &Path) -> bool {
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let mut head = [0u8; 5];
    std::io::Read::read_exact(&mut file, &mut head).is_ok() && &head == b"%PDF-"
}

fn file_sha256(path: &Path) -> Result<(String, i64)> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let bytes = std::io::copy(&mut file, &mut hasher)?;
    let hex = hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Ok((hex, i64::try_from(bytes).unwrap_or(i64::MAX)))
}
