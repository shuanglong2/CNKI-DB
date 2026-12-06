use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use url::Url;
use wreq::redirect::Policy;
use wreq::Client;
use wreq_util::emulate::{Emulation, Platform, Profile};

use crate::captcha;
use crate::error::{Error, Result};
use crate::logbuf;
use crate::session;
use crate::throttle::wait_turn;

struct Finger {
    name: &'static str,
    profile: Profile,
    user_agent: &'static str,
    sec_ch_ua: &'static str,
}

const FINGERS: &[Finger] = &[
    Finger {
        name: "Chrome131",
        profile: Profile::Chrome131,
        user_agent: "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
        sec_ch_ua: "\"Google Chrome\";v=\"131\", \"Chromium\";v=\"131\", \"Not_A Brand\";v=\"24\"",
    },
    Finger {
        name: "Chrome136",
        profile: Profile::Chrome136,
        user_agent: "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/136.0.0.0 Safari/537.36",
        sec_ch_ua: "\"Google Chrome\";v=\"136\", \"Chromium\";v=\"136\", \"Not_A Brand\";v=\"24\"",
    },
    Finger {
        name: "Chrome140",
        profile: Profile::Chrome140,
        user_agent: "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0.0.0 Safari/537.36",
        sec_ch_ua: "\"Google Chrome\";v=\"140\", \"Chromium\";v=\"140\", \"Not_A Brand\";v=\"24\"",
    },
    Finger {
        name: "Chrome144",
        profile: Profile::Chrome144,
        user_agent: "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/144.0.0.0 Safari/537.36",
        sec_ch_ua: "\"Google Chrome\";v=\"144\", \"Chromium\";v=\"144\", \"Not_A Brand\";v=\"24\"",
    },
    Finger {
        name: "Edge131",
        profile: Profile::Edge131,
        user_agent: "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36 Edg/131.0.0.0",
        sec_ch_ua: "\"Microsoft Edge\";v=\"131\", \"Chromium\";v=\"131\", \"Not_A Brand\";v=\"24\"",
    },
];

struct Live {
    index: usize,
    client: Arc<Client>,
}

struct Snap {
    client: Arc<Client>,
    user_agent: &'static str,
    sec_ch_ua: &'static str,
}

pub struct FingerClient {
    pub index: usize,
    pub client: Arc<Client>,
    pub name: &'static str,
    pub user_agent: &'static str,
    pub sec_ch_ua: &'static str,
}

pub fn open_finger(index: usize) -> Result<FingerClient> {
    let index = index % FINGERS.len();
    let finger = &FINGERS[index];
    Ok(FingerClient {
        index,
        client: build(index)?,
        name: finger.name,
        user_agent: finger.user_agent,
        sec_ch_ua: finger.sec_ch_ua,
    })
}

fn gate() -> &'static Mutex<Option<Live>> {
    static GATE: Mutex<Option<Live>> = Mutex::new(None);
    &GATE
}

fn build(index: usize) -> Result<Arc<Client>> {
    let finger = &FINGERS[index];
    let emulation = Emulation::builder()
        .profile(finger.profile)
        .platform(Platform::Windows)
        .http2(false)
        .build();
    let built = Client::builder()
        .emulation(emulation)
        .http1_only()
        .redirect(Policy::none())
        .timeout(Duration::from_secs(120))
        .connect_timeout(Duration::from_secs(20))
        .build()
        .map_err(|err| Error::msg(format!("HTTP 客户端初始化失败: {err}")))?;
    Ok(Arc::new(built))
}

fn snap() -> Result<Snap> {
    if let Some(id) = crate::lane::current() {
        let finger = crate::lane::http_of(id);
        return Ok(Snap {
            client: finger.client,
            user_agent: finger.user_agent,
            sec_ch_ua: finger.sec_ch_ua,
        });
    }
    let mut guard = gate().lock().unwrap_or_else(|err| err.into_inner());
    if guard.is_none() {
        *guard = Some(Live {
            index: 0,
            client: build(0)?,
        });
    }
    let live = guard.as_ref().unwrap();
    let finger = &FINGERS[live.index];
    Ok(Snap {
        client: Arc::clone(&live.client),
        user_agent: finger.user_agent,
        sec_ch_ua: finger.sec_ch_ua,
    })
}

