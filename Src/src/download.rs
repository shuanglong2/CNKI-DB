use serde::Serialize;

use crate::error::{Error, Result};
use crate::http::{self, looks_like_login, looks_like_verify};
use crate::meta;
use crate::mineru;
use crate::paper::{self, PaperInfo};
use crate::paths;
use crate::session;

const PDF_LIMIT: usize = 150 << 20;

#[derive(Debug, Clone, Serialize)]
pub struct DownloadResult {
    pub title: String,
    pub authors: Vec<String>,
    pub keywords: Vec<String>,
    #[serde(rename = "abstract")]
    pub abstract_text: String,
    pub year: i32,
    #[serde(rename = "onlineFirst")]
    pub online_first: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub institution: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub journal: String,
    #[serde(skip_serializing_if = "String::is_empty", rename = "doi")]
    pub doi: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub file: String,
    #[serde(skip_serializing_if = "is_zero")]
    pub bytes: i32,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub format: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub dir: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub metadata: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub markdown: String,
    pub images: i32,
    #[serde(rename = "textChars")]
    pub text_chars: i32,
    #[serde(rename = "metadataError", skip_serializing_if = "String::is_empty")]
    pub metadata_error: String,
    #[serde(rename = "markdownError", skip_serializing_if = "String::is_empty")]
    pub markdown_error: String,
}

fn is_zero(value: &i32) -> bool {
    *value == 0
}

pub struct DownloadOutcome {
    pub result: DownloadResult,
    pub error: Option<Error>,
}

pub async fn download_paper(href: &str, save_dir: &str) -> DownloadOutcome {
    let task = match paths::TaskDir::create() {
        Ok(task) => task,
        Err(err) => {
            return DownloadOutcome {
                result: empty_result(),
                error: Some(err),
            };
        }
    };
    let info = match paper::paper_info_kept(href, &task).await {
        Ok(info) => info,
        Err(err) => {
            return DownloadOutcome {
                result: empty_result(),
                error: Some(err),
            };
        }
    };
    let mut result = result_from(&info);
    if info.pdf.trim().is_empty() {
        return DownloadOutcome {
            result,
            error: Some(Error::msg("该文献页面没有 PDF 下载按钮. 机构未订购时知网不会给出入口")),
        };
    }
    match fetch_pdf(&info.pdf, href, &task).await {
        Ok(body) => return finish(body, save_dir, &info, &task).await,
        Err(err @ (Error::NotSubscribed | Error::Blocked)) => {
            return DownloadOutcome {
                result,
                error: Some(err),
            };
        }
        Err(err) => {
            let mut err = err;
            if let Ok(again) = paper::paper_info_kept(href, &task).await {
                result = result_from(&again);
                if !again.pdf.trim().is_empty() {
                    match fetch_pdf(&again.pdf, href, &task).await {
                        Ok(body) => return finish(body, save_dir, &again, &task).await,
                        Err(err2) => err = err2,
                    }
                }
            }
            if matches!(err, Error::CookieExpired) {
                if session::refresh().await.is_ok() {
                    match paper::paper_info_kept(href, &task).await {
                        Ok(fresh) => {
                            result = result_from(&fresh);
                            if fresh.pdf.trim().is_empty() {
                                return DownloadOutcome {
                                    result,
                                    error: Some(Error::msg("重新登录后这篇文献仍然没有 PDF 下载按钮")),
                                };
                            }
                            match fetch_pdf(&fresh.pdf, href, &task).await {
                                Ok(body) => return finish(body, save_dir, &fresh, &task).await,
                                Err(err3) => err = err3,
                            }
                        }
                        Err(err3) => {
                            return DownloadOutcome {
                                result,
                                error: Some(err3),
                            };
                        }
                    }
                }
            }
            DownloadOutcome {
                result,
                error: Some(err),
            }
        }
    }
}

