use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use regex::Regex;
use scraper::Html;
use sha1::{Digest, Sha1};
use serde::Serialize;
use serde_json::Value;
use url::Url;

use crate::error::{Error, Result};
use crate::http::{self, looks_like_login, looks_like_verify};
use crate::paths;
use crate::search::{self, select, select_in, text_of, year_in};
use crate::session::{self, KNS_HOME};

const ONLINE_FIRST: &str = "网络首发";

#[derive(Debug, Clone, Serialize)]
pub struct PaperInfo {
    #[serde(rename = "Title")]
    pub title: String,
    #[serde(rename = "Authors")]
    pub authors: Vec<String>,
    #[serde(rename = "Keywords")]
    pub keywords: Vec<String>,
    #[serde(rename = "HasPDF")]
    pub has_pdf: bool,
    #[serde(skip)]
    pub caj: String,
    #[serde(skip)]
    pub pdf: String,
    #[serde(rename = "HTML")]
    pub html: String,
    #[serde(rename = "Abstract")]
    pub abstract_text: String,
    #[serde(rename = "Year")]
    pub year: i32,
    #[serde(rename = "OnlineFirst")]
    pub online_first: bool,
    #[serde(rename = "Journal")]
    pub journal: String,
    #[serde(rename = "Volume")]
    pub volume: String,
    #[serde(rename = "Issue")]
    pub issue: String,
    #[serde(rename = "Pages")]
    pub pages: String,
    #[serde(rename = "DOI")]
    pub doi: String,
    #[serde(rename = "URL")]
    pub url: String,
    #[serde(rename = "Filename", default)]
    pub filename: String,
    #[serde(rename = "DbCode", default)]
    pub dbcode: String,
    #[serde(rename = "Affiliations", default)]
    pub affiliations: Vec<String>,
    #[serde(rename = "Funds", default)]
    pub funds: Vec<String>,
    #[serde(rename = "Classifications", default)]
    pub classifications: Vec<String>,
    #[serde(rename = "Corresponding", default)]
    pub corresponding: Vec<String>,
}

impl PaperInfo {
    pub fn blank() -> Self {
        Self::empty()
    }

    fn empty() -> Self {
        Self {
            title: String::new(),
            authors: Vec::new(),
            keywords: Vec::new(),
            has_pdf: false,
            caj: String::new(),
            pdf: String::new(),
            html: String::new(),
            abstract_text: String::new(),
            year: 0,
            online_first: false,
            journal: String::new(),
            volume: String::new(),
            issue: String::new(),
            pages: String::new(),
            doi: String::new(),
            url: String::new(),
            filename: String::new(),
            dbcode: String::new(),
            affiliations: Vec::new(),
            funds: Vec::new(),
            classifications: Vec::new(),
            corresponding: Vec::new(),
        }
    }
}

pub async fn paper_info(href: &str) -> Result<PaperInfo> {
    load_with(href, None).await
}

pub async fn paper_info_kept(href: &str, task: &paths::TaskDir) -> Result<PaperInfo> {
    load_with(href, Some(task)).await
}

async fn load_with(href: &str, task: Option<&paths::TaskDir>) -> Result<PaperInfo> {
    match load_info(href, task).await {
        Err(Error::CookieExpired) => {
            session::refresh().await?;
            load_info(href, task).await
        }
        other => other,
    }
}

