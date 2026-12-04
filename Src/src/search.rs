use std::collections::HashSet;

use regex::Regex;
use scraper::{ElementRef, Html, Selector};
use serde::Serialize;
use serde_json::json;
use url::Url;

use crate::error::{Error, Result};
use crate::http::{self, looks_like_login, looks_like_verify};
use crate::paths;
use crate::session;

const SEARCH: &str = "https://kns.cnki.net/kns8s/brief/grid";
const MAX_RESULTS: i32 = 50;
const ONLINE_FIRST: &str = "网络首发";

#[derive(Debug, Clone, Serialize)]
pub struct Paper {
    #[serde(rename = "Title")]
    pub title: String,
    #[serde(rename = "Authors")]
    pub authors: Vec<String>,
    #[serde(rename = "Source")]
    pub source: String,
    #[serde(rename = "SourceLink")]
    pub source_link: String,
    #[serde(rename = "Year")]
    pub year: i32,
    #[serde(rename = "Date")]
    pub date: String,
    #[serde(rename = "OnlineFirst")]
    pub online_first: bool,
    #[serde(rename = "SouceCompositeFactor")]
    pub source_composite_factor: f64,
    #[serde(rename = "SourceComprehensiveFactor")]
    pub source_comprehensive_factor: f64,
    #[serde(rename = "Href")]
    pub href: String,
}

pub fn normalize_page_size(want: i32) -> i32 {
    if want <= 0 {
        return 20;
    }
    for size in [10, 20, 50] {
        if want <= size {
            return size;
        }
    }
    50
}

pub fn year_in(text: &str) -> i32 {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"(?:19|20)\d{2}").expect("year"));
    re.find(text)
        .and_then(|m| m.as_str().parse().ok())
        .unwrap_or(0)
}

const SIMPLE_REFERER: &str = "https://kns.cnki.net/kns8s/defaultresult/index";
const ADV_REFERER: &str = "https://kns.cnki.net/kns8s/AdvSearch";

#[derive(Debug, Clone)]
pub struct SearchField {
    pub code: &'static str,
    pub label: &'static str,
    pub operator: &'static str,
    pub value: String,
}

#[derive(Debug, Clone, Default)]
pub struct AdvQuery {
    pub subject: String,
    pub tka: String,
    pub keyword: String,
    pub title: String,
    pub fulltext: String,
    pub author: String,
    pub first_author: String,
    pub corresponding_author: String,
    pub affiliation: String,
    pub fund: String,
    pub abstract_text: String,
    pub subtitle: String,
    pub reference: String,
    pub classification: String,
    pub source: String,
    pub doi: String,
    pub combine_or: bool,
}

impl AdvQuery {
    pub fn fields(&self) -> Result<Vec<SearchField>> {
        let mut fields = Vec::new();
        push_field(&mut fields, &self.subject, "SU", "主题", "TOPRANK");
        push_field(&mut fields, &self.tka, "TKA", "篇关摘", "FUZZY");
        push_field(&mut fields, &self.keyword, "KY", "关键词", "DEFAULT");
        push_field(&mut fields, &self.title, "TI", "篇名", "FUZZY");
        push_field(&mut fields, &self.fulltext, "FT", "全文", "FUZZY");
        push_field(&mut fields, &self.author, "AU", "作者", "DEFAULT");
        push_field(&mut fields, &self.first_author, "FI", "第一作者", "DEFAULT");
        push_field(&mut fields, &self.corresponding_author, "RP", "通讯作者", "DEFAULT");
        push_field(&mut fields, &self.affiliation, "AF", "作者单位", "DEFAULT");
        push_field(&mut fields, &self.fund, "FU", "基金", "DEFAULT");
        push_field(&mut fields, &self.abstract_text, "AB", "摘要", "FUZZY");
        push_field(&mut fields, &self.subtitle, "CO", "小标题", "FUZZY");
        push_field(&mut fields, &self.reference, "RF", "参考文献", "FUZZY");
        push_field(&mut fields, &self.classification, "CLC", "分类号", "DEFAULT");
        push_field(&mut fields, &self.source, "LY", "文献来源", "DEFAULT");
        push_field(&mut fields, &self.doi, "DOI", "DOI", "DEFAULT");
        if fields.is_empty() {
            return Err(Error::msg(
                "高级检索至少填写一个字段: 主题, 篇关摘, 关键词, 篇名, 全文, 作者, 第一作者, 通讯作者, 作者单位, 基金, 摘要, 小标题, 参考文献, 分类号, 文献来源, DOI",
            ));
        }
        Ok(fields)
    }
}

