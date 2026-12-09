use std::collections::HashMap;
use std::sync::OnceLock;
use std::time::Duration;

use jieba_rs::Jieba;
use serde_json::{json, Value};
use wreq::redirect::Policy;
use wreq::Client;

use crate::error::{Error, Result};
use crate::pg::Pg;

const WINDOW: usize = 700;
const LIMIT: usize = 800;
const OVERLAP: usize = 80;
const RRF_K: f64 = 60.0;

struct Draft {
    section: String,
    body: String,
    ordinal: i32,
}

#[derive(Clone)]
struct Row {
    pykm: String,
    paper_id: String,
    name: String,
    year: Option<i32>,
    title: String,
    section: String,
    ordinal: i32,
    body: String,
}

fn chunk_markdown(markdown: &str) -> (Vec<String>, Vec<Draft>) {
    let text = crate::mineru::plain_markdown(markdown);
    let mut headings = Vec::new();
    let mut drafts = Vec::new();
    let mut title = String::new();
    let mut body = String::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('#') {
            take_section(&title, &body, &mut headings, &mut drafts);
            title = trimmed.trim_start_matches('#').trim().to_string();
            body.clear();
        } else {
            body.push_str(line);
            body.push('\n');
        }
    }
    take_section(&title, &body, &mut headings, &mut drafts);
    (headings, drafts)
}

fn take_section(title: &str, body: &str, headings: &mut Vec<String>, drafts: &mut Vec<Draft>) {
    let body = body.trim();
    if body.is_empty() {
        return;
    }
    if !title.is_empty() && !headings.iter().any(|item| item == title) {
        headings.push(title.to_string());
    }
    split_section(title, body, drafts);
}

fn split_section(title: &str, body: &str, drafts: &mut Vec<Draft>) {
    let chars: Vec<char> = body.chars().collect();
    if chars.len() <= LIMIT {
        push_draft(drafts, title, body);
        return;
    }
    let mut start = 0usize;
    while start < chars.len() {
        let mut end = (start + WINDOW).min(chars.len());
        if end < chars.len() {
            let cap = (start + LIMIT).min(chars.len());
            let floor = (start + 400).min(cap);
            if let Some(rel) = chars[floor..cap]
                .iter()
                .rposition(|ch| *ch == '\n' || *ch == '。' || *ch == '；')
            {
                end = floor + rel + 1;
            } else {
                end = cap;
            }
        }
        let piece: String = chars[start..end].iter().collect();
        push_draft(drafts, title, piece.trim());
        if end >= chars.len() {
            break;
        }
        let next = end.saturating_sub(OVERLAP);
        if next <= start {
            start = end;
        } else {
            start = next;
        }
    }
}

fn push_draft(drafts: &mut Vec<Draft>, title: &str, body: &str) {
    if body.trim().is_empty() {
        return;
    }
    drafts.push(Draft {
        section: title.to_string(),
        body: body.trim().to_string(),
        ordinal: i32::try_from(drafts.len()).unwrap_or(i32::MAX),
    });
}

pub async fn write_index(pg: &mut Pg, pykm: &str, paper_id: &str, markdown: &str) -> Result<usize> {
    let config = crate::config::load()?;
    if config.embed_url.trim().is_empty() {
        return Err(Error::msg("config.json 里没有 embed_url"));
    }
    let (headings, drafts) = chunk_markdown(markdown);
    if drafts.is_empty() {
        return Err(Error::msg("正文切不出可索引的段落"));
    }
    let mut vectors = Vec::new();
    for batch in drafts.chunks(16) {
        let inputs: Vec<String> = batch.iter().map(|item| item.body.clone()).collect();
        vectors.extend(embed(&config.embed_url, &inputs, config.embed_dim).await?);
    }
    if vectors.len() != drafts.len() {
        return Err(Error::msg("嵌入条数和切块数不一致"));
    }
    let tx = pg.client_mut().transaction().await?;
    tx.execute("DELETE FROM chunks WHERE pykm = $1 AND paper_id = $2", &[&pykm, &paper_id])
        .await?;
    for (draft, vector) in drafts.iter().zip(vectors.iter()) {
        let half = halfvec(vector);
        let words = terms(&draft.body);
        tx.execute(
            "INSERT INTO chunks (pykm, paper_id, ordinal, section, body, terms, embedding)
             VALUES ($1, $2, $3, $4, $5, to_tsvector('simple', $6), $7::halfvec)",
            &[
                &pykm,
                &paper_id,
                &draft.ordinal,
                &draft.section,
                &draft.body,
                &words,
                &half,
            ],
        )
        .await?;
    }
    tx.execute(
        "UPDATE papers SET headings = $3, updated_at = now() WHERE pykm = $1 AND paper_id = $2",
        &[&pykm, &paper_id, &headings],
    )
    .await?;
    tx.commit().await?;
    Ok(drafts.len())
}

