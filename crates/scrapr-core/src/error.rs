//! Setup-level errors.
//!
//! A failed fetch is not an error in this sense: it is reported through
//! [`crate::FetchResult::status`]. `ScraprError` is for problems that stop
//! scrapr from being configured or used at all (bad config, bad selector,
//! unreadable cookie file, ...).

use thiserror::Error;

#[derive(Debug, Error)]
pub enum ScraprError {
    #[error("config error: {0}")]
    Config(String),
    #[error("invalid URL `{0}`: {1}")]
    InvalidUrl(String, String),
    #[error("cookie file error: {0}")]
    Cookies(String),
    #[error("invalid CSS selector `{0}`: {1}")]
    Selector(String, String),
    #[error("invalid pattern `{0}`: {1}")]
    Pattern(String, String),
    #[error("browser error: {0}")]
    Browser(String),
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Other(String),
}

pub type Result<T> = std::result::Result<T, ScraprError>;
