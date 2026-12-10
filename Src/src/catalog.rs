use std::collections::{HashMap, HashSet};

use regex::Regex;
use scraper::ElementRef;
use url::Url;

use crate::error::{Error, Result};
use crate::http::{self, CnkiResponse};
use crate::logbuf;
use crate::paths;
use crate::search::{select, select_in, text_of};
use crate::session;
use crate::store::ListedPaper;

struct IssueRef {
    year: i32,
    issue: String,
    year_issue: String,
}

struct Page {
    body: String,
    url: String,
}

pub struct Catalog {
    pub pykm: String,
    pub name: String,
    pub papers: Vec<ListedPaper>,
}

pub struct Preview {
    pub pykm: String,
    pub name: String,
    pub years: Vec<i32>,
}

pub async fn preview(navi_url: &str) -> Result<Preview> {
    let (pykm, name, issues) = load_head(navi_url, None, None, 40).await?;
    let mut years: Vec<i32> = issues.iter().map(|issue| issue.year).collect();
    years.sort_unstable();
    years.dedup();
    years.reverse();
    Ok(Preview { pykm, name, years })
}

pub async fn collect(
    navi_url: &str,
    from_year: Option<i32>,
    to_year: Option<i32>,
    known_issue: &HashMap<i32, String>,
    filled: &HashSet<(i32, String)>,
) -> Result<Catalog> {
    let page_limit = if from_year.is_some() || to_year.is_some() { 40 } else { 8 };
    let (pykm, name, mut issues) = load_head(navi_url, from_year, to_year, page_limit).await?;
    issues.retain(|issue| {
        let in_span = from_year.is_none_or(|year| issue.year >= year)
            && to_year.is_none_or(|year| issue.year <= year);
        if !in_span {
            return false;
        }
        if !issue_filled(filled, issue.year, &issue.issue) {
            return true;
        }
        match known_issue.get(&issue.year) {
            Some(floor) => !issue_older(&issue.issue, floor),
            None => true,
        }
    });
    if issues.is_empty() {
        let span = match (from_year, to_year) {
            (Some(from), Some(to)) if from == to => format!("{from} 年"),
            (Some(from), Some(to)) => format!("{from}-{to}"),
            _ => String::new(),
        };
        if span.is_empty() || !known_issue.is_empty() {
            logbuf::line(format!("{name} 没有比已入库更新的年期"));
        } else {
            logbuf::line(format!("{name} 在 {span} 没有年期"));
        }
        return Ok(Catalog {
            pykm,
            name,
            papers: Vec::new(),
        });
    }
    logbuf::line(format!("{name} {pykm} 待读取 {} 个年期", issues.len()));
    let mut papers = Vec::new();
    let mut seen = HashSet::new();
    let mut pending = Vec::new();
    for (index, issue) in issues.iter().enumerate() {
        match take_issue(&pykm, &name, issue, navi_url, &mut papers, &mut seen).await? {
            IssueTake::Done => {}
            IssueTake::Missing => pending.push(index),
        }
    }
    if !pending.is_empty() {
        logbuf::line(format!(
            "{name} 有 {} 期没有目录, 重置这一年的指纹和会话后再取",
            pending.len()
        ));
        let finger = crate::http::reset_fingerprint()?;
        logbuf::line(format!("{name} 换用指纹 {finger}"));
        session::refresh().await?;
        let (_, _, fresh) = load_head(navi_url, from_year, to_year, page_limit).await?;
        for index in pending {
            let old = &issues[index];
            let Some(issue) = fresh.iter().find(|item| item.year == old.year && item.issue == old.issue) else {
                logbuf::line(format!(
                    "{name} {} 年 {} 期失败: 重置后没有再找到这一期",
                    old.year, old.issue
                ));
                continue;
            };
            match take_issue(&pykm, &name, issue, navi_url, &mut papers, &mut seen).await? {
                IssueTake::Done => {}
                IssueTake::Missing => {
                    logbuf::line(format!(
                        "{name} {} 年 {} 期失败: 这一期目录没有返回论文列表",
                        issue.year, issue.issue
                    ));
                }
            }
        }
    }
    Ok(Catalog { pykm, name, papers })
}