fn push_field(
    fields: &mut Vec<SearchField>,
    value: &str,
    code: &'static str,
    label: &'static str,
    operator: &'static str,
) {
    let value = value.trim();
    if value.is_empty() {
        return;
    }
    fields.push(SearchField {
        code,
        label,
        operator,
        value: value.to_string(),
    });
}

pub fn render_query(fields: &[SearchField], combine_or: bool) -> String {
    let items: Vec<_> = fields
        .iter()
        .enumerate()
        .map(|(index, field)| {
            json!({
                "Field": field.code,
                "Value": field.value,
                "Operator": field.operator,
                "Logic": if combine_or && index > 0 { 1 } else { 0 },
                "Title": field.label,
            })
        })
        .collect();
    json!({
        "Platform": "",
        "Resource": "CROSSDB",
        "Classid": "WD0FTY92",
        "Products": "CJFQ,CAPJ,WWJD,CJTL,CDFD,CMFD,CPFD,IPFD,CPVD,WWPD,CCND,SCSF,SCHF,SCSD,SOSD,SNAD,CCJD,WBFD,WWBD,CCVD,CJFN",
        "QNode": {
            "QGroup": [{
                "Key": "Subject",
                "Title": "",
                "Logic": 0,
                "Items": items,
                "ChildItems": []
            }]
        },
        "ExScope": 1,
        "SearchType": 2,
        "Rlang": "BOTH",
        "KuaKuCode": "YSTT4HG0,LSTPFY1C,JUP3MUPD,MPMFIG1A,WQ0UVIAA,BLZOG7CK,PWFIRAGL,EMRPGLPA,NLBO1Z6R,NN3FJMUV",
        "Expands": {},
        "SearchFrom": 4
    })
    .to_string()
}

pub fn render_expert(expr: &str) -> String {
    json!({
        "Platform": "",
        "Resource": "CROSSDB",
        "Classid": "WD0FTY92",
        "Products": "CJFQ,CAPJ,WWJD,CJTL,CDFD,CMFD,CPFD,IPFD,CPVD,WWPD,CCND,SCSF,SCHF,SCSD,SOSD,SNAD,CCJD,WBFD,WWBD,CCVD,CJFN",
        "QNode": {
            "QGroup": [
                {
                    "Key": "Subject",
                    "Title": "",
                    "Logic": 0,
                    "Items": [{
                        "Key": "Expert",
                        "Title": "",
                        "Logic": 0,
                        "Field": "EXPERT",
                        "Operator": 0,
                        "Value": expr,
                        "Value2": "",
                        "options": {}
                    }],
                    "ChildItems": []
                },
                {
                    "Key": "ControlGroup",
                    "Title": "",
                    "Logic": 0,
                    "Items": [],
                    "ChildItems": []
                }
            ]
        },
        "ExScope": "1",
        "SearchType": 4,
        "Rlang": "BOTH",
        "KuaKuCode": "YSTT4HG0,LSTPFY1C,JUP3MUPD,MPMFIG1A,WQ0UVIAA,BLZOG7CK,PWFIRAGL,EMRPGLPA,NLBO1Z6R,NN3FJMUV",
        "Expands": {},
        "SearchFrom": 4
    })
    .to_string()
}