pub async fn ask(query: String, pykm: String, year_text: String) -> Result<Vec<String>> {
    let config = crate::config::load()?;
    if config.pg_url.trim().is_empty() {
        return Err(Error::msg("config.json 里没有 pg_url"));
    }
    if config.embed_url.trim().is_empty() {
        return Err(Error::msg("config.json 里没有 embed_url, 索引检索停着"));
    }
    let query = query.trim().to_string();
    if query.is_empty() {
        return Err(Error::msg("查询是空的"));
    }
    let pykm = pykm.trim().to_ascii_uppercase();
    let year = if year_text.trim().is_empty() {
        None
    } else {
        Some(
            year_text
                .trim()
                .parse::<i32>()
                .map_err(|_| Error::msg("年份要写成数字"))?,
        )
    };
    let pg = Pg::connect(config.pg_url.trim()).await?;
    let lexical = search_text(&pg, &query, &pykm, year).await?;
    let vector = search_vector(&pg, &query, &config.embed_url, config.embed_dim, &pykm, year).await?;
    let fused = rrf(&[&lexical, &vector]);
    let top: Vec<Row> = fused.into_iter().take(30).map(|item| item.0).collect();
    let ranked = if config.rerank_url.trim().is_empty() {
        top.into_iter().take(12).collect::<Vec<_>>()
    } else {
        rerank(&config.rerank_url, &query, top).await?
    };
    let mut lines = Vec::new();
    for row in ranked.into_iter().take(12) {
        let before = neighbor(&pg, &row, -1).await?;
        let after = neighbor(&pg, &row, 1).await?;
        let year = row.year.map(|item| item.to_string()).unwrap_or_else(|| "未知年".to_string());
        let section = if row.section.is_empty() { "正文".to_string() } else { row.section.clone() };
        let mut text = format!("{} {} {}\n{}\n{}", row.name, year, row.title, section, row.body);
        if let Some(before) = before {
            text.push_str("\n前文: ");
            text.push_str(&before);
        }
        if let Some(after) = after {
            text.push_str("\n后文: ");
            text.push_str(&after);
        }
        lines.push(text);
    }
    Ok(lines)
}

async fn search_text(pg: &Pg, query: &str, pykm: &str, year: Option<i32>) -> Result<Vec<Row>> {
    let ts = ts_query(query);
    if ts.is_empty() {
        return Ok(Vec::new());
    }
    let rows = pg
        .client()
        .query(
            "SELECT c.pykm, c.paper_id, j.name, p.year, p.title, c.section, c.ordinal, c.body
             FROM chunks c
             JOIN papers p ON p.pykm = c.pykm AND p.paper_id = c.paper_id
             JOIN journals j ON j.pykm = c.pykm
             WHERE c.terms @@ to_tsquery('simple', $1)
               AND ($2 = '' OR c.pykm = $2)
               AND ($3::integer IS NULL OR p.year = $3)
             ORDER BY ts_rank(c.terms, to_tsquery('simple', $1)) DESC
             LIMIT 40",
            &[&ts, &pykm, &year],
        )
        .await?;
    Ok(rows.into_iter().map(read_row).collect())
}