pub fn reset_fingerprint() -> Result<String> {
    if let Some(id) = crate::lane::current() {
        return crate::lane::rotate(id);
    }
    captcha::reset_client_uid();
    let mut guard = gate().lock().unwrap_or_else(|err| err.into_inner());
    let next = match guard.as_ref() {
        Some(live) => (live.index + 1) % FINGERS.len(),
        None => 1,
    };
    let client = build(next)?;
    *guard = Some(Live { index: next, client });
    Ok(FINGERS[next].name.to_string())
}

pub struct CnkiResponse {
    pub status: u16,
    pub url: String,
    pub location: String,
    pub body: Vec<u8>,
}

pub async fn get(url: &str, referer: &str) -> Result<CnkiResponse> {
    execute("GET", url, referer, None, None, true, 8 << 20, 0).await
}

pub async fn get_once(url: &str) -> Result<CnkiResponse> {
    execute("GET", url, url, None, None, false, 8 << 20, 99).await
}

pub async fn post_form(url: &str, form: &str, referer: &str) -> Result<CnkiResponse> {
    execute(
        "POST",
        url,
        referer,
        Some("application/x-www-form-urlencoded; charset=UTF-8"),
        Some(form.to_string()),
        true,
        8 << 20,
        0,
    )
    .await
}

pub async fn post_json_origin(
    url: &str,
    body: &str,
    referer: &str,
    origin: &str,
) -> Result<CnkiResponse> {
    send(Prepared {
        method: "POST",
        url: url.to_string(),
        referer: referer.to_string(),
        origin: origin.to_string(),
        content_type: "application/json".to_string(),
        body: body.to_string(),
        ajax: false,
        follow: true,
        limit: 8 << 20,
        depth: 99,
    })
    .await
}

pub async fn get_limited(url: &str, referer: &str, limit: usize) -> Result<CnkiResponse> {
    execute("GET", url, referer, None, None, true, limit, 0).await
}

struct Prepared {
    method: &'static str,
    url: String,
    referer: String,
    origin: String,
    content_type: String,
    body: String,
    ajax: bool,
    follow: bool,
    limit: usize,
    depth: u8,
}

async fn execute(
    method: &'static str,
    url: &str,
    referer: &str,
    content_type: Option<&str>,
    body: Option<String>,
    follow: bool,
    limit: usize,
    depth: u8,
) -> Result<CnkiResponse> {
    let ajax = content_type.is_some_and(|value| value.contains("form"));
    send(Prepared {
        method,
        url: url.to_string(),
        referer: referer.to_string(),
        origin: if url.contains("navi.cnki.net") {
            "https://navi.cnki.net".to_string()
        } else if ajax {
            "https://kns.cnki.net".to_string()
        } else {
            String::new()
        },
        content_type: content_type.unwrap_or("").to_string(),
        body: body.unwrap_or_default(),
        ajax,
        follow,
        limit,
        depth,
    })
    .await
}

async fn send(req: Prepared) -> Result<CnkiResponse> {
    let mut current = req;
    for _hop in 0..12 {
        let resp = round_trip(&current).await?;
        let redirect = current.follow && (300..400).contains(&resp.status) && !resp.location.is_empty();
        if !redirect {
            return absorb(&current, resp).await;
        }
        let next = resolve_location(&current.url, &resp.location)?;
        let switch_get = matches!(resp.status, 301 | 302 | 303);
        current = Prepared {
            method: if switch_get { "GET" } else { current.method },
            url: next,
            referer: current.referer,
            origin: String::new(),
            content_type: String::new(),
            body: if switch_get { String::new() } else { current.body },
            ajax: false,
            follow: current.follow,
            limit: current.limit,
            depth: current.depth,
        };
    }
    Err(Error::msg("重定向次数过多"))
}

