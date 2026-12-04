use std::path::{Path, PathBuf};

use serde::Serialize;
use sha1::{Digest, Sha1};

use crate::error::{Error, Result};
use crate::paper::PaperInfo;
use crate::paths;

pub fn safe_pdf_name(title: &str) -> String {
    format!("{}.pdf", safe_component(title, "cnki-paper"))
}

fn safe_component(value: &str, fallback: &str) -> String {
    let mut value = value.trim().to_string();
    if value.is_empty() {
        value = fallback.to_string();
    }
    value = value.replace(['\\', '/', ':', '*', '?', '"', '<', '>', '|'], " ");
    value = value.split_whitespace().collect::<Vec<_>>().join(" ");
    value = value.trim_matches(['.', ' ']).to_string();
    let chars: Vec<char> = value.chars().collect();
    if chars.len() > 80 {
        value = chars[..80].iter().collect();
        value = value.trim_matches(['.', ' ']).to_string();
    }
    if value.is_empty() || is_reserved(&value) {
        let mut fallback = fallback.to_string();
        if is_reserved(&fallback) {
            fallback.push('_');
        }
        return fallback;
    }
    value
}

fn is_reserved(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

pub fn locate_paper(save_dir: &str, info: &PaperInfo) -> Result<(PathBuf, PathBuf)> {
    let mut target = save_dir.trim().to_string();
    if target.is_empty() {
        target = paths::data_dir()?.to_string_lossy().into_owned();
    }
    if target.to_ascii_lowercase().ends_with(".pdf") {
        let path = PathBuf::from(&target);
        let dir = path.parent().unwrap_or(Path::new(".")).to_path_buf();
        std::fs::create_dir_all(&dir).map_err(|err| Error::msg(format!("创建目录失败: {err}")))?;
        return Ok((dir, path));
    }
    let journal = safe_component(&info.journal, "未知期刊");
    let year = if info.year > 0 {
        info.year.to_string()
    } else {
        "未知年份".to_string()
    };
    let stem = safe_component(&info.title, "cnki-paper");
    let mut dir = PathBuf::from(&target).join(&journal).join(&year).join(&stem);
    if folder_taken(&dir, &info.url) {
        dir = PathBuf::from(&target)
            .join(journal)
            .join(year)
            .join(format!("{stem}-{}", short_hash(&info.url)));
    }
    std::fs::create_dir_all(&dir).map_err(|err| Error::msg(format!("创建目录失败: {err}")))?;
    let pdf = dir.join("paper.pdf");
    Ok((dir, pdf))
}

pub fn write_meta(
    dir: &Path,
    info: &PaperInfo,
    institution: &str,
    pdf_path: &Path,
    markdown_path: &str,
    images: i32,
) -> Result<PathBuf> {
    let markdown = if markdown_path.is_empty() {
        String::new()
    } else {
        file_name(Path::new(markdown_path))
    };
    let meta = MetaFile {
        title: info.title.clone(),
        authors: info
            .authors
            .iter()
            .map(|name| clean_author(name))
            .filter(|name| !name.is_empty())
            .collect(),
        keywords: info.keywords.clone(),
        abstract_text: info.abstract_text.clone(),
        year: info.year,
        online_first: info.online_first,
        institution: institution.to_string(),
        journal: info.journal.clone(),
        volume: info.volume.clone(),
        issue: info.issue.clone(),
        pages: info.pages.clone(),
        doi: info.doi.clone(),
        url: info.url.clone(),
        pdf: file_name(pdf_path),
        markdown,
        images,
    };
    let body = serde_json::to_vec_pretty(&meta).map_err(|err| Error::msg(format!("元数据无法序列化: {err}")))?;
    let path = dir.join("meta.json");
    std::fs::write(&path, body).map_err(|err| Error::msg(format!("写 meta.json 失败: {err}")))?;
    let _ = std::fs::remove_file(dir.join("zotero.bib"));
    Ok(path)
}

fn folder_taken(dir: &Path, href: &str) -> bool {
    let Ok(bytes) = std::fs::read(dir.join("meta.json")) else {
        return false;
    };
    if href.is_empty() {
        return false;
    }
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return true;
    };
    value.get("url").and_then(|item| item.as_str()) != Some(href)
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn short_hash(value: &str) -> String {
    let sum = Sha1::digest(value.as_bytes());
    hex_encode(&sum[..4])
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0xf) as usize] as char);
    }
    out
}

fn clean_author(name: &str) -> String {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| regex::Regex::new(r"[\d,，、\s]+$").expect("author"));
    let cleaned = re.replace(name.trim(), "").trim().to_string();
    if cleaned.is_empty() {
        name.trim().to_string()
    } else {
        cleaned
    }
}

#[derive(Serialize)]
struct MetaFile {
    title: String,
    authors: Vec<String>,
    keywords: Vec<String>,
    #[serde(rename = "abstract")]
    abstract_text: String,
    year: i32,
    #[serde(rename = "onlineFirst")]
    online_first: bool,
    institution: String,
    journal: String,
    volume: String,
    issue: String,
    pages: String,
    doi: String,
    url: String,
    pdf: String,
    markdown: String,
    images: i32,
}
