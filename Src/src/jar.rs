use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use url::Url;

#[derive(Debug, Clone)]
struct Stored {
    name: String,
    value: String,
    domain: String,
    host: String,
    host_only: bool,
    path: String,
    secure: bool,
    expires: Option<SystemTime>,
}

#[derive(Debug, Default)]
pub struct RawJar {
    cookies: HashMap<String, Stored>,
}

impl RawJar {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&mut self) {
        self.cookies.clear();
    }

    pub fn ingest(&mut self, request_url: &Url, headers: impl IntoIterator<Item = impl AsRef<str>>) {
        let host = request_url.host_str().unwrap_or("").to_string();
        for header in headers {
            let Some(cookie) = parse_set_cookie(header.as_ref(), &host) else {
                continue;
            };
            let key = format!("{}|{}", cookie.name, cookie.scope_key());
            let dead = cookie.value.is_empty()
                || cookie.expires.is_some_and(|t| t <= SystemTime::now());
            if dead {
                self.cookies.remove(&key);
            } else {
                self.cookies.insert(key, cookie);
            }
        }
    }

    pub fn header_for(&self, url: &Url) -> String {
        let host = url.host_str().unwrap_or("");
        let path = if url.path().is_empty() { "/" } else { url.path() };
        let mut names: Vec<&str> = Vec::new();
        let mut vals: HashMap<&str, &str> = HashMap::new();
        for cookie in self.cookies.values() {
            if !cookie.alive() || !cookie.matches(host, path, url.scheme()) {
                continue;
            }
            if vals.contains_key(cookie.name.as_str()) {
                continue;
            }
            names.push(cookie.name.as_str());
            vals.insert(cookie.name.as_str(), cookie.value.as_str());
        }
        names.sort_unstable();
        names
            .into_iter()
            .map(|name| format!("{name}={}", vals[name]))
            .collect::<Vec<_>>()
            .join("; ")
    }

    pub fn has_alive(&self, name: &str) -> bool {
        self.cookies
            .values()
            .any(|cookie| cookie.name == name && cookie.alive() && !cookie.value.is_empty())
    }

    pub fn set_manual(&mut self, header: &str) {
        self.cookies.clear();
        let expires = SystemTime::now() + Duration::from_secs(12 * 3600);
        for part in header.split(';') {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            let Some((name, value)) = part.split_once('=') else {
                continue;
            };
            let name = name.trim();
            if name.is_empty() {
                continue;
            }
            let cookie = Stored {
                name: name.to_string(),
                value: value.to_string(),
                domain: "cnki.net".to_string(),
                host: String::new(),
                host_only: false,
                path: "/".to_string(),
                secure: false,
                expires: Some(expires),
            };
            let key = format!("{}|{}", cookie.name, cookie.scope_key());
            self.cookies.insert(key, cookie);
        }
    }
}

impl Stored {
    fn scope_key(&self) -> String {
        if self.host_only {
            format!("host:{}", self.host)
        } else {
            format!("dom:{}", self.domain)
        }
    }

    fn alive(&self) -> bool {
        self.expires.is_none_or(|t| t > SystemTime::now())
    }

    fn matches(&self, host: &str, path: &str, scheme: &str) -> bool {
        if self.secure && scheme != "https" {
            return false;
        }
        let host = host.trim_end_matches('.').to_ascii_lowercase();
        if self.host_only {
            if host != self.host.to_ascii_lowercase() {
                return false;
            }
        } else if !domain_match(&host, &self.domain) {
            return false;
        }
        path_match(path, &self.path)
    }
}

pub fn domain_match(host: &str, domain: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    let domain = domain.trim_start_matches('.').to_ascii_lowercase();
    if host.is_empty() || domain.is_empty() {
        return false;
    }
    host == domain || host.ends_with(&format!(".{domain}"))
}

pub fn path_match(req_path: &str, cookie_path: &str) -> bool {
    if cookie_path.is_empty() || cookie_path == "/" {
        return true;
    }
    if req_path == cookie_path {
        return true;
    }
    if let Some(rest) = req_path.strip_prefix(cookie_path) {
        if cookie_path.ends_with('/') {
            return true;
        }
        return rest.starts_with('/');
    }
    false
}

fn parse_set_cookie(header: &str, host: &str) -> Option<Stored> {
    let mut parts = header.split(';');
    let first = parts.next()?.trim();
    let (name, value) = first.split_once('=')?;
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    let mut cookie = Stored {
        name: name.to_string(),
        value: value.to_string(),
        domain: String::new(),
        host: host.to_string(),
        host_only: true,
        path: "/".to_string(),
        secure: false,
        expires: None,
    };
    let mut saw_max_age = false;
    for attr in parts {
        let attr = attr.trim();
        if attr.is_empty() {
            continue;
        }
        let (key, raw) = attr.split_once('=').unwrap_or((attr, ""));
        let key = key.trim().to_ascii_lowercase();
        let val = raw.trim();
        match key.as_str() {
            "domain" if !val.is_empty() => {
                cookie.domain = val.trim_start_matches('.').to_ascii_lowercase();
                cookie.host_only = false;
            }
            "path" if !val.is_empty() => cookie.path = val.to_string(),
            "secure" => cookie.secure = true,
            "max-age" => {
                saw_max_age = true;
                cookie.expires = parse_max_age(val);
            }
            "expires" if !saw_max_age => {
                cookie.expires = parse_http_date(val).or(cookie.expires);
            }
            _ => {}
        }
    }
    Some(cookie)
}

fn parse_max_age(val: &str) -> Option<SystemTime> {
    if val.starts_with('-') {
        return Some(UNIX_EPOCH);
    }
    let sec: u64 = val.parse().ok()?;
    if sec == 0 {
        return Some(UNIX_EPOCH);
    }
    Some(SystemTime::now() + Duration::from_secs(sec))
}

fn parse_http_date(val: &str) -> Option<SystemTime> {
    httpdate::parse_http_date(val).ok()
}
