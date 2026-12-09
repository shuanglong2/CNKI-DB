use std::path::{Path, PathBuf};

use crate::error::{Error, Result};

pub fn runtime_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn tmp_dir() -> Result<PathBuf> {
    ensure(runtime_dir().join("tmp"))
}

pub fn data_dir() -> Result<PathBuf> {
    ensure(runtime_dir().join("data"))
}

pub fn meta_db() -> PathBuf {
    runtime_dir().join("Meta.db")
}

/// 一次检索或下载独占的临时目录. 不共享, 也不拿锁.
/// 结束时只删除 `tmp/{uuid}` 这一层, 不会碰到别的任务或 `tmp` 本身.
pub struct TaskDir {
    path: PathBuf,
}

impl TaskDir {
    pub fn create() -> Result<Self> {
        let path = tmp_dir()?.join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir(&path).map_err(|err| {
            Error::msg(format!("创建任务目录失败 {}: {err}", path.display()))
        })?;
        Ok(Self { path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn write(&self, name: &str, bytes: &[u8]) -> Result<PathBuf> {
        let name = plain_name(name)?;
        let path = self.path.join(name);
        std::fs::write(&path, bytes).map_err(|err| {
            Error::msg(format!("写中间文件失败 {}: {err}", path.display()))
        })?;
        Ok(path)
    }
}

impl Drop for TaskDir {
    fn drop(&mut self) {
        if owned_task_dir(&self.path) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}

fn plain_name(name: &str) -> Result<&str> {
    let name = name.trim();
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains(['/', '\\', ':'])
        || name.chars().any(|ch| ch.is_control())
    {
        return Err(Error::msg("中间文件名无效"));
    }
    Ok(name)
}

fn owned_task_dir(path: &Path) -> bool {
    let Ok(tmp) = tmp_dir() else {
        return false;
    };
    if path.parent() != Some(tmp.as_path()) {
        return false;
    }
    let Some(name) = path.file_name().and_then(|item| item.to_str()) else {
        return false;
    };
    uuid::Uuid::parse_str(name).is_ok()
}

pub fn data_root() -> Result<PathBuf> {
    let configured = crate::config::load().map(|item| item.data_root).unwrap_or_default();
    let root = if configured.trim().is_empty() {
        PathBuf::from(r"D:\Data\CNKI\Papers")
    } else {
        PathBuf::from(configured.trim())
    };
    ensure(root)
}

pub fn paper_rel(pykm: &str, year: i32, issue: &str, paper_id: &str) -> String {
    let year_name = if year > 0 { year.to_string() } else { "0".to_string() };
    format!(
        "{}/{}/{}/{}",
        safe_component(pykm, "journal"),
        year_name,
        safe_component(issue, "0"),
        safe_component(paper_id, "paper")
    )
}

pub fn paper_dir(pykm: &str, year: i32, issue: &str, paper_id: &str) -> Result<PathBuf> {
    let dir = data_root()?.join(paper_rel(pykm, year, issue, paper_id));
    std::fs::create_dir_all(&dir).map_err(|err| Error::msg(format!("创建目录失败: {err}")))?;
    Ok(dir)
}

pub fn safe_component(value: &str, fallback: &str) -> String {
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
    if value.is_empty() {
        return fallback.to_string();
    }
    value
}

fn ensure(path: PathBuf) -> Result<PathBuf> {
    std::fs::create_dir_all(&path).map_err(|err| {
        Error::msg(format!("创建目录失败 {}: {err}", path.display()))
    })?;
    Ok(path)
}
