mod captcha;
mod catalog;
mod config;
mod download;
mod error;
mod http;
mod jar;
mod lane;
mod logbuf;
mod meta;
mod mineru;
mod ocr;
mod paper;
mod paths;
mod pg;
mod search;
mod session;
mod store;
mod throttle;
mod ui;
mod worker;

use std::path::Path;

use crate::error::{Error, Result};

fn main() -> Result<()> {
    config::load_and_apply()?;
    if std::env::args().any(|arg| arg == "--check") {
        return tokio::runtime::Runtime::new()?.block_on(check());
    }
    logbuf::open()?;
    logbuf::line(format!("配置 {}", config::path().display()));
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let db = store::open()?;
    store::recover(&db)?;
    runtime.block_on(prepare_database(&db))?;
    let _guard = runtime.enter();
    lane::init()?;
    for view in lane::snapshot() {
        logbuf::line(format!("通道 {} {} {}", view.pool, view.index, view.finger));
    }
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    worker::bind_scan(tx);
    let scan_db = db.clone();
    tokio::spawn(async move {
        worker::scan_loop(scan_db, rx).await;
    });
    let mineru_db = db.clone();
    tokio::spawn(async move {
        worker::run_stage(mineru_db, worker::Stage::Mineru).await;
    });
    for id in 0..lane::META {
        let worker_db = db.clone();
        tokio::spawn(async move {
            lane::scope(id, worker::run_stage(worker_db, worker::Stage::Meta)).await;
        });
    }
    worker::spawn_pdf(db.clone());
    ui::run(db);
    Ok(())
}

async fn prepare_database(db: &store::Db) -> Result<String> {
    let url = std::env::var("CNKI_PG_URL").unwrap_or_default();
    let url = url.trim();
    if url.is_empty() {
        return Err(Error::msg("没有 CNKI_PG_URL"));
    }
    let mut pg = pg::Pg::connect(url).await?;
    let rebuilt = pg.install().await?;
    let filled = worker::repair(db, &mut pg).await?;
    if rebuilt {
        logbuf::line(format!("新库已建好, 从本地写回 {filled} 篇"));
        println!("rebuilt {filled}");
    } else if filled > 0 {
        logbuf::line(format!("补写了 {filled} 篇缺失的入库记录"));
    }
    pg.ping().await
}

async fn check() -> Result<()> {
    let root = paths::runtime_dir();
    let backend = config::load_and_apply()?.active()?;
    println!("ocr {} {} {}", backend.name, backend.protocol, backend.url);
    let features = ocr::status(&backend).await?;
    println!("ocr features {}", features.join(","));
    let db = store::open()?;
    store::recover(&db)?;
    println!("sqlite {}", paths::meta_db().display());
    let name = prepare_database(&db).await?;
    println!("postgres {name}");
    println!("tmp {}", paths::tmp_dir()?.display());
    println!("data {}", paths::data_dir()?.display());
    if !Path::new(&root).is_dir() {
        return Err(Error::msg("运行目录无效"));
    }
    println!("ok");
    Ok(())
}