async fn search_vector(pg: &Pg, query: &str, embed_url: &str, dim: i32, pykm: &str, year: Option<i32>) -> Result<Vec<Row>> {
    let vectors = embed(embed_url, &[query.to_string()], dim).await?;
    let Some(vector) = vectors.into_iter().next() else {
        return Ok(Vec::new());
    };
    let half = halfvec(&vector);
    let rows = pg
        .client()
        .query(
            "SELECT c.pykm, c.paper_id, j.name, p.year, p.title, c.section, c.ordinal, c.body
             FROM chunks c
             JOIN papers p ON p.pykm = c.pykm AND p.paper_id = c.paper_id
             JOIN journals j ON j.pykm = c.pykm
             WHERE c.embedding IS NOT NULL
               AND ($2 = '' OR c.pykm = $2)
               AND ($3::integer IS NULL OR p.year = $3)
             ORDER BY c.embedding <=> $1::halfvec
             LIMIT 40",
            &[&half, &pykm, &year],
        )
        .await?;
    Ok(rows.into_iter().map(read_row).collect())
}

fn rrf(lists: &[&[Row]]) -> Vec<(Row, f64)> {
    let mut scores: HashMap<(String, String, i32), (Row, f64)> = HashMap::new();
    for list in lists {
        for (rank, row) in list.iter().enumerate() {
            let key = (row.pykm.clone(), row.paper_id.clone(), row.ordinal);
            let entry = scores.entry(key).or_insert_with(|| (row.clone(), 0.0));
            entry.1 += 1.0 / (RRF_K + rank as f64 + 1.0);
        }
    }
    let mut out: Vec<(Row, f64)> = scores.into_values().collect();
    out.sort_by(|left, right| right.1.partial_cmp(&left.1).unwrap_or(std::cmp::Ordering::Equal));
    out
}

async fn rerank(url: &str, query: &str, rows: Vec<Row>) -> Result<Vec<Row>> {
    if rows.is_empty() {
        return Ok(rows);
    }
    let texts: Vec<&str> = rows.iter().map(|row| row.body.as_str()).collect();
    let value = post_json(url, "/rerank", json!({"query": query, "texts": texts, "truncate": true})).await?;
    let Some(items) = value.as_array() else {
        return Err(Error::msg("重排序服务返回的不是数组"));
    };
    let mut order: Vec<(usize, f64)> = items
        .iter()
        .filter_map(|item| {
            let index = item["index"].as_u64()? as usize;
            let score = item["score"].as_f64().unwrap_or(0.0);
            Some((index, score))
        })
        .filter(|(index, _)| *index < rows.len())
        .collect();
    order.sort_by(|left, right| right.1.partial_cmp(&left.1).unwrap_or(std::cmp::Ordering::Equal));
    if order.is_empty() {
        return Ok(rows.into_iter().take(12).collect());
    }
    let mut ranked = Vec::new();
    for (index, _) in order.into_iter().take(12) {
        ranked.push(rows[index].clone());
    }
    Ok(ranked)
}

async fn neighbor(pg: &Pg, row: &Row, delta: i32) -> Result<Option<String>> {
    let ordinal = row.ordinal + delta;
    if ordinal < 0 {
        return Ok(None);
    }
    let found = pg
        .client()
        .query_opt(
            "SELECT section, body FROM chunks WHERE pykm = $1 AND paper_id = $2 AND ordinal = $3",
            &[&row.pykm, &row.paper_id, &ordinal],
        )
        .await?;
    let Some(found) = found else {
        return Ok(None);
    };
    let section: String = found.get(0);
    if section != row.section {
        return Ok(None);
    }
    let body: String = found.get(1);
    Ok(Some(clip(&body, 240)))
}

fn read_row(row: tokio_postgres::Row) -> Row {
    Row {
        pykm: row.get(0),
        paper_id: row.get(1),
        name: row.get(2),
        year: row.get(3),
        title: row.get(4),
        section: row.get(5),
        ordinal: row.get(6),
        body: row.get(7),
    }
}