async fn load_info(href: &str, task: Option<&paths::TaskDir>) -> Result<PaperInfo> {
    let resp = http::get(href, KNS_HOME).await?;
    if let Some(task) = task {
        task.write("detail.html", &resp.body)?;
    }
    let body = String::from_utf8_lossy(&resp.body).into_owned();
    let doc = Html::parse_document(&body);
    let has_paper = !select(&doc, "div.wx-tit h1, #abstract_text, #pdfDown, #cajDown").is_empty();
    if !has_paper {
        if looks_like_verify(&body) {
            return Err(Error::Blocked);
        }
        if looks_like_login(&body) {
            return Err(Error::CookieExpired);
        }
        return Err(Error::msg(format!(
            "详情页不是论文页 (HTTP {}, 长度 {})",
            resp.status,
            body.len()
        )));
    }
    let mut info = PaperInfo::empty();
    if let Some(h1) = select(&doc, "div.wx-tit h1").into_iter().next() {
        info.title = text_of(h1);
    }
    let author_html = select(&doc, "#authorpart")
        .into_iter()
        .next()
        .map(|el| el.inner_html())
        .unwrap_or_default();
    info.authors = Vec::new();
    for link in select(&doc, "#authorpart a") {
        let name = text_of(link);
        if name.is_empty() {
            continue;
        }
        if corresponding_mark(&author_html, &name) {
            info.corresponding.push(name.clone());
        }
        info.authors.push(name);
    }
    info.keywords = keywords(select(&doc, "p.keywords").into_iter().next());
    if let Some(node) = select(&doc, "#abstract_text").into_iter().next() {
        let value = node.attr("value").unwrap_or("").trim();
        if !value.is_empty() {
            info.abstract_text = html_unescape(value);
        }
    }
    if info.abstract_text.is_empty() {
        if let Some(summary) = select(&doc, "#ChDivSummary").into_iter().next() {
            info.abstract_text = text_of(summary);
        }
    }
    info.pdf = abs_ref(href, &attr_href(select(&doc, "#pdfDown").into_iter().next()));
    info.has_pdf = !info.pdf.is_empty();
    info.caj = abs_ref(href, &attr_href(select(&doc, "#cajDown").into_iter().next()));
    info.html = abs_ref(href, &attr_href(select(&doc, ".btn-html a").into_iter().next()));
    let top = select(&doc, "div.top-tip")
        .into_iter()
        .next()
        .map(text_of)
        .unwrap_or_default();
    let head = select(&doc, "div.head-time")
        .into_iter()
        .next()
        .map(text_of)
        .unwrap_or_default();
    let (year, online) = pick_year(&top, &head);
    info.year = year;
    info.online_first = online;
    info.url = href.to_string();
    fill_publication(&doc, &top, &mut info);
    fill_catalog(&doc, &mut info);
    fill_ids(&body, &mut info);
    if info.filename.is_empty() {
        info.filename = format!("H{}", &short_id(href));
    }
    if info.dbcode.is_empty() {
        info.dbcode = "CJFQ".to_string();
    }
    Ok(info)
}

fn attr_href(el: Option<scraper::ElementRef>) -> String {
    let Some(el) = el else {
        return String::new();
    };
    let href = el.attr("href").unwrap_or("").trim();
    if href.is_empty() || href.starts_with("javascript:") {
        String::new()
    } else {
        href.to_string()
    }
}

pub fn abs_ref(base: &str, href: &str) -> String {
    if href.is_empty() {
        return String::new();
    }
    if href.starts_with("http://") || href.starts_with("https://") {
        return href.to_string();
    }
    Url::parse(base)
        .ok()
        .and_then(|base| base.join(href).ok())
        .map(|url| url.to_string())
        .unwrap_or_else(|| href.to_string())
}

fn keywords(el: Option<scraper::ElementRef>) -> Vec<String> {
    let Some(el) = el else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for link in select_in(el, "a") {
        push_keyword(&mut out, &mut seen, text_of(link));
    }
    if !out.is_empty() {
        return out;
    }
    for part in text_of(el).split([';', '；']) {
        push_keyword(&mut out, &mut seen, part.to_string());
    }
    out
}

fn push_keyword(out: &mut Vec<String>, seen: &mut std::collections::HashSet<String>, raw: String) {
    let text = raw
        .trim_matches(|c: char| matches!(c, ';' | '；' | ',' | '，' | ' '))
        .trim();
    if text.is_empty() || !seen.insert(text.to_string()) {
        return;
    }
    out.push(text.to_string());
}

pub fn pick_year(top: &str, head: &str) -> (i32, bool) {
    let src = if year_in(top) == 0 { head } else { top };
    (year_in(src), head.contains(ONLINE_FIRST))
}

