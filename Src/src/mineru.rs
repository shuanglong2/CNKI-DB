use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use regex::Regex;
use serde::Deserialize;
use sha1::{Digest, Sha1};
use wreq::redirect::Policy;
use wreq::Client;

use crate::error::{Error, Result};
use crate::paths;

const API: &str = "https://mineru.net";
const POLL_EVERY: Duration = Duration::from_secs(5);
const POLL_TIMES: u32 = 120;
const ZIP_LIMIT: usize = 200 << 20;

pub struct MarkdownExport {
    pub path: String,
    pub images: i32,
    pub text_chars: i32,
}

pub struct ConvertJob {
    pub href: String,
    pub pdf_path: PathBuf,
    pub dir: PathBuf,
}

pub async fn convert_many(jobs: &[ConvertJob]) -> Result<Vec<std::result::Result<MarkdownExport, Error>>> {
    if jobs.is_empty() {
        return Ok(Vec::new());
    }
    let token = token()?;
    let task = paths::TaskDir::create()?;
    let mut files = Vec::new();
    for job in jobs {
        files.push((format!("{}.pdf", data_id(&job.href)), data_id(&job.href)));
    }
    let created = apply_upload_many(&token, &files).await?;
    if created.file_urls.len() < jobs.len() {
        return Err(Error::msg("MinerU 返回的上传地址数量不够"));
    }
    for (index, job) in jobs.iter().enumerate() {
        let pdf = std::fs::read(&job.pdf_path)?;
        put_pdf(&created.file_urls[index], &pdf).await?;
    }
    let items = wait_batch(&token, &created.batch_id, jobs.len()).await?;
    let mut out = Vec::with_capacity(jobs.len());
    for (index, job) in jobs.iter().enumerate() {
        let item = items.iter().find(|item| item.data_id == data_id(&job.href)).or_else(|| items.get(index));
        let Some(item) = item else {
            out.push(Err(Error::msg("MinerU 没有返回这一篇的结果")));
            continue;
        };
        if item.state == "failed" {
            let reason = if item.err_msg.is_empty() {
                "未知原因".to_string()
            } else {
                item.err_msg.clone()
            };
            out.push(Err(Error::msg(format!("MinerU 解析失败: {reason}"))));
            continue;
        }
        if item.full_zip_url.is_empty() {
            out.push(Err(Error::msg("MinerU 完成了任务, 但没有结果压缩包")));
            continue;
        }
        match download_zip(&item.full_zip_url).await.and_then(|zip| {
            let _ = task.write(&format!("mineru-{index}.zip"), &zip);
            unpack(&zip, &job.dir)
        }) {
            Ok(exported) => out.push(Ok(exported)),
            Err(err) => out.push(Err(err)),
        }
    }
    Ok(out)
}

pub async fn to_markdown(
    pdf: &[u8],
    dir: &Path,
    href: &str,
    task: &paths::TaskDir,
) -> Result<MarkdownExport> {
    let token = token()?;
    let data_id = data_id(href);
    let created = apply_upload(&token, &data_id).await?;
    let upload = created
        .file_urls
        .first()
        .ok_or_else(|| Error::msg("MinerU 没有返回上传地址"))?;
    put_pdf(upload, pdf).await?;
    let zip_url = wait_zip(&token, &created.batch_id).await?;
    let zip = download_zip(&zip_url).await?;
    task.write("mineru.zip", &zip)?;
    unpack(&zip, dir)
}

fn token() -> Result<String> {
    let value = crate::config::load()?.mineru_token.trim().to_string();
    if value.is_empty() {
        return Err(Error::msg("config.json 里没有 mineru_token"));
    }
    Ok(value)
}

fn data_id(href: &str) -> String {
    let sum = Sha1::digest(href.as_bytes());
    sum.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn client() -> Result<&'static Client> {
    static CLIENT: OnceLock<Client> = OnceLock::new();
    if let Some(client) = CLIENT.get() {
        return Ok(client);
    }
    let built = Client::builder()
        .timeout(Duration::from_secs(180))
        .connect_timeout(Duration::from_secs(20))
        .redirect(Policy::limited(10))
        .build()
        .map_err(|err| Error::msg(format!("MinerU 客户端初始化失败: {err}")))?;
    Ok(CLIENT.get_or_init(|| built))
}

