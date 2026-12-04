use std::path::Path;
use std::time::Duration;

use wreq::Client;

use crate::error::{Error, Result};

const PROMPT: &str = "v1";
const SYSTEM: &str = "你在清洗学术论文的 Markdown. 修正 OCR 错字, 去掉页眉页脚和页码, 保留标题层级, 公式, 表格和图片链接. 不要补充原文没有的内容. 只输出清洗后的 Markdown.";

pub struct CleanConfig {
    pub base: String,
    pub key: String,
    pub model: String,
}

pub fn configured() -> Option<CleanConfig> {
    let base = nonempty("CNKI_CLEAN_BASE")?;
    let key = nonempty("CNKI_CLEAN_KEY")?;
    let model = nonempty("CNKI_CLEAN_MODEL")?;
    Some(CleanConfig { base, key, model })
}

pub fn prompt_version() -> &'static str {
    PROMPT
}

pub async fn clean_markdown(config: &CleanConfig, markdown: &str) -> Result<String> {
    if markdown.chars().count() > 100_000 {
        return Err(Error::msg("正文超过 10 万字, 跳过 AI 清洗"));
    }
    let client = Client::builder()
        .timeout(Duration::from_secs(180))
        .build()
        .map_err(|err| Error::msg(format!("清洗客户端初始化失败: {err}")))?;
    let body = serde_json::json!({
        "model": config.model,
        "temperature": 0,
        "messages": [
            {"role": "system", "content": SYSTEM},
            {"role": "user", "content": markdown}
        ]
    });
    let response = client
        .post(endpoint(&config.base))
        .header("Authorization", format!("Bearer {}", config.key))
        .header("Content-Type", "application/json")
        .body(body.to_string())
        .send()
        .await
        .map_err(|err| Error::msg(format!("清洗请求失败: {err}")))?;
    let status = response.status().as_u16();
    let bytes = response
        .bytes()
        .await
        .map_err(|err| Error::msg(format!("读取清洗响应失败: {err}")))?;
    if status != 200 {
        return Err(Error::msg(format!(
            "清洗 HTTP {status}: {}",
            clip(&String::from_utf8_lossy(&bytes))
        )));
    }
    let value: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|err| Error::msg(format!("清洗响应无法解析: {err}")))?;
    let text = value["choices"][0]["message"]["content"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_string();
    if text.is_empty() {
        return Err(Error::msg("清洗结果是空的"));
    }
    Ok(text)
}

pub fn write_clean(dir: &Path, text: &str) -> Result<()> {
    let path = dir.join("paper.clean.md");
    std::fs::write(path, text)?;
    Ok(())
}

fn endpoint(base: &str) -> String {
    let base = base.trim().trim_end_matches('/');
    if base.ends_with("/chat/completions") {
        base.to_string()
    } else {
        format!("{base}/chat/completions")
    }
}

fn nonempty(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn clip(text: &str) -> String {
    let mut out: String = text.chars().take(180).collect();
    if text.chars().count() > 180 {
        out.push_str("...");
    }
    out
}