fn fill_publication(doc: &Html, top_text: &str, info: &mut PaperInfo) {
    if let Some(tip) = select(doc, "div.top-tip").into_iter().next() {
        for link in select_in(tip, "a") {
            if !info.journal.is_empty() {
                break;
            }
            let text = text_of(link).trim_matches(|c: char| matches!(c, '.' | '。' | ' ')).to_string();
            if text.is_empty() || text.contains("查看") || text.contains("帮助") {
                continue;
            }
            info.journal = text;
        }
    }
    let text = top_text.replace("查看该刊数据库收录来源", "");
    if info.journal.is_empty() {
        if let Some(pos) = year_pos(&text) {
            let name = text[..pos].trim_matches(|c: char| matches!(c, '.' | '。' | ',' | '，' | ' '));
            if !name.is_empty() && !name.contains("查看") {
                info.journal = name.to_string();
            }
        }
    }
    static PUB: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let pub_re = PUB.get_or_init(|| {
        Regex::new(r"(?:19|20)\d{2}\s*[,，]\s*(\d+)\s*[（(]\s*([^)）]+)\s*[)）]\s*[:：]\s*([0-9A-Za-z]+(?:\s*[-–—~～]\s*[0-9A-Za-z]+)?)")
            .expect("pub")
    });
    if let Some(caps) = pub_re.captures(&text) {
        info.volume = caps.get(1).map(|m| m.as_str().to_string()).unwrap_or_default();
        info.issue = caps.get(2).map(|m| m.as_str().trim().to_string()).unwrap_or_default();
        info.pages = caps.get(3).map(|m| m.as_str().trim().to_string()).unwrap_or_default();
    }
    info.doi = find_doi(doc);
}

fn year_pos(text: &str) -> Option<usize> {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"(?:19|20)\d{2}").expect("year"));
    re.find(text).map(|m| m.start())
}

fn find_doi(doc: &Html) -> String {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"10\.\d{4,9}/[-._;()/:A-Za-z0-9]+").expect("doi"));
    for row in select(doc, "div.row, li") {
        let label = select_in(row, ".rowtit")
            .into_iter()
            .next()
            .map(text_of)
            .unwrap_or_default();
        if label.to_ascii_uppercase().contains("DOI") {
            if let Some(found) = re.find(&text_of(row)) {
                return trim_doi(found.as_str());
            }
        }
    }
    select(doc, "div.brief")
        .into_iter()
        .next()
        .and_then(|el| re.find(&text_of(el)).map(|m| trim_doi(m.as_str())))
        .unwrap_or_default()
}

fn trim_doi(value: &str) -> String {
    value.trim_end_matches(['.', ',', ';', ')', ']']).to_string()
}

fn html_unescape(value: &str) -> String {
    value
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
}

pub async fn main_body(href: &str) -> Result<String> {
    let params = body_params(href).await?;
    let url = format!(
        "https://kns.cnki.net/nzkhtml/knsread/litNotes/getPaperInfo?fileName={}&tableName={}&dbCode={}&invoice={}",
        params.file_name, params.table_name, params.db_code, params.invoice
    );
    let resp = http::get(&url, href).await?;
    restore_article(&String::from_utf8_lossy(&resp.body))
}

struct BodyParams {
    invoice: String,
    file_name: String,
    table_name: String,
    db_code: String,
}

async fn body_params(href: &str) -> Result<BodyParams> {
    let first = redirect_of(href).await?;
    if first.is_empty() {
        return Err(Error::msg("在线阅读页没有跳转"));
    }
    let next = redirect_of(&first).await?;
    if next.is_empty() {
        return Err(Error::msg("在线阅读页第二次跳转失败"));
    }
    let url = Url::parse(&next).map_err(|err| Error::msg(format!("在线阅读地址无效: {err}")))?;
    let q = url.query_pairs();
    let mut map = std::collections::HashMap::new();
    for (k, v) in q {
        map.insert(k.to_string(), v.to_string());
    }
    Ok(BodyParams {
        invoice: urlencoding_escape(map.get("invoice").map(String::as_str).unwrap_or("")),
        file_name: map.get("fileName").cloned().unwrap_or_default(),
        table_name: map.get("tableName").cloned().unwrap_or_default(),
        db_code: map.get("dbCode").cloned().unwrap_or_default(),
    })
}