enum IssueTake {
    Done,
    Missing,
}

async fn take_issue(
    pykm: &str,
    name: &str,
    issue: &IssueRef,
    referer: &str,
    papers: &mut Vec<ListedPaper>,
    seen: &mut HashSet<String>,
) -> Result<IssueTake> {
    match fetch_issue(pykm, issue, referer).await {
        Ok(list) => {
            let mut added = 0;
            for paper in list {
                if seen.insert(paper.paper_id.clone()) {
                    papers.push(paper);
                    added += 1;
                }
            }
            logbuf::line(format!("{name} {} 年 {} 期 {added} 篇", issue.year, issue.issue));
            Ok(IssueTake::Done)
        }
        Err(Error::Blocked) => Err(Error::Blocked),
        Err(err) if missing_catalog(&err) => Ok(IssueTake::Missing),
        Err(err) => {
            logbuf::line(format!("{name} {} 年 {} 期失败: {err}", issue.year, issue.issue));
            Ok(IssueTake::Done)
        }
    }
}

fn missing_catalog(err: &Error) -> bool {
    err.to_string().contains("这一期目录没有返回论文列表")
}

async fn load_head(
    navi_url: &str,
    from_year: Option<i32>,
    to_year: Option<i32>,
    page_limit: usize,
) -> Result<(String, String, Vec<IssueRef>)> {
    session::check_login().await?;
    let first = navi_text(navi_url, navi_url, None).await?;
    if page_missing(&first.body) {
        return Err(Error::msg(format!("导航页不存在: {}", first.url)));
    }
    let (mut pykm, mut name) = identity(&first.body, &first.url)?;
    let mut time = hidden_value(&first.body, "time");
    let mut pcode = hidden_value(&first.body, "pCode");
    let mut htmls = vec![first.body];
    let detail = format!("https://navi.cnki.net/knavi/journals/{pykm}/detail");
    if let Ok(page) = navi_text(&detail, navi_url, None).await {
        if !page_missing(&page.body) {
            if let Ok((code, found)) = identity(&page.body, &page.url) {
                if pykm_from_input(&page.body).is_some() || (code != pykm && pykm_from_path(&page.url).is_some()) {
                    pykm = code;
                }
                if !found.is_empty() {
                    name = found;
                }
            }
            if time.is_empty() {
                time = hidden_value(&page.body, "time");
            }
            if pcode.is_empty() {
                pcode = hidden_value(&page.body, "pCode");
            }
            htmls.push(page.body);
        }
    }
    if pcode.is_empty() {
        pcode = "CJFD,CCJD".to_string();
    }
    if name.is_empty() {
        name = pykm.clone();
    }
    let mut issues = Vec::new();
    for html in &htmls {
        merge_issues(&mut issues, parse_issues(html));
    }
    for page_idx in 0..page_limit {
        if span_covered(&issues, from_year, to_year) {
            break;
        }
        let form = format!("pIdx={page_idx}&time={}&isEpublish=0&pcode={}", enc(&time), enc(&pcode));
        let url = format!("https://navi.cnki.net/knavi/journals/{pykm}/yearList");
        let Ok(page) = navi_text(&url, navi_url, Some(&form)).await else {
            break;
        };
        if page_missing(&page.body) {
            htmls.push(page.body);
            break;
        }
        let before = issues.len();
        merge_issues(&mut issues, parse_issues(&page.body));
        htmls.push(page.body);
        if issues.len() == before {
            break;
        }
    }
    if issues.is_empty() {
        if let Ok(dir) = paths::tmp_dir() {
            if let Some(html) = htmls.first() {
                let _ = std::fs::write(dir.join("navi-first.html"), html);
            }
            if let Some(html) = htmls.last() {
                let _ = std::fs::write(dir.join("navi-last.html"), html);
            }
        }
        if htmls.iter().any(|html| page_missing(html)) {
            return Err(Error::msg(format!(
                "{name} 的年期接口不存在 (pykm {pykm}, 需要带 time 的 yearList)"
            )));
        }
        let marks: usize = htmls.iter().map(|html| html.matches("No.").count()).sum();
        return Err(Error::msg(format!("{name} 没有解析到年期列表 (No. 出现 {marks} 次)")));
    }
    Ok((pykm, name, issues))
}

