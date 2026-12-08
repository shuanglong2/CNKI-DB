use std::path::Path;
use std::time::Duration;

use sha2::{Digest, Sha256};
use tokio::sync::mpsc;

use crate::download;
use crate::error::{Error, Result};
use crate::logbuf;
use crate::mineru::{self, ConvertJob};
use crate::paths::{self, TaskDir};
use crate::pg::Pg;
use crate::session;
use crate::store::{self, Db, Finish, PaperJob, SYNC_MD, SYNC_META, SYNC_NOPDF, SYNC_PDF, SYNC_PG};

#[derive(Clone, Copy)]
pub enum Stage {
    Meta,
    Pdf,
    Mineru,
}

pub struct ScanRequest {
    pub navi_url: String,
    pub years: Option<(i32, i32)>,
}

static SCAN_TX: std::sync::OnceLock<mpsc::UnboundedSender<ScanRequest>> = std::sync::OnceLock::new();

pub fn bind_scan(tx: mpsc::UnboundedSender<ScanRequest>) {
    let _ = SCAN_TX.set(tx);
}

pub async fn repair(db: &Db, pg: &mut crate::pg::Pg) -> Result<usize> {
    let jobs = store::jobs_with_sync(db, SYNC_PG)?;
    let mut filled = 0usize;
    for job in jobs {
        if pg.has_markdown(&job.pykm, &job.paper_id).await? {
            continue;
        }
        let dir = paths::paper_dir(&job.pykm, job.year, &job.paper_id)?;
        let snap = crate::pg::load_snapshot(&job.pykm, job.year, &job.paper_id)?;
        let pdf_path = dir.join("paper.pdf");
        let pdf_ok = is_pdf_file(&pdf_path);
        let md_path = dir.join("paper.md");
        let markdown = std::fs::read_to_string(&md_path).unwrap_or_default();
        let text = mineru::plain_markdown(&markdown);
        let md_ok = !text.trim().is_empty();
        if let Some(info) = &snap {
            pg.save_metadata(&job.pykm, &job.name, info).await?;
        }
        if pdf_ok {
            let (sha, bytes) = file_sha256(&pdf_path)?;
            let rel = paths::rel_to_runtime(&pdf_path);
            let dbcode = if job.dbcode.is_empty() { "CJFQ" } else { job.dbcode.as_str() };
            pg.save_pdf(&job.pykm, &job.name, dbcode, &job.paper_id, &job.title, &rel, &sha, bytes)
                .await?;
        }
        if md_ok {
            let headings = markdown_headings(&text);
            let dbcode = if job.dbcode.is_empty() { "CJFQ".to_string() } else { job.dbcode.clone() };
            pg.save_markdown(
                &job.pykm,
                &job.name,
                &dbcode,
                &job.paper_id,
                &job.title,
                &text,
                &headings,
            )
            .await?;
            filled += 1;
            continue;
        }
        let next = if pdf_ok {
            SYNC_PDF
        } else if snap.is_some() {
            SYNC_META
        } else {
            ""
        };
        store::set_sync(db, &job.pykm, &job.paper_id, next)?;
        let label = if next.is_empty() { "目录" } else { next };
        logbuf::line(format!("入库记录不完整, {} 改从 {label} 继续", job.paper_id));
    }
    Ok(filled)
}

pub fn request_scan(navi_url: String, years: (i32, i32)) {
    send_scan(ScanRequest {
        navi_url,
        years: Some(years),
    });
}

pub fn request_preview(navi_url: String) {
    send_scan(ScanRequest { navi_url, years: None });
}

fn send_scan(req: ScanRequest) {
    let Some(tx) = SCAN_TX.get() else {
        logbuf::line("扫描通道还没有就绪");
        return;
    };
    if tx.send(req).is_err() {
        logbuf::line("扫描任务没有送出");
    }
}

pub async fn scan_loop(db: Db, mut rx: mpsc::UnboundedReceiver<ScanRequest>) {
    while let Some(req) = rx.recv().await {
        if let Err(err) = scan_one(&db, &req).await {
            logbuf::line(format!("扫描失败: {err}"));
        }
    }
}

