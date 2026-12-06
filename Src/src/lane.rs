use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use url::Url;

use crate::error::{Error, Result};
use crate::http;
use crate::jar::RawJar;

pub const LANES: usize = 8;

pub struct LaneView {
    pub index: usize,
    pub finger: String,
    pub school: String,
    pub phase: String,
    pub paper: String,
    pub title: String,
}

struct HttpId {
    index: usize,
    client: std::sync::Arc<wreq::Client>,
    name: &'static str,
    user_agent: &'static str,
    sec_ch_ua: &'static str,
}

struct Pace {
    last_http: Option<Instant>,
    last_pdf: Option<Instant>,
}

struct View {
    phase: String,
    paper: String,
    title: String,
}

struct Lane {
    jar: Mutex<RawJar>,
    institution: Mutex<String>,
    http: Mutex<HttpId>,
    uid: Mutex<String>,
    pace: Mutex<Pace>,
    view: Mutex<View>,
}

tokio::task_local! {
    static LANE: usize;
}

static SLOT: OnceLock<Vec<Lane>> = OnceLock::new();

fn slot() -> &'static Vec<Lane> {
    SLOT.get().expect("下载通道还没有初始化")
}

fn install(list: Vec<Lane>) -> Result<()> {
    SLOT.set(list).map_err(|_| Error::msg("下载通道重复初始化"))
}

fn batch_slot() -> &'static Mutex<String> {
    static BATCH: Mutex<String> = Mutex::new(String::new());
    &BATCH
}

pub fn init() -> Result<()> {
    let mut list = Vec::with_capacity(LANES);
    for index in 0..LANES {
        let opened = http::open_finger(index)?;
        list.push(Lane {
            jar: Mutex::new(RawJar::new()),
            institution: Mutex::new(String::new()),
            http: Mutex::new(HttpId {
                index: opened.index,
                client: opened.client,
                name: opened.name,
                user_agent: opened.user_agent,
                sec_ch_ua: opened.sec_ch_ua,
            }),
            uid: Mutex::new(uuid::Uuid::new_v4().to_string()),
            pace: Mutex::new(Pace {
                last_http: None,
                last_pdf: None,
            }),
            view: Mutex::new(View {
                phase: "空闲".to_string(),
                paper: String::new(),
                title: String::new(),
            }),
        });
    }
    install(list)
}

pub async fn scope<T>(id: usize, fut: impl std::future::Future<Output = T>) -> T {
    LANE.scope(id, fut).await
}

pub fn current() -> Option<usize> {
    LANE.try_with(|id| *id).ok()
}

fn lane(id: usize) -> &'static Lane {
    &slot()[id]
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|err| err.into_inner())
}

pub fn header_for(id: usize, url: &Url) -> String {
    lock(&lane(id).jar).header_for(url)
}

pub fn ingest(id: usize, url: &Url, headers: &[String]) {
    lock(&lane(id).jar).ingest(url, headers);
}

pub fn clear_session(id: usize) {
    lock(&lane(id).jar).clear();
    lock(&lane(id).institution).clear();
}

pub fn institution(id: usize) -> String {
    lock(&lane(id).institution).clone()
}

pub fn set_institution(id: usize, name: String) {
    *lock(&lane(id).institution) = name;
}

pub fn has_login(id: usize) -> bool {
    let jar = lock(&lane(id).jar);
    jar.has_alive("LID") || jar.has_alive("Ecp_LoginStuts")
}

pub fn reset_uid(id: usize) {
    *lock(&lane(id).uid) = uuid::Uuid::new_v4().to_string();
}

pub fn client_uid(id: usize) -> String {
    let mut uid = lock(&lane(id).uid);
    if uid.is_empty() {
        *uid = uuid::Uuid::new_v4().to_string();
    }
    uid.clone()
}

pub fn http_of(id: usize) -> http::FingerClient {
    let http = lock(&lane(id).http);
    http::FingerClient {
        index: http.index,
        client: std::sync::Arc::clone(&http.client),
        name: http.name,
        user_agent: http.user_agent,
        sec_ch_ua: http.sec_ch_ua,
    }
}

pub fn rotate(id: usize) -> Result<String> {
    let opened = {
        let http = lock(&lane(id).http);
        http::open_finger(http.index + 1)?
    };
    let name = opened.name.to_string();
    *lock(&lane(id).http) = HttpId {
        index: opened.index,
        client: opened.client,
        name: opened.name,
        user_agent: opened.user_agent,
        sec_ch_ua: opened.sec_ch_ua,
    };
    *lock(&lane(id).uid) = uuid::Uuid::new_v4().to_string();
    Ok(name)
}

pub fn working(paper: &str, title: &str) {
    let Some(id) = current() else {
        return;
    };
    let mut view = lock(&lane(id).view);
    view.phase = "下载".to_string();
    view.paper = paper.to_string();
    view.title = title.to_string();
}

pub fn idle() {
    let Some(id) = current() else {
        return;
    };
    let mut view = lock(&lane(id).view);
    view.phase = "空闲".to_string();
    view.paper.clear();
    view.title.clear();
}

pub fn set_batch(text: impl Into<String>) {
    *lock(batch_slot()) = text.into();
}

pub fn batch() -> String {
    lock(batch_slot()).clone()
}

pub fn snapshot() -> Vec<LaneView> {
    let Some(list) = SLOT.get() else {
        return Vec::new();
    };
    list.iter()
        .enumerate()
        .map(|(index, item)| {
            let http = lock(&item.http);
            let view = lock(&item.view);
            LaneView {
                index: index + 1,
                finger: http.name.to_string(),
                school: lock(&item.institution).clone(),
                phase: view.phase.clone(),
                paper: view.paper.clone(),
                title: view.title.clone(),
            }
        })
        .collect()
}

pub async fn pace_http() {
    let Some(id) = current() else {
        return;
    };
    pace(id, true, 350, 450).await;
}

pub async fn pace_pdf() {
    let Some(id) = current() else {
        return;
    };
    pace(id, false, 1800, 900).await;
}

async fn pace(id: usize, http: bool, base_ms: u64, jitter: u64) {
    let delay = {
        let mut pace = lock(&lane(id).pace);
        let last = if http { pace.last_http } else { pace.last_pdf };
        let gap = Duration::from_millis(base_ms + jitter_ms(jitter));
        let wait = last.and_then(|at| {
            let earliest = at + gap;
            earliest.checked_duration_since(Instant::now())
        });
        let stamp = Instant::now() + wait.unwrap_or_default();
        if http {
            pace.last_http = Some(stamp);
        } else {
            pace.last_pdf = Some(stamp);
        }
        wait
    };
    if let Some(delay) = delay {
        tokio::time::sleep(delay).await;
    }
}

fn jitter_ms(span: u64) -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.subsec_nanos() as u64)
        .unwrap_or(0);
    nanos % span.max(1)
}
