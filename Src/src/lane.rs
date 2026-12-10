use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use url::Url;

use crate::error::{Error, Result};
use crate::http;
use crate::jar::RawJar;

pub const META: usize = 8;
pub const PDF: usize = 16;

#[derive(Clone)]
pub struct LaneView {
    pub pool: &'static str,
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
    accept_language: &'static str,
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
    role: &'static str,
    slot: usize,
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

const SCAN_BASE: usize = 1_000;
const SCAN_CAP: usize = 48;

struct ScanSlot {
    lane: &'static Lane,
    busy: bool,
}

static SLOT: OnceLock<Vec<Lane>> = OnceLock::new();
static SCANS: Mutex<Vec<ScanSlot>> = Mutex::new(Vec::new());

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
    let opened = http::deal(META + PDF)?;
    let mut list = Vec::with_capacity(META + PDF);
    for (index, finger) in opened.into_iter().enumerate() {
        let (role, slot_no) = if index < META {
            ("题录", index + 1)
        } else {
            ("下载", index - META + 1)
        };
        list.push(make_lane(role, slot_no, finger));
    }
    install(list)
}

fn make_lane(role: &'static str, slot_no: usize, finger: http::FingerClient) -> Lane {
    Lane {
        role,
        slot: slot_no,
        jar: Mutex::new(RawJar::new()),
        institution: Mutex::new(String::new()),
        http: Mutex::new(HttpId {
            index: finger.index,
            client: finger.client,
            name: finger.name,
            user_agent: finger.user_agent,
            sec_ch_ua: finger.sec_ch_ua,
            accept_language: finger.accept_language,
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
    }
}

fn scan_wait() -> &'static tokio::sync::Notify {
    static WAIT: OnceLock<tokio::sync::Notify> = OnceLock::new();
    WAIT.get_or_init(tokio::sync::Notify::new)
}

pub async fn acquire_scan() -> Result<usize> {
    loop {
        if let Some(id) = take_scan()? {
            return Ok(id);
        }
        scan_wait().notified().await;
    }
}

fn take_scan() -> Result<Option<usize>> {
    let mut scans = lock(&SCANS);
    if let Some(pos) = scans.iter().position(|item| !item.busy) {
        scans[pos].busy = true;
        let id = SCAN_BASE + pos;
        drop(scans);
        clear_session(id);
        reset_uid(id);
        rotate(id)?;
        return Ok(Some(id));
    }
    if scans.len() >= SCAN_CAP {
        return Ok(None);
    }
    let finger = http::open_random(None)?;
    let slot_no = scans.len() + 1;
    let lane: &'static Lane = Box::leak(Box::new(make_lane("扫描", slot_no, finger)));
    let id = SCAN_BASE + scans.len();
    scans.push(ScanSlot { lane, busy: true });
    Ok(Some(id))
}

pub fn release_scan(id: usize) {
    if id < SCAN_BASE {
        return;
    }
    clear_session(id);
    let pos = id - SCAN_BASE;
    let mut scans = lock(&SCANS);
    if let Some(item) = scans.get_mut(pos) {
        item.busy = false;
    }
    drop(scans);
    scan_wait().notify_one();
}

pub async fn scope<T>(id: usize, fut: impl std::future::Future<Output = T>) -> T {
    LANE.scope(id, fut).await
}

pub fn current() -> Option<usize> {
    LANE.try_with(|id| *id).ok()
}

pub fn tag(id: usize) -> String {
    let item = lane(id);
    let name = lock(&item.http).name;
    format!("{}{} {name}", item.role, item.slot)
}

fn lane(id: usize) -> &'static Lane {
    if id >= SCAN_BASE {
        let scans = lock(&SCANS);
        let lane = scans[id - SCAN_BASE].lane;
        return lane;
    }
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
        lang: 0,
        client: std::sync::Arc::clone(&http.client),
        name: http.name,
        user_agent: http.user_agent,
        sec_ch_ua: http.sec_ch_ua,
        accept_language: http.accept_language,
    }
}

pub fn rotate(id: usize) -> Result<String> {
    let opened = {
        let http = lock(&lane(id).http);
        http::open_random(Some(http.index))?
    };
    let name = opened.name.to_string();
    *lock(&lane(id).http) = HttpId {
        index: opened.index,
        client: opened.client,
        name: opened.name,
        user_agent: opened.user_agent,
        sec_ch_ua: opened.sec_ch_ua,
        accept_language: opened.accept_language,
    };
    *lock(&lane(id).uid) = uuid::Uuid::new_v4().to_string();
    Ok(name)
}

pub fn working(phase: &str, paper: &str, title: &str) {
    let Some(id) = current() else {
        return;
    };
    let mut view = lock(&lane(id).view);
    view.phase = phase.to_string();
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
        .map(|item| {
            let http = lock(&item.http);
            let view = lock(&item.view);
            LaneView {
                pool: item.role,
                index: item.slot,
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