async fn apply_upload_many(token: &str, files: &[(String, String)]) -> Result<BatchCreated> {
    let files: Vec<_> = files
        .iter()
        .map(|(name, data_id)| {
            serde_json::json!({
                "name": name,
                "data_id": data_id,
                "is_ocr": true
            })
        })
        .collect();
    let body = serde_json::json!({
        "files": files,
        "model_version": "vlm",
        "enable_formula": true,
        "enable_table": true,
        "language": "ch"
    });
    let bytes = api_json(
        "POST",
        &format!("{API}/api/v4/file-urls/batch"),
        token,
        Some(body.to_string()),
    )
    .await?;
    let parsed: Api<BatchCreated> = parse_api(&bytes)?;
    parsed.data.ok_or_else(|| Error::msg("MinerU 没有返回任务号"))
}

async fn apply_upload(token: &str, data_id: &str) -> Result<BatchCreated> {
    let body = serde_json::json!({
        "files": [{
            "name": "paper.pdf",
            "data_id": data_id,
            "is_ocr": true
        }],
        "model_version": "vlm",
        "enable_formula": true,
        "enable_table": true,
        "language": "ch"
    });
    let bytes = api_json(
        "POST",
        &format!("{API}/api/v4/file-urls/batch"),
        token,
        Some(body.to_string()),
    )
    .await?;
    let parsed: Api<BatchCreated> = parse_api(&bytes)?;
    parsed.data.ok_or_else(|| Error::msg("MinerU 没有返回任务号"))
}

async fn put_pdf(url: &str, pdf: &[u8]) -> Result<()> {
    let response = client()?
        .put(url)
        .body(pdf.to_vec())
        .send()
        .await
        .map_err(|err| Error::msg(format!("上传 PDF 失败: {err}")))?;
    let status = response.status().as_u16();
    if status == 200 || status == 204 {
        return Ok(());
    }
    Err(Error::msg(format!("上传 PDF 失败, HTTP {status}")))
}

async fn wait_batch(token: &str, batch_id: &str, count: usize) -> Result<Vec<ExtractItem>> {
    let url = format!("{API}/api/v4/extract-results/batch/{batch_id}");
    let times = if count > 1 { POLL_TIMES * 2 } else { POLL_TIMES };
    for _ in 0..times {
        let bytes = api_json("GET", &url, token, None).await?;
        let parsed: Api<BatchStatus> = parse_api(&bytes)?;
        let items = parsed
            .data
            .map(|data| data.extract_result)
            .unwrap_or_default();
        let settled = items.len() >= count
            && items.iter().all(|item| item.state == "done" || item.state == "failed");
        if settled {
            return Ok(items);
        }
        tokio::time::sleep(POLL_EVERY).await;
    }
    Err(Error::msg("MinerU 解析超时, 批量任务没有全部完成"))
}

async fn wait_zip(token: &str, batch_id: &str) -> Result<String> {
    let url = format!("{API}/api/v4/extract-results/batch/{batch_id}");
    for _ in 0..POLL_TIMES {
        let bytes = api_json("GET", &url, token, None).await?;
        let parsed: Api<BatchStatus> = parse_api(&bytes)?;
        let item = parsed
            .data
            .as_ref()
            .and_then(|data| data.extract_result.first());
        if let Some(item) = item {
            match item.state.as_str() {
                "done" if !item.full_zip_url.is_empty() => return Ok(item.full_zip_url.clone()),
                "done" => return Err(Error::msg("MinerU 完成了任务, 但没有结果压缩包")),
                "failed" => {
                    let reason = if item.err_msg.is_empty() {
                        "未知原因".to_string()
                    } else {
                        item.err_msg.clone()
                    };
                    return Err(Error::msg(format!("MinerU 解析失败: {reason}")));
                }
                "waiting-file" | "pending" | "running" | "converting" => {}
                other => {
                    return Err(Error::msg(format!("MinerU 返回了未知状态: {other}")));
                }
            }
        }
        tokio::time::sleep(POLL_EVERY).await;
    }
    Err(Error::msg("MinerU 解析超时, 10 分钟内没有完成"))
}

