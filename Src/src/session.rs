use std::sync::{Mutex, OnceLock};

use serde::Deserialize;
use url::Url;

use crate::error::{Error, Result};
use crate::http;
use crate::jar::RawJar;
use crate::logbuf;

const IP_LOGIN: &str = "https://login.cnki.net/TopLoginCore/api/loginapi/IpLoginFlushPo";
pub const CNKI_HOME: &str = "https://www.cnki.net/";
pub const KNS_HOME: &str = "https://kns.cnki.net/";

struct State {
    jar: RawJar,
    institution: String,
}

fn state() -> &'static Mutex<State> {
    static STATE: OnceLock<Mutex<State>> = OnceLock::new();
    STATE.get_or_init(|| {
        Mutex::new(State {
            jar: RawJar::new(),
            institution: String::new(),
        })
    })
}

fn lock() -> std::sync::MutexGuard<'static, State> {
    state().lock().unwrap_or_else(|err| err.into_inner())
}

pub fn header_for(url: &Url) -> String {
    if let Some(id) = crate::lane::current() {
        return crate::lane::header_for(id, url);
    }
    lock().jar.header_for(url)
}

pub fn ingest(url: &Url, headers: &[String]) {
    if let Some(id) = crate::lane::current() {
        crate::lane::ingest(id, url, headers);
        return;
    }
    lock().jar.ingest(url, headers);
}

pub fn institution() -> String {
    if let Some(id) = crate::lane::current() {
        return crate::lane::institution(id);
    }
    lock().institution.clone()
}

pub fn cookie_header() -> String {
    let url = Url::parse(KNS_HOME).expect("kns home");
    lock().jar.header_for(&url)
}

pub fn set_manual_cookie(header: &str) {
    let mut state = lock();
    state.jar.set_manual(header);
}

fn logged_in(state: &State) -> bool {
    state.jar.has_alive("LID") || state.jar.has_alive("Ecp_LoginStuts")
}

pub async fn check_login() -> Result<()> {
    let ready = if let Some(id) = crate::lane::current() {
        crate::lane::has_login(id)
    } else {
        logged_in(&lock())
    };
    if ready {
        return Ok(());
    }
    refresh().await
}

pub async fn refresh() -> Result<()> {
    if let Some(id) = crate::lane::current() {
        crate::lane::clear_session(id);
    } else {
        let mut state = lock();
        state.jar.clear();
        state.institution.clear();
    }
    ip_login().await
}

async fn ip_login() -> Result<()> {
    let resp = http::post_json_origin(IP_LOGIN, "{}", CNKI_HOME, "https://www.cnki.net").await?;
    let payload = unwrap_jsonp(&String::from_utf8_lossy(&resp.body));
    let login: LoginResponse = serde_json::from_str(&payload)
        .map_err(|_| Error::msg(format!("IP 登录响应无法解析 (HTTP {})", resp.status)))?;
    if !login.is_success {
        let msg = first_nonempty(&login.error_msg, &login.msg, "知网拒绝了当前 IP");
        return Err(Error::msg(format!(
            "IP 登录失败: {msg}. 请连接校园网后再试, 不需要个人账号"
        )));
    }
    let school = login.show_name.clone();
    if let Some(id) = crate::lane::current() {
        crate::lane::set_institution(id, login.show_name);
        if !crate::lane::has_login(id) {
            return Err(Error::msg(
                "IP 登录返回成功, 但没有 LID 会话, 请确认当前电脑连着校园网",
            ));
        }
    } else {
        let mut state = lock();
        state.institution = login.show_name;
        if !logged_in(&state) {
            return Err(Error::msg(
                "IP 登录返回成功, 但没有 LID 会话, 请确认当前电脑连着校园网",
            ));
        }
    }
    logbuf::line(format!("IP 登录 {school}"));
    Ok(())
}

fn first_nonempty(a: &str, b: &str, fallback: &str) -> String {
    let a = a.trim();
    if !a.is_empty() {
        return a.to_string();
    }
    let b = b.trim();
    if !b.is_empty() {
        return b.to_string();
    }
    fallback.to_string()
}

pub fn unwrap_jsonp(raw: &str) -> String {
    let text = raw.trim();
    if let (Some(start), Some(end)) = (text.find('{'), text.rfind('}')) {
        if end > start {
            return text[start..=end].to_string();
        }
    }
    text.to_string()
}

#[derive(Debug, Deserialize)]
struct LoginResponse {
    #[serde(rename = "IsSuccess")]
    is_success: bool,
    #[serde(rename = "Msg", default)]
    msg: String,
    #[serde(rename = "ErrorMsg", default)]
    error_msg: String,
    #[serde(rename = "ShowName", default)]
    show_name: String,
}
