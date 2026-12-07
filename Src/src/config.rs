use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::paths;

#[derive(Clone, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub mineru_token: String,
    #[serde(default)]
    pub pg_url: String,
}

pub fn path() -> std::path::PathBuf {
    paths::runtime_dir().join("config.json")
}

pub fn load_and_apply() -> Result<Config> {
    let path = path();
    let config = if path.is_file() {
        let text = std::fs::read_to_string(&path)?;
        serde_json::from_str(&text).map_err(|err| Error::msg(format!("config.json 无法解析: {err}")))?
    } else {
        let config = Config {
            mineru_token: std::env::var("MINERU_TOKEN").unwrap_or_default(),
            pg_url: std::env::var("CNKI_PG_URL").unwrap_or_default(),
        };
        write(&config)?;
        config
    };
    apply(&config);
    Ok(config)
}

pub fn write(config: &Config) -> Result<()> {
    let text = serde_json::to_string_pretty(config).map_err(|err| Error::msg(format!("配置无法保存: {err}")))?;
    std::fs::write(path(), text)?;
    Ok(())
}

pub fn apply(config: &Config) {
    std::env::set_var("MINERU_TOKEN", config.mineru_token.trim());
    std::env::set_var("CNKI_PG_URL", config.pg_url.trim());
}