async fn fetch_issue(pykm: &str, issue: &IssueRef, referer: &str) -> Result<Vec<ListedPaper>> {
    let mut last = Error::msg("这一期目录没有返回论文列表");
    for attempt in 0..4 {
        if attempt > 0 {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
        match fetch_issue_once(pykm, issue, referer).await {
            Ok(list) => return Ok(list),
            Err(Error::Blocked) => return Err(Error::Blocked),
            Err(err) if missing_catalog(&err) => {
                last = err;
                if attempt + 1 < 4 {
                    logbuf::line(format!(
                        "{} 年 {} 期没有目录, {} 秒后重试",
                        issue.year,
                        issue.issue,
                        1
                    ));
                }
            }
            Err(err) => return Err(err),
        }
    }
    Err(last)
}

async fn fetch_issue_once(pykm: &str, issue: &IssueRef, referer: &str) -> Result<Vec<ListedPaper>> {
    let (mode, first) = first_issue_page(pykm, issue, referer).await?;
    let mut found = Vec::new();
    let mut seen = HashSet::new();
    let absorb = |body: &str, found: &mut Vec<ListedPaper>, seen: &mut HashSet<String>| -> usize {
        let mut added = 0;
        for paper in parse_papers(body, issue) {
            if seen.insert(paper.paper_id.clone()) {
                found.push(paper);
                added += 1;
            }
        }
        added
    };
    let added = absorb(&first, &mut found, &mut seen);
    if added == 0 {
        if let Ok(dir) = paths::tmp_dir() {
            let _ = std::fs::write(dir.join("issue-last.html"), &first);
        }
        return Ok(found);
    }
    for page in 1..12 {
        let body = request_issue(pykm, issue, page, referer, mode).await?;
        if absorb(&body, &mut found, &mut seen) == 0 {
            break;
        }
    }
    Ok(found)
}

async fn first_issue_page(pykm: &str, issue: &IssueRef, referer: &str) -> Result<(i32, String)> {
    let mut last_body = String::new();
    let mut last_err = None;
    for candidate in [2_i32, 1, 3] {
        match request_issue(pykm, issue, 0, referer, candidate).await {
            Ok(body) => {
                if catalog_ready(&body, issue) {
                    return Ok((candidate, body));
                }
                last_body = body;
                last_err = None;
            }
            Err(Error::Blocked) => return Err(Error::Blocked),
            Err(err) => last_err = Some(err),
        }
    }
    if let Ok(dir) = paths::tmp_dir() {
        if !last_body.is_empty() {
            let _ = std::fs::write(dir.join("issue-last.html"), &last_body);
        }
    }
    let count = article_count(&last_body).unwrap_or(0);
    if count > 0 {
        return Err(Error::msg(format!("目录写着 {count} 篇, 但没有解析到论文")));
    }
    Err(last_err.unwrap_or_else(|| Error::msg("这一期目录没有返回论文列表")))
}

fn catalog_ready(body: &str, issue: &IssueRef) -> bool {
    if page_missing(body) {
        return false;
    }
    if !parse_papers(body, issue).is_empty() {
        return true;
    }
    matches!(article_count(body), Some(0))
}

fn article_count(body: &str) -> Option<i32> {
    let patterns = [
        r#"(?i)<input\b[^>]*\bid\s*=\s*["']articleCount["'][^>]*\bvalue\s*=\s*["'](\d+)["']"#,
        r#"(?i)<input\b[^>]*\bvalue\s*=\s*["'](\d+)["'][^>]*\bid\s*=\s*["']articleCount["']"#,
    ];
    for pattern in patterns {
        let re = Regex::new(pattern).expect("count");
        if let Some(cap) = re.captures(body) {
            return cap[1].parse().ok();
        }
    }
    None
}

async fn request_issue(pykm: &str, issue: &IssueRef, page: i32, referer: &str, mode: i32) -> Result<String> {
    let year_issue = enc(&issue.year_issue);
    let issue_code = enc(&issue.issue);
    match mode {
        1 => {
            let url = format!(
                "https://navi.cnki.net/knavi/journals/{pykm}/papers?yearIssue={year_issue}&pageIdx={page}&pcode=CJFD,CCJD"
            );
            Ok(navi_text(&url, referer, None).await?.body)
        }
        2 => {
            let url = format!("https://navi.cnki.net/knavi/journals/{pykm}/papers");
            let form = format!("yearIssue={year_issue}&pageIdx={page}&isEpublish=0&pcode=CJFD,CCJD");
            Ok(navi_text(&url, referer, Some(&form)).await?.body)
        }
        _ => {
            let url = format!(
                "https://navi.cnki.net/knavi/JournalDetail/GetArticleList?year={}&issue={issue_code}&pykm={pykm}&pageIdx={page}&pcode=CJFD",
                issue.year
            );
            Ok(navi_text(&url, referer, None).await?.body)
        }
    }
}

async fn navi_text(url: &str, referer: &str, form: Option<&str>) -> Result<Page> {
    for attempt in 0..2 {
        let resp = match send(url, referer, form).await {
            Err(Error::CookieExpired) if attempt == 0 => {
                session::refresh().await?;
                continue;
            }
            other => other?,
        };
        let body = String::from_utf8_lossy(&resp.body).into_owned();
        if body.contains("<title>安全验证</title>") || body.contains("请完成安全验证") {
            return Err(Error::msg("人机验证没有通过, 这一页仍然是安全验证"));
        }
        let catalog = body.contains("s-dataList") || body.contains("CataLogContent") || body.contains("filename=");
        if http::looks_like_login(&body) && !catalog {
            if attempt == 0 {
                session::refresh().await?;
                continue;
            }
            return Err(Error::CookieExpired);
        }
        return Ok(Page { body, url: resp.url });
    }
    Err(Error::CookieExpired)
}

async fn send(url: &str, referer: &str, form: Option<&str>) -> Result<CnkiResponse> {
    let resp = if let Some(form) = form {
        http::post_form(url, form, referer).await?
    } else {
        http::get(url, referer).await?
    };
    if resp.status == 401 || resp.status == 403 {
        let text = String::from_utf8_lossy(&resp.body);
        if text.contains("/verify/") || text.contains("安全验证") || text.contains("-403") {
            return Err(Error::msg("人机验证没有通过, 接口仍返回访问受限"));
        }
        return Err(Error::Blocked);
    }
    Ok(resp)
}

fn identity(html: &str, page_url: &str) -> Result<(String, String)> {
    let pykm = pykm_from_input(html)
        .or_else(|| pykm_from_path(page_url))
        .or_else(|| pykm_of(html))
        .or_else(|| pykm_of(page_url))
        .ok_or_else(|| Error::msg("没有从导航页解析到期刊代码"))?;
    let name = name_of(html).unwrap_or_default();
    Ok((pykm, name))
}

fn pykm_from_input(html: &str) -> Option<String> {
    let code = hidden_value(html, "pykm").to_ascii_uppercase();
    valid_pykm(&code).then_some(code)
}

fn hidden_value(html: &str, id: &str) -> String {
    let patterns = [
        format!(r#"(?i)<input\b[^>]*\bid\s*=\s*["']{id}["'][^>]*\bvalue\s*=\s*["']([^"']*)["']"#),
        format!(r#"(?i)<input\b[^>]*\bvalue\s*=\s*["']([^"']*)["'][^>]*\bid\s*=\s*["']{id}["']"#),
    ];
    for pattern in patterns {
        let re = Regex::new(&pattern).expect("input");
        if let Some(cap) = re.captures(html) {
            return cap[1].trim().to_string();
        }
    }
    String::new()
}

fn page_missing(html: &str) -> bool {
    html.contains("页面不存在") || html.contains("已被删除")
}

fn pykm_from_path(url: &str) -> Option<String> {
    let re = Regex::new(r"(?i)/journals/([A-Za-z][A-Za-z0-9]{1,15})/").expect("path");
    let code = re.captures(url)?.get(1)?.as_str().to_ascii_uppercase();
    valid_pykm(&code).then_some(code)
}

fn pykm_of(text: &str) -> Option<String> {
    let patterns = [
        r#"(?i)(?:pykm|baseid|base_id|journalcode)\s*["':=]{1,6}\s*([A-Za-z][A-Za-z0-9]{1,15})"#,
        r#"(?i)/journals/([A-Za-z][A-Za-z0-9]{1,15})/"#,
        r#"(?i)[?&]pykm=([A-Za-z][A-Za-z0-9]{1,15})"#,
    ];
    for pattern in patterns {
        let re = Regex::new(pattern).expect("pykm");
        for cap in re.captures_iter(text) {
            let code = cap[1].to_ascii_uppercase();
            if valid_pykm(&code) {
                return Some(code);
            }
        }
    }
    None
}

fn valid_pykm(code: &str) -> bool {
    const SKIP: &[&str] = &[
        "DETAIL", "INDEX", "PAPERS", "YEARLIST", "KNAVI", "SEARCH", "CJFD", "CJFQ", "CCJD", "JOURNAL", "JOURNALS",
        "ARTICLE", "ABSTRACT", "TYPE", "VALUE", "INPUT", "TITLE", "NAME", "CLASS",
    ];
    (2..=16).contains(&code.len()) && code.chars().all(|ch| ch.is_ascii_alphanumeric()) && !SKIP.contains(&code)
}

fn name_of(html: &str) -> Option<String> {
    let doc = scraper::Html::parse_document(html);
    for query in ["h1", "h3", "h2"] {
        for el in select(&doc, query) {
            let text = squash(&text_of(el));
            if good_name(&text) {
                return Some(text);
            }
        }
    }
    let re = Regex::new(r"(?is)<title>\s*([^<]+)</title>").expect("title");
    let title = re.captures(html).map(|cap| squash(&cap[1])).unwrap_or_default();
    let title = title.split(['-', '_', '|']).next().unwrap_or(title.as_str()).trim();
    let title = title.trim_end_matches("中国知网").trim();
    good_name(title).then(|| title.to_string())
}

fn good_name(text: &str) -> bool {
    let count = text.chars().count();
    (2..=40).contains(&count)
        && !text.contains("安全验证")
        && !text.contains("登录")
        && text != "中国知网"
        && text != "出版来源导航"
}

fn parse_issues(html: &str) -> Vec<IssueRef> {
    let doc = scraper::Html::parse_document(html);
    let mut out = Vec::new();
    for dl in select(&doc, "dl") {
        let year = year_of_dl(dl);
        if year == 0 {
            continue;
        }
        for anchor in select_in(dl, "a") {
            if let Some(issue) = issue_from_anchor(year, anchor) {
                out.push(issue);
            }
        }
    }
    if out.is_empty() {
        out.extend(issues_from_regex(html));
    }
    apply_issue_tokens(html, &mut out);
    dedup_issues(out)
}

fn apply_issue_tokens(html: &str, issues: &mut [IssueRef]) {
    let tokens = issue_tokens(html);
    for issue in issues {
        let Some(token) = tokens.get(&(issue.year, issue.issue.clone())) else {
            continue;
        };
        if token.len() > issue.year_issue.len() {
            issue.year_issue = token.clone();
        }
    }
}

fn issue_tokens(html: &str) -> HashMap<(i32, String), String> {
    let patterns = [
        r#"(?i)<a\b[^>]*?\bid\s*=\s*["']yq((?:19|20)\d{2})([0-9A-Za-z]{1,4})["'][^>]*?\bvalue\s*=\s*["']([^"']{20,})["']"#,
        r#"(?i)<a\b[^>]*?\bvalue\s*=\s*["']([^"']{20,})["'][^>]*?\bid\s*=\s*["']yq((?:19|20)\d{2})([0-9A-Za-z]{1,4})["']"#,
    ];
    let mut out = HashMap::new();
    for (index, pattern) in patterns.iter().enumerate() {
        let re = Regex::new(pattern).expect("token");
        for cap in re.captures_iter(html) {
            let (year_text, issue_text, token) = if index == 0 {
                (cap.get(1), cap.get(2), cap.get(3))
            } else {
                (cap.get(2), cap.get(3), cap.get(1))
            };
            let Some(year_text) = year_text else { continue };
            let Some(issue_text) = issue_text else { continue };
            let Some(token) = token else { continue };
            let year: i32 = year_text.as_str().parse().unwrap_or(0);
            let issue = pad_issue(issue_text.as_str());
            if (1900..=2100).contains(&year) && !issue.is_empty() {
                out.insert((year, issue), token.as_str().to_string());
            }
        }
    }
    out
}

fn issue_filled(filled: &HashSet<(i32, String)>, year: i32, issue: &str) -> bool {
    if filled.contains(&(year, issue.to_string())) {
        return true;
    }
    let Ok(number) = issue.parse::<i32>() else {
        return false;
    };
    filled.contains(&(year, number.to_string())) || filled.contains(&(year, format!("{number:02}")))
}

fn year_of_dl(dl: ElementRef) -> i32 {
    let dts = select_in(dl, "dt");
    let Some(dt) = dts.first() else {
        return 0;
    };
    let text = squash(&text_of(*dt));
    if let Ok(year) = text.parse::<i32>() {
        if (1900..=2100).contains(&year) {
            return year;
        }
    }
    if text.chars().count() > 12 {
        return 0;
    }
    find_year(&text).unwrap_or(0)
}

fn issue_from_anchor(year: i32, anchor: ElementRef) -> Option<IssueRef> {
    let label = squash(&text_of(anchor));
    if label.is_empty() && anchor.attr("value").is_none() {
        return None;
    }
    let value = anchor.attr("value").unwrap_or("").trim().to_string();
    let href = anchor.attr("href").unwrap_or("");
    let from_href = query_param(href, "yearIssue");
    let year_issue = if !value.is_empty() && value.chars().count() < 512 {
        value
    } else {
        from_href
    };
    let mut issue = normalize_issue(&label);
    if issue.is_empty() {
        issue = issue_from_value(&year_issue);
    }
    if issue.is_empty() || issue.parse::<i32>().ok() == Some(year) {
        return None;
    }
    let year_issue = if year_issue.is_empty() {
        default_year_issue(year, &issue)
    } else {
        year_issue
    };
    Some(IssueRef { year, issue, year_issue })
}

fn issues_from_regex(html: &str) -> Vec<IssueRef> {
    let re = Regex::new(r#"(?i)value\s*=\s*["']((?:19|20)\d{2}[_-]?[0-9A-Za-z]{1,4})["']"#).expect("value");
    let mut out = Vec::new();
    for cap in re.captures_iter(html) {
        let value = &cap[1];
        let year: i32 = value.chars().take(4).collect::<String>().parse().unwrap_or(0);
        if !(1900..=2100).contains(&year) {
            continue;
        }
        let issue = issue_from_value(value);
        if issue.is_empty() {
            continue;
        }
        out.push(IssueRef {
            year,
            issue,
            year_issue: value.to_string(),
        });
    }
    out
}

fn normalize_issue(text: &str) -> String {
    let text = text.trim();
    if text.is_empty() || matches!(text, "更多" | "上一页" | "下一页" | "下页" | "上页" | "首页") {
        return String::new();
    }
    if text.contains("网络首发") {
        return "网络首发".to_string();
    }
    if text.contains("增刊") && text.chars().count() <= 8 {
        return "增刊".to_string();
    }
    let no = Regex::new(r"(?i)^no\.?\s*([0-9]{1,3}|[sz]\d{1,2})$").expect("no");
    if let Some(cap) = no.captures(text) {
        return pad_issue(&cap[1]);
    }
    let qi = Regex::new(r"第?\s*([0-9]{1,3}|[SsZz]\d{1,2})\s*期").expect("qi");
    if let Some(cap) = qi.captures(text) {
        return pad_issue(&cap[1]);
    }
    if text.chars().count() > 8 || text.contains('年') || text.contains("http") {
        return String::new();
    }
    if text.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '.') {
        return pad_issue(text.trim_start_matches("No.").trim_start_matches('.'));
    }
    String::new()
}

fn issue_from_value(value: &str) -> String {
    let value = value.trim();
    if let Some((_, rest)) = value.split_once('_').or_else(|| value.split_once('-')) {
        return pad_issue(rest);
    }
    let re = Regex::new(r"^(?:19|20)\d{2}([0-9]{2}|[SsZz]\d{1,2})$").expect("yi");
    if let Some(cap) = re.captures(value) {
        return pad_issue(&cap[1]);
    }
    String::new()
}

fn pad_issue(text: &str) -> String {
    let text = text.trim();
    if let Ok(number) = text.parse::<i32>() {
        if (0..100).contains(&number) {
            return format!("{number:02}");
        }
    }
    text.to_ascii_uppercase()
}

fn issue_older(issue: &str, floor: &str) -> bool {
    match (issue.parse::<i32>(), floor.parse::<i32>()) {
        (Ok(left), Ok(right)) => left < right,
        _ => issue < floor,
    }
}

fn default_year_issue(year: i32, issue: &str) -> String {
    if issue.chars().all(|ch| ch.is_ascii_digit()) {
        format!("{year}{issue}")
    } else {
        format!("{year}_{issue}")
    }
}

fn find_year(text: &str) -> Option<i32> {
    let re = Regex::new(r"(19|20)\d{2}").expect("year");
    re.find(text).and_then(|item| item.as_str().parse().ok()).filter(|year| (1900..=2100).contains(year))
}

fn span_covered(issues: &[IssueRef], from_year: Option<i32>, to_year: Option<i32>) -> bool {
    if from_year.is_none() && to_year.is_none() {
        return false;
    }
    let mut min_year = i32::MAX;
    let mut max_year = i32::MIN;
    for issue in issues {
        min_year = min_year.min(issue.year);
        max_year = max_year.max(issue.year);
    }
    if min_year == i32::MAX {
        return false;
    }
    from_year.is_none_or(|year| min_year <= year) && to_year.is_none_or(|year| max_year >= year)
}

fn merge_issues(into: &mut Vec<IssueRef>, extra: Vec<IssueRef>) {
    into.extend(extra);
    let merged = std::mem::take(into);
    *into = dedup_issues(merged);
}

fn dedup_issues(items: Vec<IssueRef>) -> Vec<IssueRef> {
    let mut index: HashMap<(i32, String), usize> = HashMap::new();
    let mut out: Vec<IssueRef> = Vec::new();
    for item in items {
        let key = (item.year, item.issue.clone());
        if let Some(&pos) = index.get(&key) {
            if item.year_issue.len() > out[pos].year_issue.len() {
                out[pos].year_issue = item.year_issue;
            }
            continue;
        }
        index.insert(key, out.len());
        out.push(item);
    }
    out.sort_by(|a, b| b.year.cmp(&a.year).then_with(|| b.issue.cmp(&a.issue)));
    out
}

fn parse_papers(html: &str, issue: &IssueRef) -> Vec<ListedPaper> {
    let doc = scraper::Html::parse_document(html);
    let mut rows = select(&doc, "dd.row");
    if rows.is_empty() {
        rows = select(&doc, "#CataLogContent dd");
    }
    if rows.is_empty() {
        rows = select(&doc, "dd");
    }
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for row in rows {
        if let Some(paper) = paper_from_row(row, issue) {
            if seen.insert(paper.paper_id.clone()) {
                out.push(paper);
            }
        }
    }
    if out.is_empty() {
        for anchor in select(&doc, "a") {
            if let Some(paper) = paper_from_anchor(anchor, issue) {
                if seen.insert(paper.paper_id.clone()) {
                    out.push(paper);
                }
            }
        }
    }
    out
}

fn paper_from_row(row: ElementRef, issue: &IssueRef) -> Option<ListedPaper> {
    let (title, href) = title_and_href(row);
    let mut paper_id = encrypt_id(row);
    if paper_id.is_empty() {
        paper_id = filename_of(&href);
    }
    if !looks_like_id(&paper_id) {
        return None;
    }
    Some(listed(paper_id, title, href, issue))
}

fn paper_from_anchor(anchor: ElementRef, issue: &IssueRef) -> Option<ListedPaper> {
    let href = anchor.attr("href").unwrap_or("").trim().to_string();
    if !useful_href(&href) {
        return None;
    }
    let paper_id = filename_of(&href);
    if !looks_like_id(&paper_id) {
        return None;
    }
    Some(listed(paper_id, squash(&text_of(anchor)), href, issue))
}

fn listed(paper_id: String, title: String, href: String, issue: &IssueRef) -> ListedPaper {
    let dbcode = map_dbcode(&query_param(&href, "dbcode"));
    let title = usable_title(&title, &paper_id);
    let href = if useful_href(&href) {
        absolute(&href)
    } else {
        format!("https://kns.cnki.net/kcms/detail/detail.aspx?dbcode={dbcode}&filename={paper_id}")
    };
    ListedPaper {
        paper_id,
        year: issue.year,
        issue: issue.issue.clone(),
        title,
        href,
        dbcode,
    }
}

fn title_and_href(row: ElementRef) -> (String, String) {
    if let Some(anchor) = select_in(row, "span.name a").into_iter().next() {
        return (squash(&text_of(anchor)), anchor.attr("href").unwrap_or("").trim().to_string());
    }
    for anchor in select_in(row, "a") {
        let href = anchor.attr("href").unwrap_or("").trim().to_string();
        if useful_href(&href) {
            return (squash(&text_of(anchor)), href);
        }
    }
    (String::new(), String::new())
}

fn encrypt_id(row: ElementRef) -> String {
    for el in select_in(row, "b") {
        let name = el.attr("name").unwrap_or("");
        if name == "encrypt" || el.value().attr("id").is_some() {
            if let Some(id) = el.attr("id") {
                if looks_like_id(id) {
                    return id.to_string();
                }
            }
            let text = squash(&text_of(el));
            if looks_like_id(&text) {
                return text;
            }
        }
    }
    String::new()
}

fn filename_of(href: &str) -> String {
    for key in ["filename", "FileName"] {
        let found = query_param(href, key);
        if looks_like_id(&found) {
            return found;
        }
    }
    String::new()
}

fn looks_like_id(value: &str) -> bool {
    let value = value.trim();
    (6..=40).contains(&value.len())
        && value.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
        && value.chars().any(|ch| ch.is_ascii_digit())
        && value.chars().any(|ch| ch.is_ascii_alphabetic())
}

fn useful_href(href: &str) -> bool {
    let lower = href.to_ascii_lowercase();
    lower.contains("filename=") || lower.contains("abstract") || lower.contains("detail.aspx") || lower.contains("/kcms")
}

fn usable_title(title: &str, paper_id: &str) -> String {
    const BAD: &[&str] = &["下载", "摘要", "HTML", "PDF", "原文", "更多", "目录"];
    let title = title.trim();
    if title.chars().count() < 2 || BAD.contains(&title) || title.starts_with("No.") {
        return paper_id.to_string();
    }
    title.chars().take(500).collect()
}

fn map_dbcode(code: &str) -> String {
    match code.trim().to_ascii_uppercase().as_str() {
        "" | "CJFD" => "CJFQ".to_string(),
        other => other.to_string(),
    }
}

fn query_param(href: &str, key: &str) -> String {
    let joined = if href.contains("://") {
        href.to_string()
    } else if href.starts_with('/') {
        format!("https://kns.cnki.net{href}")
    } else {
        format!("https://kns.cnki.net/{href}")
    };
    if let Ok(url) = Url::parse(&joined) {
        for (name, value) in url.query_pairs() {
            if name.eq_ignore_ascii_case(key) {
                return value.into_owned();
            }
        }
    }
    String::new()
}

fn absolute(href: &str) -> String {
    let href = href.trim();
    if href.starts_with("http://") || href.starts_with("https://") {
        return href.to_string();
    }
    if href.starts_with("//") {
        return format!("https:{href}");
    }
    crate::paper::abs_ref("https://kns.cnki.net/", href)
}

fn squash(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn enc(value: &str) -> String {
    form_urlencoded::byte_serialize(value.as_bytes()).collect()
}