pub async fn run_stage(db: Db, stage: Stage) {
    let mut slot = PgSlot { client: None, hold: false };
    let mut token_logged = false;
    if matches!(stage, Stage::Meta) {
        if let Some(id) = crate::lane::current() {
            tokio::time::sleep(Duration::from_millis(id as u64 * 200)).await;
        }
    }
    loop {
        if store::is_paused(&db).unwrap_or(true) {
            tokio::time::sleep(Duration::from_millis(300)).await;
            continue;
        }
        let acted = match stage {
            Stage::Meta => step_meta(&db, &mut slot).await,
            Stage::Pdf => Ok(false),
            Stage::Mineru => step_mineru(&db, &mut slot, &mut token_logged).await,
        };
        match acted {
            Ok(true) if slot.hold => {
                slot.hold = false;
                tokio::time::sleep(Duration::from_secs(3)).await;
            }
            Ok(true) => {}
            Ok(false) => tokio::time::sleep(Duration::from_millis(500)).await,
            Err(err) => {
                logbuf::line(err.to_string());
                slot.client = None;
                tokio::time::sleep(Duration::from_secs(3)).await;
            }
        }
    }
}

async fn preview_one(db: &Db, navi_url: &str) -> Result<()> {
    logbuf::line("正在解析期刊");
    let parsed = match crate::catalog::preview(navi_url).await {
        Ok(found) => found,
        Err(err) => {
            let _ = store::set_note(db, navi_url, &err.to_string());
            return Err(err);
        }
    };
    if let Err(err) = store::bind_journal(db, navi_url, &parsed.pykm, &parsed.name) {
        let _ = store::set_note(db, navi_url, &err.to_string());
        return Err(err);
    }
    store::remember_years(db, navi_url, &parsed.years)?;
    store::set_note(db, navi_url, "")?;
    logbuf::line(format!(
        "已解析 {} {}, {} 个年份",
        parsed.name, parsed.pykm, parsed.years.len()
    ));
    Ok(())
}

async fn scan_one(db: &Db, req: &ScanRequest) -> Result<()> {
    let Some((from_year, to_year)) = req.years else {
        return preview_one(db, &req.navi_url).await;
    };
    let span = if from_year == to_year {
        format!("{from_year}")
    } else {
        format!("{from_year}-{to_year}")
    };
    let known = store::latest_issues(db, &req.navi_url, from_year, to_year)?;
    let span_years = (to_year - from_year + 1) as usize;
    let mode = if known.is_empty() {
        "全量"
    } else if known.len() >= span_years {
        "增量"
    } else {
        ""
    };
    if mode.is_empty() {
        logbuf::line(format!("开始扫描 {span}, 没扫过的年份全量, 扫过的年份增量"));
    } else {
        logbuf::line(format!("开始{mode}扫描 {span}"));
    }
    let catalog =
        crate::catalog::collect(&req.navi_url, Some(from_year), Some(to_year), &known).await?;
    store::bind_journal(db, &req.navi_url, &catalog.pykm, &catalog.name)?;
    let added = store::upsert_papers(db, &catalog.pykm, &catalog.papers)?;
    logbuf::line(format!(
        "{} 扫描完成, 目录 {} 篇, 新写入 {added}",
        catalog.name,
        catalog.papers.len()
    ));
    Ok(())
}

pub fn spawn_pdf(db: Db) {
    let (idle_tx, idle_rx) = mpsc::unbounded_channel();
    let mut txs = Vec::new();
    for offset in 0..crate::lane::PDF {
        let id = crate::lane::META + offset;
        let (tx, rx) = mpsc::unbounded_channel();
        txs.push(tx);
        let worker_db = db.clone();
        let idle_tx = idle_tx.clone();
        tokio::spawn(async move {
            crate::lane::scope(id, pdf_lane(worker_db, rx, idle_tx)).await;
        });
    }
    drop(idle_tx);
    tokio::spawn(async move {
        dispatch_pdf(db, txs, idle_rx).await;
    });
}