async fn round_trip(req: &Prepared) -> Result<CnkiResponse> {
    wait_turn().await;
    let url = Url::parse(&req.url).map_err(|err| Error::msg(format!("URL 无效: {err}")))?;
    let cookie = session::header_for(&url);
    let snap = snap()?;
    let method = match req.method {
        "POST" => wreq::Method::POST,
        _ => wreq::Method::GET,
    };
    let accept = if req.url.contains("verify-api") {
        "application/json, text/plain, */*"
    } else {
        "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,*/*;q=0.8"
    };
    let mut builder = snap.client.request(method, url.as_str());
    builder = builder
        .header("User-Agent", snap.user_agent)
        .header("Accept", accept)
        .header("Accept-Language", "zh-CN,zh;q=0.9,en;q=0.8")
        .header("Sec-Ch-Ua", snap.sec_ch_ua)
        .header("Sec-Ch-Ua-Mobile", "?0")
        .header("Sec-Ch-Ua-Platform", "\"Windows\"");
    let referer = if req.referer.is_empty() {
        "https://kns.cnki.net/"
    } else {
        req.referer.as_str()
    };
    builder = builder.header("Referer", referer);
    if !req.origin.is_empty() {
        builder = builder.header("Origin", req.origin.as_str());
    }
    if req.ajax {
        builder = builder.header("X-Requested-With", "XMLHttpRequest");
    }
    if req.url.contains("verify-api") {
        builder = builder.header("uniplatform", "NZKPT");
    }
    if !req.content_type.is_empty() {
        builder = builder.header("Content-Type", req.content_type.as_str());
    }
    if !cookie.is_empty() {
        builder = builder.header("Cookie", cookie);
    }
    if !req.body.is_empty() && req.method != "GET" {
        builder = builder.body(req.body.clone());
    }
    let response = builder
        .send()
        .await
        .map_err(|err| Error::msg(format!("请求失败: {err}")))?;
    let status = response.status().as_u16();
    let final_url = response.uri().to_string();
    let headers = response.headers().clone();
    let location = headers
        .get("location")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_string();
    let set_cookie: Vec<String> = headers
        .get_all("set-cookie")
        .iter()
        .filter_map(|value| value.to_str().ok().map(str::to_string))
        .collect();
    let body = response
        .bytes()
        .await
        .map_err(|err| Error::msg(format!("读取响应失败: {err}")))?;
    if body.len() > req.limit {
        return Err(Error::msg(format!("响应超过 {} 字节, 已中止", req.limit)));
    }
    session::ingest(&url, &set_cookie);
    Ok(CnkiResponse {
        status,
        url: final_url,
        location,
        body: body.to_vec(),
    })
}

fn absorb<'a>(
    req: &'a Prepared,
    resp: CnkiResponse,
) -> Pin<Box<dyn Future<Output = Result<CnkiResponse>> + Send + 'a>> {
    Box::pin(async move { absorb_inner(req, resp).await })
}

async fn absorb_inner(req: &Prepared, resp: CnkiResponse) -> Result<CnkiResponse> {
    if req.url.contains("verify-api") || !req.follow || req.depth >= 3 {
        return Ok(resp);
    }
    let Some(page) = challenge_url(&resp) else {
        return Ok(resp);
    };
    logbuf::line("遇到人机验证, 正在识别");
    let (open_url, captcha_id) = captcha::pass_click_word(&page).await?;
    if req.method == "GET" {
        let dest = prefer_open(&open_url, &req.url, &captcha_id);
        return execute("GET", &dest, &req.referer, None, None, true, req.limit, req.depth + 1)
            .await;
    }
    if useful_return(&open_url, &req.url) {
        let _ = execute(
            "GET",
            &open_url,
            &req.referer,
            None,
            None,
            true,
            1 << 20,
            req.depth + 1,
        )
        .await;
    }
    execute(
        req.method,
        &req.url,
        &req.referer,
        if req.content_type.is_empty() {
            None
        } else {
            Some(req.content_type.as_str())
        },
        if req.body.is_empty() {
            None
        } else {
            Some(req.body.clone())
        },
        true,
        req.limit,
        req.depth + 1,
    )
    .await
}