fn empty_result() -> DownloadResult {
    DownloadResult {
        title: String::new(),
        authors: Vec::new(),
        keywords: Vec::new(),
        abstract_text: String::new(),
        year: 0,
        online_first: false,
        institution: session::institution(),
        journal: String::new(),
        doi: String::new(),
        file: String::new(),
        bytes: 0,
        format: String::new(),
        dir: String::new(),
        metadata: String::new(),
        markdown: String::new(),
        images: 0,
        text_chars: 0,
        metadata_error: String::new(),
        markdown_error: String::new(),
    }
}

fn result_from(info: &PaperInfo) -> DownloadResult {
    DownloadResult {
        title: info.title.clone(),
        authors: info.authors.clone(),
        keywords: info.keywords.clone(),
        abstract_text: info.abstract_text.clone(),
        year: info.year,
        online_first: info.online_first,
        institution: session::institution(),
        journal: info.journal.clone(),
        doi: info.doi.clone(),
        file: String::new(),
        bytes: 0,
        format: String::new(),
        dir: String::new(),
        metadata: String::new(),
        markdown: String::new(),
        images: 0,
        text_chars: 0,
        metadata_error: String::new(),
        markdown_error: String::new(),
    }
}

pub async fn fetch_pdf(pdf_url: &str, referer: &str, task: &paths::TaskDir) -> Result<Vec<u8>> {
    let resp = http::get_limited(pdf_url, referer, PDF_LIMIT).await?;
    if resp.status == 200 && is_pdf(&resp.body) {
        return Ok(resp.body);
    }
    task.write("download.bin", &resp.body)?;
    Err(explain(resp.status, &resp.body))
}

fn is_pdf(body: &[u8]) -> bool {
    body.len() > 5 && &body[..5] == b"%PDF-"
}

fn explain(status: u16, body: &[u8]) -> Error {
    let sample = &body[..body.len().min(8000)];
    let text = String::from_utf8_lossy(sample);
    if text.contains("未订购") || text.contains("没有订购") || text.contains("5042") || text.contains("5055")
    {
        return Error::NotSubscribed;
    }
    if looks_like_verify(&text) {
        return Error::Blocked;
    }
    if looks_like_login(&text) {
        return Error::CookieExpired;
    }
    if text.contains("10012") {
        return Error::msg("知网下载网关返回 10012, 会话没有跟随跳转");
    }
    Error::msg(format!("下载结果不是 PDF (HTTP {status}, {} 字节)", body.len()))
}

async fn finish(
    body: Vec<u8>,
    save_dir: &str,
    info: &PaperInfo,
    task: &paths::TaskDir,
) -> DownloadOutcome {
    let mut result = result_from(info);
    let (dir, pdf_path) = match meta::locate_paper(save_dir, info) {
        Ok(found) => found,
        Err(err) => {
            return DownloadOutcome {
                result,
                error: Some(err),
            };
        }
    };
    if let Err(err) = std::fs::write(&pdf_path, &body) {
        return DownloadOutcome {
            result,
            error: Some(Error::msg(format!("写 PDF 失败: {err}"))),
        };
    }
    let pdf_path = std::fs::canonicalize(&pdf_path).unwrap_or(pdf_path);
    let dir = std::fs::canonicalize(&dir).unwrap_or(dir);
    result.file = pdf_path.to_string_lossy().into_owned();
    result.bytes = i32::try_from(body.len()).unwrap_or(i32::MAX);
    result.format = "PDF".to_string();
    result.dir = dir.to_string_lossy().into_owned();
    let mut markdown_path = String::new();
    match mineru::to_markdown(&body, &dir, &info.url, task).await {
        Ok(exported) => {
            markdown_path = exported.path.clone();
            result.markdown = exported.path;
            result.images = exported.images;
            result.text_chars = exported.text_chars;
        }
        Err(err) => result.markdown_error = err.to_string(),
    }
    match meta::write_meta(&dir, info, &result.institution, &pdf_path, &markdown_path, result.images) {
        Ok(path) => result.metadata = path.to_string_lossy().into_owned(),
        Err(err) => result.metadata_error = err.to_string(),
    }
    DownloadOutcome { result, error: None }
}