async fn download_zip(url: &str) -> Result<Vec<u8>> {
    let response = client()?
        .get(url)
        .send()
        .await
        .map_err(|err| Error::msg(format!("下载解析结果失败: {err}")))?;
    let status = response.status().as_u16();
    let bytes = response
        .bytes()
        .await
        .map_err(|err| Error::msg(format!("读取解析结果失败: {err}")))?;
    if status != 200 {
        return Err(Error::msg(format!(
            "下载解析结果失败, HTTP {status}, {} 字节",
            bytes.len()
        )));
    }
    if bytes.len() > ZIP_LIMIT {
        return Err(Error::msg("解析结果压缩包超过 200MB"));
    }
    Ok(bytes.to_vec())
}

async fn api_json(method: &str, url: &str, token: &str, body: Option<String>) -> Result<Vec<u8>> {
    let client = client()?;
    let response = if method == "POST" {
        client
            .post(url)
            .header("Authorization", format!("Bearer {token}"))
            .header("Content-Type", "application/json")
            .body(body.unwrap_or_default())
            .send()
            .await
    } else {
        client
            .get(url)
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await
    }
    .map_err(|err| Error::msg(format!("MinerU 请求失败: {err}")))?;
    let status = response.status().as_u16();
    let bytes = response
        .bytes()
        .await
        .map_err(|err| Error::msg(format!("读取 MinerU 响应失败: {err}")))?;
    if status != 200 {
        return Err(Error::msg(format!(
            "MinerU HTTP {status}: {}",
            clip(&String::from_utf8_lossy(&bytes))
        )));
    }
    Ok(bytes.to_vec())
}

fn parse_api<T: for<'de> Deserialize<'de>>(bytes: &[u8]) -> Result<Api<T>> {
    let parsed: Api<T> = serde_json::from_slice(bytes)
        .map_err(|err| Error::msg(format!("MinerU 响应无法解析: {err}: {}", clip(&String::from_utf8_lossy(bytes)))))?;
    if parsed.code != 0 {
        return Err(Error::msg(format!(
            "MinerU 返回 code {}: {}",
            parsed.code,
            if parsed.msg.is_empty() {
                "无说明".to_string()
            } else {
                parsed.msg
            }
        )));
    }
    Ok(parsed)
}

fn unpack(bytes: &[u8], dir: &Path) -> Result<MarkdownExport> {
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes))
        .map_err(|err| Error::msg(format!("解析结果不是压缩包: {err}")))?;
    let mut markdown_at: Option<(usize, String)> = None;
    for index in 0..archive.len() {
        let file = archive
            .by_index(index)
            .map_err(|err| Error::msg(format!("读取压缩包失败: {err}")))?;
        if file.enclosed_name().is_none() {
            continue;
        }
        let name = file.name().replace('\\', "/");
        if name.ends_with("full.md") && markdown_at.as_ref().is_none_or(|(_, old)| name.len() < old.len())
        {
            markdown_at = Some((index, name));
        }
    }
    let Some((md_index, _)) = markdown_at else {
        return Err(Error::msg("压缩包里没有 full.md"));
    };
    let markdown = read_entry(&mut archive, md_index)?;
    let text = String::from_utf8(markdown)
        .map_err(|err| Error::msg(format!("full.md 不是 UTF-8: {err}")))?;
    let images = extract_images(&mut archive, dir)?;
    let text = rewrite_images(&text);
    let md_path = dir.join("paper.md");
    std::fs::write(&md_path, &text).map_err(|err| Error::msg(format!("写 paper.md 失败: {err}")))?;
    Ok(MarkdownExport {
        path: md_path.to_string_lossy().into_owned(),
        images,
        text_chars: i32::try_from(text.chars().count()).unwrap_or(i32::MAX),
    })
}

