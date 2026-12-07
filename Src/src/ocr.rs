use std::sync::OnceLock;
use std::time::Duration;

use base64::Engine;
use serde_json::Value;
use wreq::redirect::Policy;
use wreq::Client;

use crate::config::OcrBackend;
use crate::error::{Error, Result};

pub struct BBox {
    pub x1: u32,
    pub y1: u32,
    pub x2: u32,
    pub y2: u32,
}

pub async fn status(backend: &OcrBackend) -> Result<Vec<String>> {
    let data = request(backend, "GET", "/status", None).await?;
    let features: Vec<String> = data["enabled_features"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    if !features.iter().any(|item| item == "ocr") || !features.iter().any(|item| item == "det") {
        let shown = if features.is_empty() {
            "没有开启任何功能".to_string()
        } else {
            features.join(", ")
        };
        return Err(Error::msg(format!(
            "识别服务 {} 需要同时开启 ocr 和 det, 现在是 {shown}",
            backend.url
        )));
    }
    Ok(features)
}

pub async fn detect(backend: &OcrBackend, image: &[u8]) -> Result<Vec<BBox>> {
    let body = serde_json::json!({
        "image": base64::engine::general_purpose::STANDARD.encode(image),
    });
    let data = request(backend, "POST", "/det", Some(body)).await?;
    let Some(items) = data["bboxes"].as_array() else {
        return Err(Error::msg("识别服务没有返回文字框"));
    };
    let mut boxes = Vec::new();
    for item in items {
        let Some(nums) = item.as_array() else {
            continue;
        };
        if nums.len() < 4 {
            continue;
        }
        let Some(x1) = number(&nums[0]) else { continue };
        let Some(y1) = number(&nums[1]) else { continue };
        let Some(x2) = number(&nums[2]) else { continue };
        let Some(y2) = number(&nums[3]) else { continue };
        if x2 <= x1 || y2 <= y1 {
            continue;
        }
        boxes.push(BBox { x1, y1, x2, y2 });
    }
    Ok(boxes)
}

pub async fn recognize(backend: &OcrBackend, image: &[u8], charset: &str) -> Result<String> {
    let mut body = serde_json::json!({
        "image": base64::engine::general_purpose::STANDARD.encode(image),
        "png_fix": true,
    });
    if let Some(range) = charset_range(charset) {
        body["charset_range"] = Value::String(range.to_string());
    }
    let data = request(backend, "POST", "/ocr", Some(body)).await?;
    Ok(data["text"].as_str().unwrap_or("").trim().to_string())
}

fn charset_range(chars: &str) -> Option<&str> {
    match chars {
        "" | "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" => None,
        other => Some(other),
    }
}

fn number(value: &Value) -> Option<u32> {
    value
        .as_u64()
        .map(|item| item as u32)
        .or_else(|| value.as_i64().map(|item| item.max(0) as u32))
        .or_else(|| value.as_f64().map(|item| item.max(0.0) as u32))
}

async fn request(backend: &OcrBackend, method: &str, path: &str, body: Option<Value>) -> Result<Value> {
    if backend.protocol != "ddddocr" {
        return Err(Error::msg(format!(
            "还不认识的识别协议 {}, 目前只接 ddddocr 的 /ocr /det /status",
            backend.protocol
        )));
    }
    let url = format!("{}{path}", backend.url.trim_end_matches('/'));
    let client = client()?;
    let pending = match method {
        "GET" => client.get(&url),
        _ => client
            .post(&url)
            .header("content-type", "application/json")
            .body(body.unwrap_or(Value::Null).to_string()),
    };
    let response = pending.send().await.map_err(|err| {
        Error::msg(format!(
            "识别服务 {} 没有连上: {err}",
            backend.url
        ))
    })?;
    let status = response.status().as_u16();
    let text = response
        .text()
        .await
        .map_err(|err| Error::msg(format!("识别服务 {url} 响应读不出来: {err}")))?;
    let value: Value = serde_json::from_str(&text)
        .map_err(|_| Error::msg(format!("识别服务 {url} 返回的不是 JSON (HTTP {status})")))?;
    let code = value["code"].as_u64().unwrap_or(u64::from(status));
    if code != 200 {
        let msg = value["msg"].as_str().unwrap_or("").trim();
        let msg = if msg.is_empty() {
            format!("HTTP {status}")
        } else {
            msg.to_string()
        };
        return Err(Error::msg(format!("识别服务 {url} {msg}")));
    }
    Ok(value["data"].clone())
}

fn client() -> Result<&'static Client> {
    static CLIENT: OnceLock<Client> = OnceLock::new();
    if let Some(ready) = CLIENT.get() {
        return Ok(ready);
    }
    let built = Client::builder()
        .redirect(Policy::none())
        .timeout(Duration::from_secs(60))
        .connect_timeout(Duration::from_secs(5))
        .build()
        .map_err(|err| Error::msg(format!("识别客户端初始化失败: {err}")))?;
    Ok(CLIENT.get_or_init(|| built))
}
