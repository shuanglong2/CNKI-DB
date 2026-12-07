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
    let _guard = runtime.enter();
    let db = store::open()?;
    store::recover(&db)?;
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

async fn check() -> Result<()> {
    let root = paths::runtime_dir();
    for name in ["common.json", "common.onnx", "common_det.onnx"] {
        let path = root.join(name);
        let len = std::fs::metadata(&path)
            .map_err(|_| Error::msg(format!("缺少运行目录中的 {}", path.display())))?
            .len();
        if len == 0 {
            return Err(Error::msg(format!("{} 是空文件", path.display())));
        }
        println!("model {name} {len}");
    }
    let db = store::open()?;
    store::recover(&db)?;
    println!("sqlite {}", paths::meta_db().display());
    let url = std::env::var("CNKI_PG_URL").unwrap_or_default();
    if url.trim().is_empty() {
        return Err(Error::msg("没有 CNKI_PG_URL"));
    }
    let pg = pg::Pg::connect(url.trim()).await?;
    let name = pg.ping().await?;
    println!("postgres {name}");
    println!("tmp {}", paths::tmp_dir()?.display());
    println!("data {}", paths::data_dir()?.display());
    if !Path::new(&root).is_dir() {
        return Err(Error::msg("运行目录无效"));
    }
    println!("ok");
    Ok(())
}