async fn pdf_lane(
    db: Db,
    mut rx: mpsc::UnboundedReceiver<PaperJob>,
    idle_tx: mpsc::UnboundedSender<usize>,
) {
    let mut slot = PgSlot { client: None, hold: false };
    if let Some(id) = crate::lane::current() {
        let slot_no = id.saturating_sub(crate::lane::META) as u64;
        tokio::time::sleep(Duration::from_millis(slot_no * 120)).await;
    }
    loop {
        crate::lane::idle();
        let Some(id) = crate::lane::current() else {
            return;
        };
        if idle_tx.send(id).is_err() {
            return;
        }
        let Some(job) = rx.recv().await else {
            return;
        };
        if store::is_paused(&db).unwrap_or(true) {
            let _ = store::release(&db, &job.pykm, &job.paper_id);
            continue;
        }
        crate::lane::working("下载", &job.paper_id, &job.title);
        if let Err(err) = pdf_one(&db, &mut slot, &job).await {
            if note_pg(&mut slot, &db, &job, Stage::Pdf, err).is_err() {
                slot.client = None;
            }
        }
        if slot.hold {
            slot.hold = false;
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
    }
}

async fn dispatch_pdf(
    db: Db,
    txs: Vec<mpsc::UnboundedSender<PaperJob>>,
    mut idle_rx: mpsc::UnboundedReceiver<usize>,
) {
    let mut idle = Vec::new();
    loop {
        while let Ok(id) = idle_rx.try_recv() {
            push_idle(&mut idle, id);
        }
        if idle.is_empty() {
            match idle_rx.recv().await {
                Some(id) => push_idle(&mut idle, id),
                None => return,
            }
            continue;
        }
        if store::is_paused(&db).unwrap_or(true) {
            tokio::time::sleep(Duration::from_millis(300)).await;
            continue;
        }
        match store::claim(&db, &[SYNC_META]) {
            Ok(Some(job)) => {
                let pick = pick_index(idle.len());
                let id = idle.swap_remove(pick);
                let slot = id.saturating_sub(crate::lane::META);
                if slot >= txs.len() {
                    idle.push(id);
                    let _ = store::release(&db, &job.pykm, &job.paper_id);
                    continue;
                }
                if let Err(err) = txs[slot].send(job) {
                    let _ = store::release(&db, &err.0.pykm, &err.0.paper_id);
                }
            }
            Ok(None) => tokio::time::sleep(Duration::from_millis(400)).await,
            Err(err) => {
                logbuf::line(format!("下载调度失败: {err}"));
                tokio::time::sleep(Duration::from_secs(3)).await;
            }
        }
    }
}

fn push_idle(idle: &mut Vec<usize>, id: usize) {
    if id >= crate::lane::META && !idle.contains(&id) {
        idle.push(id);
    }
}

fn pick_index(len: usize) -> usize {
    use std::sync::atomic::{AtomicU64, Ordering};
    static TICK: AtomicU64 = AtomicU64::new(1);
    let n = TICK.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.subsec_nanos() as u64)
        .unwrap_or(0);
    ((nanos ^ n.wrapping_mul(0x9E37_79B9_7F4A_7C15)) as usize) % len.max(1)
}

async fn step_meta(db: &Db, slot: &mut PgSlot) -> Result<bool> {
    let Some(job) = store::claim(db, &[""])? else {
        crate::lane::idle();
        return Ok(false);
    };
    crate::lane::working("题录", &job.paper_id, &job.title);
    if let Err(err) = meta_one(db, slot, &job).await {
        note_pg(slot, db, &job, Stage::Meta, err)?;
    }
    crate::lane::idle();
    Ok(true)
}

const MINERU_BATCH: usize = 50;

fn pull_pdf(db: &Db, claimed: &mut Vec<PaperJob>) -> Result<()> {
    while claimed.len() < MINERU_BATCH {
        match store::claim(db, &[SYNC_PDF])? {
            Some(job) => claimed.push(job),
            None => break,
        }
    }
    Ok(())
}

fn downloads_busy() -> bool {
    crate::lane::snapshot()
        .iter()
        .any(|lane| lane.pool == "下载" && lane.phase != "空闲")
}

async fn claim_pdf_batch(db: &Db) -> Result<Vec<PaperJob>> {
    let mut claimed = Vec::new();
    pull_pdf(db, &mut claimed)?;
    if claimed.is_empty() || claimed.len() >= MINERU_BATCH {
        return Ok(claimed);
    }
    for _ in 0..90 {
        crate::lane::set_batch(format!("MinerU 凑批 {}/{MINERU_BATCH}", claimed.len()));
        tokio::time::sleep(Duration::from_secs(2)).await;
        let before = claimed.len();
        pull_pdf(db, &mut claimed)?;
        if claimed.len() >= MINERU_BATCH || (claimed.len() == before && !downloads_busy()) {
            break;
        }
    }
    Ok(claimed)
}

