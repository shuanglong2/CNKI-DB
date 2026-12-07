use thiserror::Error;

#[derive(Debug, Error)]
pub enum Error {
    #[error("CNKI Cookie 已失效, 需要重新登录")]
    CookieExpired,
    #[error("触发 CNKI 人机验证或访问受限, 请降低检索频率后重试")]
    Blocked,
    #[error("当前校园网机构未订购该文献, 无法下载 PDF")]
    NotSubscribed,
    #[error("{0}")]
    Msg(String),
}

impl Error {
    pub fn msg(text: impl Into<String>) -> Self {
        Self::Msg(text.into())
    }
}

impl From<std::io::Error> for Error {
    fn from(err: std::io::Error) -> Self {
        Self::msg(err.to_string())
    }
}

impl From<rusqlite::Error> for Error {
    fn from(err: rusqlite::Error) -> Self {
        Self::msg(err.to_string())
    }
}

impl From<tokio_postgres::Error> for Error {
    fn from(err: tokio_postgres::Error) -> Self {
        let mut text = err.to_string();
        let mut source = std::error::Error::source(&err);
        while let Some(item) = source {
            text.push_str(": ");
            text.push_str(&item.to_string());
            source = item.source();
        }
        Self::msg(text)
    }
}

pub type Result<T> = std::result::Result<T, Error>;