fn challenge_url(resp: &CnkiResponse) -> Option<String> {
    let raw = String::from_utf8_lossy(&resp.body);
    let text = raw.replace("\\/", "/").replace("&amp;", "&");
    let hinted = resp.status == 401
        || resp.status == 403
        || text.contains("安全验证")
        || text.contains("-403")
        || resp.location.contains("/verify/")
        || resp.url.contains("/verify/home")
        || resp.url.contains("captchaType=");
    if hinted {
        if let Some(found) = extract_verify(&text) {
            return Some(absolute_verify(&found, &resp.url));
        }
    }
    if resp.location.contains("/verify/") || resp.location.contains("captchaType=") {
        return Some(absolute_verify(&resp.location, &resp.url));
    }
    if resp.url.contains("/verify/home") || resp.url.contains("captchaType=") {
        return Some(resp.url.clone());
    }
    if text.contains("<title>安全验证</title>") || text.contains("请完成安全验证") {
        return Some(resp.url.clone());
    }
    None
}

fn extract_verify(text: &str) -> Option<String> {
    let idx = text.find("/verify/home").or_else(|| text.find("captchaType="))?;
    let head = &text[..idx];
    let start = head.rfind("http").unwrap_or_else(|| head.rfind(['"', '\'']).map(|i| i + 1).unwrap_or(0));
    let slice = &text[start..];
    let end = slice
        .find(['"', '\'', ' ', '<', '>', '\\', '\n', '\r'])
        .unwrap_or(slice.len());
    let url = slice[..end].trim().trim_end_matches([',', ';']);
    if url.contains("/verify/") || url.contains("captchaType=") {
        Some(url.to_string())
    } else {
        None
    }
}

fn absolute_verify(raw: &str, base: &str) -> String {
    let raw = raw.trim();
    if raw.starts_with("http://") || raw.starts_with("https://") {
        return raw.to_string();
    }
    if raw.starts_with("//") {
        return format!("https:{raw}");
    }
    if let Ok(base) = Url::parse(base) {
        if let Ok(next) = base.join(raw) {
            return next.to_string();
        }
    }
    if raw.starts_with('/') {
        format!("https://kns.cnki.net{raw}")
    } else {
        raw.to_string()
    }
}

fn prefer_open(open_url: &str, original: &str, captcha_id: &str) -> String {
    if useful_return(open_url, original) {
        return open_url.to_string();
    }
    append_captcha_id(original, captcha_id)
}

fn useful_return(open_url: &str, original: &str) -> bool {
    if !(open_url.starts_with("http://") || open_url.starts_with("https://")) {
        return false;
    }
    let Ok(url) = Url::parse(open_url) else {
        return false;
    };
    let host = url.host_str().unwrap_or("");
    let path = url.path();
    if host == "www.cnki.net" || host == "cnki.net" || path == "/" || path.is_empty() {
        return false;
    }
    if original.contains("navi.cnki.net") && !host.contains("navi.cnki.net") {
        return false;
    }
    true
}

fn append_captcha_id(raw: &str, id: &str) -> String {
    if id.is_empty() || raw.contains("captchaId=") {
        return raw.to_string();
    }
    if raw.contains('?') {
        format!("{raw}&captchaId={id}")
    } else {
        format!("{raw}?captchaId={id}")
    }
}

fn resolve_location(base: &str, location: &str) -> Result<String> {
    let base = Url::parse(base).map_err(|err| Error::msg(format!("URL 无效: {err}")))?;
    let next = Url::parse(location).or_else(|_| base.join(location));
    next.map(|url| url.to_string())
        .map_err(|err| Error::msg(format!("跳转地址无效: {err}")))
}

pub fn looks_like_verify(body: &str) -> bool {
    body.contains("<title>安全验证</title>")
        || body.contains("请完成安全验证")
        || body.contains("向右滑动完成验证")
        || body.contains("请依次点击")
        || body.contains("/verify/home")
        || body.contains("captchaType=")
}

pub fn looks_like_login(body: &str) -> bool {
    ["用户登录", "登录知网", "账号登录", "个人登录", "IP登录", "login.cnki.net"]
        .iter()
        .any(|mark| body.contains(mark))
}