async fn step_mineru(db: &Db, slot: &mut PgSlot, token_logged: &mut bool) -> Result<bool> {
    let claimed = claim_pdf_batch(db).await?;
    if claimed.is_empty() {
        let Some(job) = store::claim(db, &[SYNC_MD])? else {
            return Ok(false);
        };
        text_or_note(db, slot, job).await?;
        return Ok(true);
    }
    let mut waiting = Vec::new();
    let mut jobs = Vec::new();
    let mut claimed = claimed.into_iter();
    while let Some(job) = claimed.next() {
        if slot.hold {
            store::release(db, &job.pykm, &job.paper_id)?;
            continue;
        }
        match prepare_pdf(&job) {
            Ok(Some(convert)) => {
                jobs.push(convert);
                waiting.push(job);
            }
            Ok(None) => text_or_note(db, slot, job).await?,
            Err(err) => settle(db, &job, Stage::Mineru, err)?,
        }
    }
    if slot.hold || jobs.is_empty() {
        crate::lane::set_batch(String::new());
        for job in &waiting {
            store::release(db, &job.pykm, &job.paper_id)?;
        }
        return Ok(true);
    }
    if crate::config::load()
        .map(|config| config.mineru_token.trim().is_empty())
        .unwrap_or(true)
    {
        crate::lane::set_batch(String::new());
        for job in &waiting {
            store::release(db, &job.pykm, &job.paper_id)?;
        }
        if !*token_logged {
            logbuf::line("config.json 里没有 mineru_token, Markdown 队列暂停");
            *token_logged = true;
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
        return Ok(false);
    }
    logbuf::line(format!("MinerU 批量 {} 篇", jobs.len()));
    crate::lane::set_batch(format!("MinerU 转换 {} 篇", jobs.len()));
    let converted = mineru::convert_many(&jobs).await;
    crate::lane::set_batch(String::new());
    match converted {
        Ok(items) => {
            let mut jobs_left = waiting.into_iter();
            for result in items {
                let Some(job) = jobs_left.next() else {
                    break;
                };
                if slot.hold {
                    store::release(db, &job.pykm, &job.paper_id)?;
                    continue;
                }
                match result {
                    Ok(_) => text_or_note(db, slot, job).await?,
                    Err(err) => settle(db, &job, Stage::Mineru, err)?,
                }
            }
            for job in jobs_left {
                store::release(db, &job.pykm, &job.paper_id)?;
            }
        }
        Err(err) => {
            let message = err.to_string();
            for job in &waiting {
                settle(db, job, Stage::Mineru, Error::msg(message.clone()))?;
            }
        }
    }
    Ok(true)
}

fn prepare_pdf(job: &PaperJob) -> Result<Option<ConvertJob>> {
    let dir = paths::paper_dir(&job.pykm, job.year, &job.paper_id)?;
    let md_path = dir.join("paper.md");
    if md_path.is_file() && std::fs::metadata(&md_path)?.len() > 0 {
        return Ok(None);
    }
    let pdf_path = dir.join("paper.pdf");
    if !is_pdf_file(&pdf_path) {
        return Err(Error::msg("PDF 不存在, 无法解析"));
    }
    Ok(Some(ConvertJob {
        href: job.href.clone(),
        pdf_path,
        dir,
    }))
}

async fn text_or_note(db: &Db, slot: &mut PgSlot, job: PaperJob) -> Result<()> {
    if let Err(err) = finish_text(db, slot, &job).await {
        note_pg(slot, db, &job, Stage::Mineru, err)?;
    }
    Ok(())
}

async fn meta_one(db: &Db, slot: &mut PgSlot, job: &PaperJob) -> Result<()> {
    if job.href.trim().is_empty() {
        return Err(Error::msg("没有详情链接"));
    }
    let mut info = if let Some(saved) = crate::pg::load_snapshot(&job.pykm, job.year, &job.paper_id)? {
        logbuf::line(format!("续跑题录 {} {}", job.paper_id, saved.title));
        saved
    } else {
        session::check_login().await?;
        match crate::paper::paper_info(&job.href).await {
            Err(Error::CookieExpired) => {
                session::refresh().await?;
                crate::paper::paper_info(&job.href).await?
            }
            other => other?,
        }
    };
    if info.title.is_empty() {
        info.title = job.title.clone();
    }
    if info.year == 0 {
        info.year = job.year;
    }
    if info.issue.is_empty() {
        info.issue = job.issue.clone();
    }
    if job.issue.contains("网络首发") {
        info.online_first = true;
    }
    info.filename = job.paper_id.clone();
    if info.dbcode.is_empty() {
        info.dbcode = if job.dbcode.is_empty() {
            "CJFQ".to_string()
        } else {
            job.dbcode.clone()
        };
    }
    crate::pg::store_snapshot(&job.pykm, job.year, &job.paper_id, &info)?;
    slot.get().await?.save_metadata(&job.pykm, &job.name, &info).await?;
    store::complete(
        db,
        &job.pykm,
        &job.paper_id,
        &Finish {
            sync: SYNC_META.to_string(),
            error: String::new(),
            title: Some(info.title.clone()),
            year: (info.year > 0).then_some(info.year),
            issue: (!info.issue.is_empty()).then(|| info.issue.clone()),
            dbcode: Some(info.dbcode),
            href: (!info.url.is_empty()).then_some(info.url),
        },
    )?;
    logbuf::line(format!("元数据 {} {}", job.paper_id, info.title));
    Ok(())
}

async fn pdf_one(db: &Db, slot: &mut PgSlot, job: &PaperJob) -> Result<()> {
    let dir = paths::paper_dir(&job.pykm, job.year, &job.paper_id)?;
    let pdf_path = dir.join("paper.pdf");
    if !is_pdf_file(&pdf_path) {
        session::check_login().await?;
        let task = TaskDir::create()?;
        let info = match crate::paper::paper_info(&job.href).await {
            Err(Error::CookieExpired) => {
                session::refresh().await?;
                crate::paper::paper_info(&job.href).await?
            }
            other => other?,
        };
        if info.pdf.trim().is_empty() {
            return Err(Error::msg("页面没有 PDF"));
        }
        let body = match download::fetch_pdf(&info.pdf, &job.href, &task).await {
            Err(Error::CookieExpired) => {
                session::refresh().await?;
                let info = crate::paper::paper_info(&job.href).await?;
                if info.pdf.trim().is_empty() {
                    return Err(Error::msg("页面没有 PDF"));
                }
                download::fetch_pdf(&info.pdf, &job.href, &task).await?
            }
            other => other?,
        };
        crate::pg::write_atomic(&pdf_path, &body)?;
    }
    if !is_pdf_file(&pdf_path) {
        return Err(Error::msg("下载结果不是 PDF"));
    }
    let (sha, bytes) = file_sha256(&pdf_path)?;
    let rel = paths::rel_to_runtime(&pdf_path);
    let dbcode = if job.dbcode.is_empty() { "CJFQ" } else { job.dbcode.as_str() };
    slot.get()
        .await?
        .save_pdf(&job.pykm, &job.name, dbcode, &job.paper_id, &job.title, &rel, &sha, bytes)
        .await?;
    store::complete(
        db,
        &job.pykm,
        &job.paper_id,
        &Finish {
            sync: SYNC_PDF.to_string(),
            error: String::new(),
            title: None,
            year: None,
            issue: None,
            dbcode: None,
            href: None,
        },
    )?;
    let lane_no = crate::lane::current().map(|id| id + 1);
    logbuf::line(match lane_no {
        Some(no) => format!("PDF {no} {} {bytes}", job.paper_id),
        None => format!("PDF {} {bytes}", job.paper_id),
    });
    Ok(())
}

async fn finish_text(db: &Db, slot: &mut PgSlot, job: &PaperJob) -> Result<()> {
    let dir = paths::paper_dir(&job.pykm, job.year, &job.paper_id)?;
    let path = dir.join("paper.md");
    let raw = std::fs::read_to_string(&path)?;
    let text = mineru::plain_markdown(&raw);
    if text != raw {
        crate::pg::write_atomic(&path, text.as_bytes())?;
    }
    let headings = markdown_headings(&text);
    let dbcode = if job.dbcode.is_empty() { "CJFQ".to_string() } else { job.dbcode.clone() };
    slot.get()
        .await?
        .save_markdown(&job.pykm, &job.name, &dbcode, &job.paper_id, &job.title, &text, &headings)
        .await?;
    store::complete(
        db,
        &job.pykm,
        &job.paper_id,
        &Finish {
            sync: SYNC_PG.to_string(),
            error: String::new(),
            title: None,
            year: None,
            issue: None,
            dbcode: None,
            href: None,
        },
    )?;
    logbuf::line(format!("已入库 {} {}", job.paper_id, job.title));
    Ok(())
}

fn note_pg(slot: &mut PgSlot, db: &Db, job: &PaperJob, stage: Stage, err: Error) -> Result<()> {
    if hold_back(&err) {
        slot.client = None;
        slot.hold = true;
        store::release(db, &job.pykm, &job.paper_id)?;
        logbuf::line(err.to_string());
        return Ok(());
    }
    settle(db, job, stage, err)
}

fn settle(db: &Db, job: &PaperJob, stage: Stage, err: Error) -> Result<()> {
    match (&stage, &err) {
        (_, Error::Blocked) => {
            store::set_paused(db, true)?;
            store::release(db, &job.pykm, &job.paper_id)?;
            logbuf::line(err.to_string());
        }
        (Stage::Pdf, Error::NotSubscribed) => finish_nopdf(db, job, "当前机构未订购 PDF")?,
        (Stage::Pdf, Error::Msg(text)) if text.contains("没有 PDF") => finish_nopdf(db, job, text)?,
        (Stage::Pdf, Error::Msg(text)) if text.contains("已被知网暂停") => {
            store::set_paused(db, true)?;
            store::fail(db, &job.pykm, &job.paper_id, text)?;
            logbuf::line(text.clone());
        }
        _ => {
            store::fail(db, &job.pykm, &job.paper_id, &err.to_string())?;
            logbuf::line(format!("{} {}", job.paper_id, err));
        }
    }
    Ok(())
}

fn finish_nopdf(db: &Db, job: &PaperJob, error: &str) -> Result<()> {
    store::complete(
        db,
        &job.pykm,
        &job.paper_id,
        &Finish {
            sync: SYNC_NOPDF.to_string(),
            error: error.to_string(),
            title: None,
            year: None,
            issue: None,
            dbcode: None,
            href: None,
        },
    )?;
    logbuf::line(format!("无 PDF {} {error}", job.paper_id));
    Ok(())
}

fn hold_back(err: &Error) -> bool {
    let text = err.to_string().to_ascii_lowercase();
    text.contains("postgres") || text.contains("connection") || text.contains("pg_url")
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

fn is_pdf_file(path: &Path) -> bool {
    let Ok(file) = std::fs::File::open(path) else {
        return false;
    };
    let Ok(meta) = file.metadata() else {
        return false;
    };
    if meta.len() < 5 {
        return false;
    }
    use std::io::{Read, Seek, SeekFrom};
    let mut file = file;
    let mut head = [0u8; 5];
    if file.read_exact(&mut head).is_err() || &head != b"%PDF-" {
        return false;
    }
    let tail_at = meta.len().saturating_sub(4096);
    if file.seek(SeekFrom::Start(tail_at)).is_err() {
        return false;
    }
    let mut tail = Vec::new();
    if file.read_to_end(&mut tail).is_err() {
        return false;
    }
    tail.windows(5).any(|item| item == b"%%EOF")
}

fn file_sha256(path: &Path) -> Result<(String, i64)> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let bytes = std::io::copy(&mut file, &mut hasher)?;
    let hex = hasher.finalize().iter().map(|byte| format!("{byte:02x}")).collect();
    Ok((hex, i64::try_from(bytes).unwrap_or(i64::MAX)))
}

struct PgSlot {
    client: Option<Pg>,
    hold: bool,
}

impl PgSlot {
    async fn get(&mut self) -> Result<&mut Pg> {
        if self.client.is_none() {
            let url = crate::config::load()?.pg_url.trim().to_string();
            if url.is_empty() {
                return Err(Error::msg("config.json 里没有 pg_url"));
            }
            self.client = Some(Pg::connect(&url).await?);
        }
        Ok(self.client.as_mut().unwrap())
    }
}