fn terms(text: &str) -> String {
    static JIEBA: OnceLock<Jieba> = OnceLock::new();
    let jieba = JIEBA.get_or_init(Jieba::new);
    jieba
        .cut(text, false)
        .into_iter()
        .map(str::trim)
        .filter(|word| !word.is_empty() && word.chars().any(|ch| !ch.is_whitespace()))
        .collect::<Vec<_>>()
        .join(" ")
}

fn ts_query(text: &str) -> String {
    terms(text)
        .split_whitespace()
        .filter(|word| word.chars().count() > 1)
        .map(|word| format!("'{}'", word.replace('\'', "''")))
        .collect::<Vec<_>>()
        .join(" | ")
}

fn halfvec(values: &[f32]) -> String {
    let mut out = String::from("[");
    for (index, value) in values.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        out.push_str(&format!("{value:.6}"));
    }
    out.push(']');
    out
}

async fn embed(url: &str, inputs: &[String], dim: i32) -> Result<Vec<Vec<f32>>> {
    let value = post_json(url, "/embed", json!({"inputs": inputs, "truncate": true})).await?;
    let rows = if value.is_array() { &value } else { &value["embeddings"] };
    let Some(rows) = rows.as_array() else {
        return Err(Error::msg("嵌入服务返回的不是向量数组"));
    };
    if rows.len() != inputs.len() {
        return Err(Error::msg(format!("嵌入服务返回 {} 条, 送进去 {} 条", rows.len(), inputs.len())));
    }
    let mut out = Vec::new();
    for row in rows {
        let Some(nums) = row.as_array() else {
            return Err(Error::msg("嵌入服务的一条结果不是数组"));
        };
        if nums.len() != dim as usize {
            return Err(Error::msg(format!(
                "嵌入维度是 {}, config.json 里 embed_dim 是 {dim}",
                nums.len()
            )));
        }
        let mut vector = Vec::with_capacity(nums.len());
        for num in nums {
            let Some(value) = num.as_f64() else {
                return Err(Error::msg("嵌入结果里有非数字"));
            };
            vector.push(value as f32);
        }
        out.push(vector);
    }
    Ok(out)
}

async fn post_json(base: &str, path: &str, body: Value) -> Result<Value> {
    let url = endpoint(base, path);
    let response = client()?
        .post(&url)
        .header("content-type", "application/json")
        .body(body.to_string())
        .send()
        .await
        .map_err(|err| Error::msg(format!("模型服务 {url} 没有连上: {err}")))?;
    let status = response.status().as_u16();
    let text = response
        .text()
        .await
        .map_err(|err| Error::msg(format!("模型服务 {url} 响应读不出来: {err}")))?;
    if status >= 400 {
        return Err(Error::msg(format!("模型服务 {url} HTTP {status}: {}", clip(&text, 180))));
    }
    serde_json::from_str(&text).map_err(|_| Error::msg(format!("模型服务 {url} 返回的不是 JSON")))
}

fn endpoint(base: &str, path: &str) -> String {
    let base = base.trim().trim_end_matches('/');
    if base.ends_with(path) { base.to_string() } else { format!("{base}{path}") }
}

fn client() -> Result<&'static Client> {
    static CLIENT: OnceLock<Client> = OnceLock::new();
    if let Some(ready) = CLIENT.get() {
        return Ok(ready);
    }
    let built = Client::builder()
        .redirect(Policy::none())
        .timeout(Duration::from_secs(120))
        .connect_timeout(Duration::from_secs(5))
        .build()
        .map_err(|err| Error::msg(format!("模型客户端初始化失败: {err}")))?;
    Ok(CLIENT.get_or_init(|| built))
}

fn clip(text: &str, max: usize) -> String {
    let mut out: String = text.chars().take(max).collect();
    if text.chars().count() > max {
        out.push_str("...");
    }
    out
}