pub fn prepare_expert(expr: &str) -> Result<String> {
    let expr = expr.trim();
    if expr.is_empty() {
        return Err(Error::msg("专业检索式不能为空"));
    }
    if expr.chars().count() > 1000 {
        return Err(Error::msg("专业检索式不能超过 1000 个字符"));
    }
    let expr = normalize_fields(expr);
    check_balance(&expr)?;
    if !has_field_code(&expr) {
        return Err(Error::msg(
            "检索式里没有字段代码. 可用 SU 主题, TKA 篇关摘, KY 关键词, TI 篇名, FT 全文, AU 作者, FI 第一作者, RP 通讯作者, AF 作者单位, FU 基金, AB 摘要, CO 小标题, RF 参考文献, CLC 分类号, LY 文献来源, DOI, CF 被引频次",
        ));
    }
    Ok(expr)
}

pub fn sentence_expr(left: &str, right: &str) -> Result<String> {
    let left = sentence_word(left)?;
    let right = sentence_word(right)?;
    Ok(format!("FT = '{left} # {right}'"))
}

pub fn author_query(
    author: &str,
    first_author: &str,
    corresponding_author: &str,
    affiliation: &str,
) -> Result<AdvQuery> {
    let query = AdvQuery {
        author: author.trim().to_string(),
        first_author: first_author.trim().to_string(),
        corresponding_author: corresponding_author.trim().to_string(),
        affiliation: affiliation.trim().to_string(),
        ..AdvQuery::default()
    };
    query.fields().map_err(|_| {
        Error::msg("作者发文检索至少填写作者, 第一作者, 通讯作者或作者单位中的一个")
    })?;
    Ok(query)
}

fn sentence_word(value: &str) -> Result<String> {
    let value = value
        .trim()
        .trim_matches(|ch| ch == '\'' || ch == '"')
        .trim();
    if value.is_empty() {
        return Err(Error::msg("句子检索的两个词都不能为空"));
    }
    if value.chars().any(|ch| matches!(ch, '\'' | '#' | '\\')) {
        return Err(Error::msg(
            "句子检索的词里不要带引号或 #. 更复杂的位置限定请用 Search_Expert",
        ));
    }
    Ok(value.to_string())
}

fn check_balance(expr: &str) -> Result<()> {
    let mut quotes = false;
    let mut depth = 0i32;
    for ch in expr.chars() {
        if ch == '\'' {
            quotes = !quotes;
            continue;
        }
        if quotes {
            continue;
        }
        match ch {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth < 0 {
                    return Err(Error::msg("专业检索式括号不匹配"));
                }
            }
            _ => {}
        }
    }
    if quotes {
        return Err(Error::msg("专业检索式的英文单引号没有成对"));
    }
    if depth != 0 {
        return Err(Error::msg("专业检索式括号不匹配"));
    }
    Ok(())
}

fn normalize_fields(expr: &str) -> String {
    let mut out = String::with_capacity(expr.len());
    let mut quoted = false;
    let chars: Vec<char> = expr.chars().collect();
    let mut index = 0;
    while index < chars.len() {
        if chars[index] == '\'' {
            quoted = !quoted;
            out.push('\'');
            index += 1;
            continue;
        }
        if !quoted && chars[index].is_ascii_alphabetic() {
            let start = index;
            while index < chars.len() && chars[index].is_ascii_alphabetic() {
                index += 1;
            }
            let token: String = chars[start..index].iter().collect();
            if token.eq_ignore_ascii_case("FL") {
                out.push_str("FI");
            } else {
                out.push_str(&token);
            }
            continue;
        }
        out.push(chars[index]);
        index += 1;
    }
    out
}

fn has_field_code(expr: &str) -> bool {
    const CODES: [&str; 17] = [
        "SU", "TKA", "KY", "TI", "FT", "AU", "FI", "RP", "AF", "FU", "AB", "CO", "RF", "CLC",
        "LY", "DOI", "CF",
    ];
    let mut quoted = false;
    let chars: Vec<char> = expr.chars().collect();
    let mut index = 0;
    while index < chars.len() {
        if chars[index] == '\'' {
            quoted = !quoted;
            index += 1;
            continue;
        }
        if !quoted && chars[index].is_ascii_alphabetic() {
            let start = index;
            while index < chars.len() && chars[index].is_ascii_alphabetic() {
                index += 1;
            }
            let token: String = chars[start..index].iter().collect();
            if CODES.iter().any(|code| token.eq_ignore_ascii_case(code)) {
                return true;
            }
            continue;
        }
        index += 1;
    }
    false
}