fn extract_images(archive: &mut zip::ZipArchive<Cursor<&[u8]>>, dir: &Path) -> Result<i32> {
    let image_dir = dir.join("images");
    std::fs::create_dir_all(&image_dir).map_err(|err| Error::msg(format!("创建图片目录失败: {err}")))?;
    let mut count = 0i32;
    for index in 0..archive.len() {
        let mut file = archive
            .by_index(index)
            .map_err(|err| Error::msg(format!("读取压缩包失败: {err}")))?;
        if file.is_dir() {
            continue;
        }
        let name = file
            .enclosed_name()
            .and_then(|path| path.file_name().map(|item| item.to_string_lossy().into_owned()));
        let Some(name) = name else {
            continue;
        };
        if !is_image_name(&name) || file.size() > ZIP_LIMIT as u64 {
            continue;
        }
        let dest = image_dir.join(&name);
        let mut out = std::fs::File::create(&dest).map_err(|err| Error::msg(format!("写图片失败: {err}")))?;
        std::io::copy(&mut file, &mut out).map_err(|err| Error::msg(format!("写图片失败: {err}")))?;
        count += 1;
    }
    Ok(count)
}

fn is_image_name(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    [".png", ".jpg", ".jpeg", ".gif", ".webp", ".bmp"]
        .iter()
        .any(|ext| name.ends_with(ext))
}

fn rewrite_images(text: &str) -> String {
    static IMAGE: OnceLock<Regex> = OnceLock::new();
    let image = IMAGE.get_or_init(|| Regex::new(r"!\[([^\]]*)\]\(([^)]+)\)").expect("image-link"));
    image
        .replace_all(text, |caps: &regex::Captures| {
            let alt = caps.get(1).map(|item| item.as_str()).unwrap_or("");
            let path = caps.get(2).map(|item| item.as_str()).unwrap_or("");
            let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
            if is_image_name(name) {
                format!("![{alt}](images/{name})")
            } else {
                caps.get(0).map(|item| item.as_str().to_string()).unwrap_or_default()
            }
        })
        .into_owned()
}

pub fn plain_markdown(text: &str) -> String {
    static IMAGE: OnceLock<Regex> = OnceLock::new();
    static TAG: OnceLock<Regex> = OnceLock::new();
    let image = IMAGE.get_or_init(|| Regex::new(r"!\[([^\]]*)\]\([^)]*\)").expect("image"));
    let tag = TAG.get_or_init(|| Regex::new(r"(?i)<img\b[^>]*>").expect("img"));
    let with_alt = image.replace_all(text, "$1");
    tag.replace_all(&with_alt, "").into_owned()
}

fn read_entry(archive: &mut zip::ZipArchive<Cursor<&[u8]>>, index: usize) -> Result<Vec<u8>> {
    let mut file = archive
        .by_index(index)
        .map_err(|err| Error::msg(format!("读取 full.md 失败: {err}")))?;
    if file.size() > ZIP_LIMIT as u64 {
        return Err(Error::msg("full.md 超过限制"));
    }
    let mut buf = Vec::new();
    file.read_to_end(&mut buf)
        .map_err(|err| Error::msg(format!("读取 full.md 失败: {err}")))?;
    Ok(buf)
}

fn clip(text: &str) -> String {
    let mut out: String = text.chars().take(240).collect();
    if text.chars().count() > 240 {
        out.push_str("...");
    }
    out
}

#[derive(Debug, Deserialize)]
struct Api<T> {
    code: i32,
    #[serde(default)]
    msg: String,
    data: Option<T>,
}

#[derive(Debug, Deserialize)]
struct BatchCreated {
    batch_id: String,
    file_urls: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct BatchStatus {
    extract_result: Vec<ExtractItem>,
}

#[derive(Debug, Deserialize)]
struct ExtractItem {
    #[serde(default)]
    data_id: String,
    state: String,
    #[serde(default)]
    err_msg: String,
    #[serde(default)]
    full_zip_url: String,
}
