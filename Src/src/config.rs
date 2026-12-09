use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::paths;

#[derive(Clone, Serialize, Deserialize)]
pub struct OcrBackend {
    #[serde(default = "default_ocr_name")]
    pub name: String,
    #[serde(default = "default_ocr_url")]
    pub url: String,
    #[serde(default = "default_protocol")]
    pub protocol: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub mineru_token: String,
    #[serde(default)]
    pub pg_url: String,
    #[serde(default = "default_ocr_name")]
    pub ocr: String,
    #[serde(default)]
    pub ocr_backends: Vec<OcrBackend>,
    #[serde(default = "default_data_root")]
    pub data_root: String,
    #[serde(default)]
    pub embed_url: String,
    #[serde(default)]
    pub rerank_url: String,
    #[serde(default = "default_embed_dim")]
    pub embed_dim: i32,
}

fn default_ocr_name() -> String {
    "ddddocr".to_string()
}

fn default_ocr_url() -> String {
    "http://127.0.0.1:8000".to_string()
}

fn default_protocol() -> String {
    "ddddocr".to_string()
}

fn default_data_root() -> String {
    r"D:\Data\CNKI\Papers".to_string()
}

fn default_embed_dim() -> i32 {
    1024
}

impl Default for OcrBackend {
    fn default() -> Self {
        Self {
            name: default_ocr_name(),
            url: default_ocr_url(),
            protocol: default_protocol(),
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        let mut config = Self {
            mineru_token: String::new(),
            pg_url: String::new(),
            ocr: String::new(),
            ocr_backends: Vec::new(),
            data_root: default_data_root(),
            embed_url: String::new(),
            rerank_url: String::new(),
            embed_dim: default_embed_dim(),
        };
        config.ensure_defaults();
        config
    }
}

impl Config {
    pub fn ensure_defaults(&mut self) {
        if self.ocr.trim().is_empty() {
            self.ocr = default_ocr_name();
        } else {
            self.ocr = self.ocr.trim().to_string();
        }
        if self.ocr_backends.is_empty() {
            self.ocr_backends.push(OcrBackend {
                name: self.ocr.clone(),
                url: default_ocr_url(),
                protocol: default_protocol(),
            });
        }
        for backend in &mut self.ocr_backends {
            if backend.name.trim().is_empty() {
                backend.name = default_ocr_name();
            }
            if backend.url.trim().is_empty() {
                backend.url = default_ocr_url();
            }
            if backend.protocol.trim().is_empty() {
                backend.protocol = default_protocol();
            }
            backend.name = backend.name.trim().to_string();
            backend.url = backend.url.trim().trim_end_matches('/').to_string();
            backend.protocol = backend.protocol.trim().to_string();
        }
        if self.data_root.trim().is_empty() {
            self.data_root = default_data_root();
        }
        self.data_root = self.data_root.trim().to_string();
        self.embed_url = self.embed_url.trim().trim_end_matches('/').to_string();
        self.rerank_url = self.rerank_url.trim().trim_end_matches('/').to_string();
        if self.embed_dim <= 0 {
            self.embed_dim = default_embed_dim();
        }
    }

    pub fn active(&self) -> Result<OcrBackend> {
        self.ocr_backends
            .iter()
            .find(|item| item.name == self.ocr)
            .cloned()
            .ok_or_else(|| {
                Error::msg(format!(
                    "config.json 的 ocr 指向 {}, 但 ocr_backends 里没有这个名字",
                    self.ocr
                ))
            })
    }

    pub fn set_active(&mut self, name: &str, url: &str) -> Result<()> {
        let name = name.trim();
        let url = url.trim().trim_end_matches('/');
        if name.is_empty() || url.is_empty() {
            return Err(Error::msg("识别后端的名称和地址都不能空"));
        }
        if let Some(backend) = self.ocr_backends.iter_mut().find(|item| item.name == name) {
            backend.url = url.to_string();
            if backend.protocol.trim().is_empty() {
                backend.protocol = default_protocol();
            }
        } else {
            self.ocr_backends.push(OcrBackend {
                name: name.to_string(),
                url: url.to_string(),
                protocol: default_protocol(),
            });
        }
        self.ocr = name.to_string();
        Ok(())
    }
}

pub fn path() -> std::path::PathBuf {
    paths::runtime_dir().join("config.json")
}

pub fn load() -> Result<Config> {
    let path = path();
    let mut config = if path.is_file() {
        let text = std::fs::read_to_string(&path)?;
        serde_json::from_str(&text).map_err(|err| Error::msg(format!("config.json 无法解析: {err}")))?
    } else {
        let mut config = Config::default();
        config.ensure_defaults();
        write(&config)?;
        config
    };
    config.ensure_defaults();
    Ok(config)
}

pub fn write(config: &Config) -> Result<()> {
    let text = serde_json::to_string_pretty(config).map_err(|err| Error::msg(format!("配置无法保存: {err}")))?;
    std::fs::write(path(), text)?;
    Ok(())
}