pub async fn search(value: &str, page_num: i32, page_size: i32) -> Result<Vec<Paper>> {
    let value = value.trim();
    if value.is_empty() {
        return Err(Error::msg("检索关键词不能为空"));
    }
    let fields = [SearchField {
        code: "SU",
        label: "主题",
        operator: "TOPRANK",
        value: value.to_string(),
    }];
    collect(&render_query(&fields, false), SIMPLE_REFERER, page_num, page_size).await
}

pub async fn search_expert(expr: &str, page_num: i32, page_size: i32) -> Result<Vec<Paper>> {
    let expr = prepare_expert(expr)?;
    collect(&render_expert(&expr), ADV_REFERER, page_num, page_size).await
}

pub async fn search_sentence(left: &str, right: &str, page_num: i32, page_size: i32) -> Result<Vec<Paper>> {
    search_expert(&sentence_expr(left, right)?, page_num, page_size).await
}

pub async fn search_advanced(query: &AdvQuery, page_num: i32, page_size: i32) -> Result<Vec<Paper>> {
    let fields = query.fields()?;
    collect(
        &render_query(&fields, query.combine_or),
        ADV_REFERER,
        page_num,
        page_size,
    )
    .await
}

async fn collect(query: &str, referer: &str, mut page_num: i32, page_size: i32) -> Result<Vec<Paper>> {
    if page_num < 1 {
        page_num = 1;
    }
    let want = page_size.clamp(1, MAX_RESULTS);
    let per_page = normalize_page_size(want);
    let task = paths::TaskDir::create()?;
    let mut papers = Vec::new();
    let mut seen = HashSet::new();
    loop {
        if papers.len() as i32 >= want {
            break;
        }
        let page = match fetch_page(query, page_num, per_page, referer, &task).await {
            Ok(page) => page,
            Err(_err) if !papers.is_empty() => break,
            Err(err) => return Err(err),
        };
        if page.papers.is_empty() {
            break;
        }
        let mut added = 0;
        for paper in page.papers {
            if !seen.insert(paper.href.clone()) {
                continue;
            }
            papers.push(paper);
            added += 1;
            if papers.len() as i32 >= want {
                break;
            }
        }
        if added == 0 {
            break;
        }
        page_num += 1;
        if page.total_page > 0 && page_num > page.total_page {
            break;
        }
    }
    Ok(papers)
}

fn search_form(query: &str, page_num: i32, page_size: i32) -> String {
    let mut form = form_urlencoded::Serializer::new(String::new());
    form.append_pair("QueryJson", query);
    form.append_pair("pageNum", &page_num.to_string());
    form.append_pair("pageSize", &page_size.to_string());
    form.append_pair(
        "productStr",
        "YSTT4HG0,LSTPFY1C,RMJLXHZ3,JQIRZIYA,JUP3MUPD,1UR4K4HZ,BPBAFJ5S,R79MZMCB,MPMFIG1A,WQ0UVIAA,NB3BWEHK,XVLO76FD,HR1YT1Z9,BLZOG7CK,PWFIRAGL,EMRPGLPA,J708GVCE,ML4DRIDX,NLBO1Z6R,NN3FJMUV,",
    );
    form.append_pair("searchFrom", "资源范围：总库");
    form.append_pair("turnpage", "vLP2bNpghntZLRq9Q5Y7Qg!!");
    form.finish()
}

pub(crate) struct SearchPage {
    pub papers: Vec<Paper>,
    pub total_page: i32,
}