fn urlencoding_escape(value: &str) -> String {
    form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

async fn redirect_of(href: &str) -> Result<String> {
    let resp = http::get_once(href).await?;
    if resp.location.is_empty() {
        return Ok(String::new());
    }
    Ok(abs_ref(href, &resp.location))
}

fn restore_article(raw: &str) -> Result<String> {
    let value: Value = serde_json::from_str(raw)
        .map_err(|err| Error::msg(format!("JSON 解析失败: {err}")))?;
    if value.get("success").and_then(Value::as_bool) != Some(true) {
        return Err(Error::msg("在线阅读接口返回失败"));
    }
    let content = &value["content"];
    let mut chapters = content
        .get("catalogInfos")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    chapters.sort_by_key(|item| item.get("orderNum").and_then(Value::as_i64).unwrap_or(0));
    let mut out = String::new();
    if let Some(title) = content.get("title").and_then(Value::as_str) {
        if !title.is_empty() {
            out.push_str(title);
            out.push_str("\n\n");
        }
    }
    for chapter in chapters {
        if let Some(title) = chapter.get("cataTitle").and_then(Value::as_str) {
            out.push_str(title);
            out.push('\n');
        }
        if let Some(body) = chapter.get("content").and_then(Value::as_str) {
            out.push_str(&strip_html(body));
            out.push_str("\n\n");
        }
    }
    Ok(out)
}

fn strip_html(raw: &str) -> String {
    static TAG: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let tag = TAG.get_or_init(|| Regex::new(r"<[^>]+>").expect("tag"));
    let text = html_unescape(raw);
    let text = tag.replace_all(&text, "");
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

struct Factor {
    composite: f64,
    comprehensive: f64,
    failed: bool,
    expire: Instant,
}

static FACTORS: Mutex<Option<HashMap<String, Factor>>> = Mutex::new(None);

fn corresponding_mark(block: &str, name: &str) -> bool {
    let Some(pos) = block.find(name) else {
        return false;
    };
    let rest = &block[pos + name.len()..];
    let tail: String = rest.chars().take(48).collect();
    tail.contains('＊')
        || tail.contains('*')
        || tail.contains("通讯")
        || tail.to_ascii_lowercase().contains("corr")
}

fn fill_catalog(doc: &Html, info: &mut PaperInfo) {
    info.affiliations = select(doc, "div.orgn a, h3.orgn a, .orgn a")
        .into_iter()
        .map(text_of)
        .map(|name| name.trim_matches(|c: char| matches!(c, ';' | '；' | ',' | '，' | ' ')).to_string())
        .filter(|name| !name.is_empty())
        .collect();
    for row in select(doc, "div.row, li") {
        let label = select_in(row, ".rowtit")
            .into_iter()
            .next()
            .map(text_of)
            .unwrap_or_default();
        let mut value = text_of(row);
        if !label.is_empty() {
            value = value.replacen(&label, "", 1);
        }
        let value = value.trim().trim_matches(|c: char| matches!(c, ':' | '：' | ' ')).trim();
        if value.is_empty() {
            continue;
        }
        if label.contains("基金") {
            info.funds = split_list(value);
        } else if label.contains("分类号") {
            info.classifications = split_list(value);
        }
    }
}

fn split_list(value: &str) -> Vec<String> {
    let mut out = Vec::new();
    for part in value.split([';', '；']) {
        let text = part.trim().trim_matches(|c: char| matches!(c, ',' | '，' | ' '));
        if !text.is_empty() {
            out.push(text.to_string());
        }
    }
    out
}

fn fill_ids(body: &str, info: &mut PaperInfo) {
    if let Some(found) = hidden_value(body, "filename") {
        info.filename = found;
    }
    if let Some(found) = hidden_value(body, "dbcode") {
        info.dbcode = found;
    }
    if info.filename.is_empty() {
        info.filename = capture(
            body,
            r#"(?i)["']?filename["']?\s*[:=]\s*["']([A-Z][A-Z0-9]{5,})["']"#,
        );
    }
    if info.dbcode.is_empty() {
        info.dbcode = capture(body, r#"(?i)["']?dbcode["']?\s*[:=]\s*["']([A-Z]{2,8})["']"#);
    }
    if info.filename.is_empty() {
        info.filename = query_of(&info.pdf, "filename");
        if info.filename.is_empty() {
            info.filename = query_of(&info.pdf, "FileName");
        }
    }
    if info.dbcode.is_empty() {
        info.dbcode = query_of(&info.pdf, "dbcode");
        if info.dbcode.is_empty() {
            info.dbcode = query_of(&info.pdf, "DbCode");
        }
    }
}

fn hidden_value(body: &str, key: &str) -> Option<String> {
    let patterns = [
        format!(r#"(?i)id=["'][^"']*{key}[^"']*["'][^>]*value=["']([^"']+)["']"#),
        format!(r#"(?i)value=["']([^"']+)["'][^>]*id=["'][^"']*{key}[^"']*["']"#),
    ];
    for pattern in patterns {
        let found = capture(body, &pattern);
        if !found.is_empty() {
            return Some(found);
        }
    }
    None
}

fn capture(text: &str, pattern: &str) -> String {
    let Ok(re) = Regex::new(pattern) else {
        return String::new();
    };
    re.captures(text)
        .and_then(|caps| caps.get(1))
        .map(|item| item.as_str().trim().to_string())
        .unwrap_or_default()
}

fn query_of(url: &str, key: &str) -> String {
    Url::parse(url)
        .ok()
        .and_then(|parsed| {
            parsed
                .query_pairs()
                .find(|(name, _)| name.eq_ignore_ascii_case(key))
                .map(|(_, value)| value.into_owned())
        })
        .unwrap_or_default()
}

fn short_id(href: &str) -> String {
    let sum = Sha1::digest(href.as_bytes());
    sum.iter().take(8).map(|byte| format!("{byte:02x}")).collect()
}

pub async fn source_factors(href: &str) -> Result<(f64, f64)> {
    if let Some(hit) = cached_factor(href) {
        if hit.0 {
            return Err(Error::msg(format!("该期刊页此前未解析到评价信息: {href}")));
        }
        return Ok((hit.1, hit.2));
    }
    let resp = http::get(href, KNS_HOME).await?;
    let body = String::from_utf8_lossy(&resp.body).into_owned();
    let doc = Html::parse_document(&body);
    let eval = select(&doc, "ul#evaluateInfo");
    if eval.is_empty() {
        put_factor(href, 0.0, 0.0, true, Duration::from_secs(10 * 60));
        return Err(Error::msg(format!("未能从期刊页解析到评价信息: {href}")));
    }
    let (composite, comprehensive) = impact(eval[0]);
    put_factor(href, composite, comprehensive, false, Duration::from_secs(24 * 3600));
    Ok((composite, comprehensive))
}

fn impact(el: scraper::ElementRef) -> (f64, f64) {
    let mut composite = 0.0;
    let mut comprehensive = 0.0;
    for node in select_in(el, "p.hostUnit") {
        let label = select_in(node, "label")
            .into_iter()
            .next()
            .map(text_of)
            .unwrap_or_default();
        let value = select_in(node, "span")
            .into_iter()
            .next()
            .map(text_of)
            .unwrap_or_default();
        if label.contains("复合影响因子") {
            composite = value.parse().unwrap_or(0.0);
        }
        if label.contains("综合影响因子") {
            comprehensive = value.parse().unwrap_or(0.0);
        }
    }
    (composite, comprehensive)
}

fn cached_factor(href: &str) -> Option<(bool, f64, f64)> {
    let mut guard = FACTORS.lock().unwrap_or_else(|err| err.into_inner());
    let map = guard.get_or_insert_with(HashMap::new);
    let entry = map.get(href)?;
    if Instant::now() > entry.expire {
        map.remove(href);
        return None;
    }
    Some((entry.failed, entry.composite, entry.comprehensive))
}

fn put_factor(href: &str, composite: f64, comprehensive: f64, failed: bool, ttl: Duration) {
    let mut guard = FACTORS.lock().unwrap_or_else(|err| err.into_inner());
    guard.get_or_insert_with(HashMap::new).insert(
        href.to_string(),
        Factor {
            composite,
            comprehensive,
            failed,
            expire: Instant::now() + ttl,
        },
    );
}

pub async fn enrich(papers: &mut [search::Paper]) {
    let mut done: HashMap<String, (f64, f64)> = HashMap::new();
    for paper in papers.iter_mut() {
        if paper.source_link.is_empty() {
            continue;
        }
        if let Some(found) = done.get(&paper.source_link) {
            paper.source_composite_factor = found.0;
            paper.source_comprehensive_factor = found.1;
            continue;
        }
        if let Ok((composite, comprehensive)) = source_factors(&paper.source_link).await {
            done.insert(paper.source_link.clone(), (composite, comprehensive));
            paper.source_composite_factor = composite;
            paper.source_comprehensive_factor = comprehensive;
        }
    }
}