pub(crate) async fn fetch_page(
    query: &str,
    page_num: i32,
    page_size: i32,
    referer: &str,
    task: &paths::TaskDir,
) -> Result<SearchPage> {
    let form = search_form(query, page_num, page_size);
    let resp = http::post_form(SEARCH, &form, referer).await?;
    task.write(&format!("search-{page_num}.html"), &resp.body)?;
    let body = String::from_utf8_lossy(&resp.body).into_owned();
    let doc = Html::parse_document(&body);
    let has_toolbar = !select(&doc, "#countPageDiv").is_empty();
    let has_table = !select(&doc, "table.result-table-list").is_empty();
    if !has_toolbar && !has_table {
        if looks_like_login(&body) {
            return Err(Error::CookieExpired);
        }
        if looks_like_verify(&body) {
            return Err(Error::Blocked);
        }
        return Err(Error::msg(format!(
            "知网返回了非预期的页面 (响应长度 {}), 可能被限流或接口已变更",
            body.len()
        )));
    }
    let mut page = SearchPage {
        papers: Vec::new(),
        total_page: 0,
    };
    if let Some(mark) = select(&doc, "#countPageDiv span.countPageMark").into_iter().next() {
        page.total_page = parse_total_page(&text_of(mark), mark.attr("data-pagenum").unwrap_or(""));
    }
    let base = Url::parse(SEARCH).expect("search url");
    for row in select(&doc, "table.result-table-list tbody tr") {
        if let Some(paper) = parse_row(row, &base) {
            page.papers.push(paper);
        }
    }
    Ok(page)
}

fn parse_row(row: ElementRef, base: &Url) -> Option<Paper> {
    let title_el = select_in(row, "td.name a.fz14").into_iter().next()?;
    let href = title_el.attr("href").unwrap_or("").trim();
    if href.is_empty() || href.starts_with("javascript:") || !href.contains("/kcms2/article/abstract")
    {
        return None;
    }
    let href = if href.starts_with("http") {
        href.to_string()
    } else {
        format!("https://kns.cnki.net{href}")
    };
    let authors = select_in(row, "td.author a.KnowledgeNetLink")
        .into_iter()
        .map(text_of)
        .filter(|name| !name.is_empty())
        .collect();
    let source = source_info(select_in(row, "td.source").into_iter().next(), base);
    let date_el = select_in(row, "td.date").into_iter().next();
    let date = date_el.map(text_of).unwrap_or_default();
    let (date, year) = if date.is_empty() || date == "—" {
        (String::new(), 0)
    } else {
        let year = year_in(&date);
        (date, year)
    };
    let online_first = text_of_optional(select_in(row, "b.marktip").into_iter().next())
        .contains(ONLINE_FIRST);
    Some(Paper {
        title: text_of(title_el),
        authors,
        source: source.0,
        source_link: source.1,
        year,
        date,
        online_first,
        source_composite_factor: 0.0,
        source_comprehensive_factor: 0.0,
        href,
    })
}

fn source_info(cell: Option<ElementRef>, base: &Url) -> (String, String) {
    let Some(cell) = cell else {
        return (String::new(), String::new());
    };
    if let Some(link) = select_in(cell, "a[href*='knavi/detail'], a[href*='thinker.cnki.net']")
        .into_iter()
        .next()
    {
        let href = link.attr("href").unwrap_or("").trim();
        if !href.is_empty() {
            let abs = Url::parse(href)
                .or_else(|_| base.join(href))
                .map(|url| url.to_string())
                .unwrap_or_else(|_| href.to_string());
            return (text_of(link), abs);
        }
    }
    if let Some(span) = select_in(cell, "span").into_iter().next() {
        let text = text_of(span);
        if !text.is_empty() && text != "—" {
            return (text, String::new());
        }
    }
    let text = text_of(cell);
    if text.is_empty() || text == "—" || text == "..." {
        (String::new(), String::new())
    } else {
        (text, String::new())
    }
}

fn parse_total_page(text: &str, data_page: &str) -> i32 {
    if let Ok(n) = data_page.trim().parse::<i32>() {
        if n > 0 {
            return n;
        }
    }
    text.rsplit_once('/')
        .and_then(|(_, tail)| tail.trim().parse().ok())
        .filter(|n: &i32| *n > 0)
        .unwrap_or(0)
}

pub fn select<'a>(doc: &'a Html, query: &str) -> Vec<ElementRef<'a>> {
    let Ok(sel) = Selector::parse(query) else {
        return Vec::new();
    };
    doc.select(&sel).collect()
}

pub fn select_in<'a>(el: ElementRef<'a>, query: &str) -> Vec<ElementRef<'a>> {
    let Ok(sel) = Selector::parse(query) else {
        return Vec::new();
    };
    el.select(&sel).collect()
}

pub fn text_of(el: ElementRef) -> String {
    el.text()
        .collect::<Vec<_>>()
        .join(" ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn text_of_optional(el: Option<ElementRef>) -> String {
    el.map(text_of).unwrap_or_default()
}

pub fn combine_or(logic: &str) -> Result<bool> {
    match logic.trim().to_ascii_lowercase().as_str() {
        "" | "and" | "与" => Ok(false),
        "or" | "或" => Ok(true),
        _ => Err(Error::msg("logic 只能是 AND 或 OR")),
    }
}

pub async fn search_with_relogin(value: &str, page_num: i32, page_size: i32) -> Result<Vec<Paper>> {
    match search(value, page_num, page_size).await {
        Err(Error::CookieExpired) => {
            session::refresh().await?;
            search(value, page_num, page_size).await
        }
        other => other,
    }
}

pub async fn search_expert_with_relogin(expr: &str, page_num: i32, page_size: i32) -> Result<Vec<Paper>> {
    match search_expert(expr, page_num, page_size).await {
        Err(Error::CookieExpired) => {
            session::refresh().await?;
            search_expert(expr, page_num, page_size).await
        }
        other => other,
    }
}

pub async fn search_sentence_with_relogin(
    left: &str,
    right: &str,
    page_num: i32,
    page_size: i32,
) -> Result<Vec<Paper>> {
    match search_sentence(left, right, page_num, page_size).await {
        Err(Error::CookieExpired) => {
            session::refresh().await?;
            search_sentence(left, right, page_num, page_size).await
        }
        other => other,
    }
}

pub async fn search_advanced_with_relogin(
    query: &AdvQuery,
    page_num: i32,
    page_size: i32,
) -> Result<Vec<Paper>> {
    match search_advanced(query, page_num, page_size).await {
        Err(Error::CookieExpired) => {
            session::refresh().await?;
            search_advanced(query, page_num, page_size).await
        }
        other => other,
    }
}

pub fn render_journal_year(name: &str, year: i32) -> String {
    let year = year.to_string();
    json!({
        "Platform": "",
        "Resource": "CROSSDB",
        "Classid": "WD0FTY92",
        "Products": "CJFQ,CAPJ",
        "QNode": {
            "QGroup": [
                {
                    "Key": "Subject",
                    "Title": "",
                    "Logic": 0,
                    "Items": [{
                        "Field": "LY",
                        "Value": name,
                        "Operator": "DEFAULT",
                        "Logic": 0,
                        "Title": "文献来源"
                    }],
                    "ChildItems": []
                },
                {
                    "Key": "ControlGroup",
                    "Title": "",
                    "Logic": 0,
                    "Items": [{
                        "Key": "YE",
                        "Title": "发表年度",
                        "Logic": 0,
                        "Field": "YE",
                        "Operator": "DEFAULT",
                        "Value": year,
                        "Value2": year
                    }],
                    "ChildItems": []
                }
            ]
        },
        "ExScope": 1,
        "SearchType": 2,
        "Rlang": "CHINESE",
        "KuaKuCode": "YSTT4HG0,LSTPFY1C,JUP3MUPD,MPMFIG1A,WQ0UVIAA,BLZOG7CK,PWFIRAGL,EMRPGLPA,NLBO1Z6R,NN3FJMUV",
        "Expands": {},
        "SearchFrom": 1
    })
    .to_string()
}

pub async fn journal_year_page(name: &str, year: i32, page_num: i32) -> Result<SearchPage> {
    let query = render_journal_year(name, year);
    let task = paths::TaskDir::create()?;
    fetch_page(&query, page_num.max(1), 50, ADV_REFERER, &task).await
}

pub async fn journal_year_page_relogin(name: &str, year: i32, page_num: i32) -> Result<SearchPage> {
    match journal_year_page(name, year, page_num).await {
        Err(Error::CookieExpired) => {
            session::refresh().await?;
            journal_year_page(name, year, page_num).await
        }
        other => other,
    }
}
