//! Settings from the environment, with the same names and defaults as server.py.

use std::{env, path::PathBuf};

pub struct Config {
    pub data: PathBuf,
    pub public: PathBuf,
    pub host: String,
    pub port: u16,
    pub signups: bool,
    pub log_requests: bool,
    pub model: String,
    /// Without a key, only Google lookups work.
    pub api_key: Option<String>,
    pub urls: Urls,
}

/// Outside services. Tests point these at local fakes.
pub struct Urls {
    pub claude: String,
    pub google: String,
    pub gutenberg: String,
    pub gutenberg_mirror: String,
    /// `{lang}` is replaced by the language code.
    pub wikisource: String,
    pub wikisource_export: String,
    pub archive: String,
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("READER_PORT must be a port number, not {0:?}")]
    Port(String),
}

impl Config {
    pub fn from_env() -> Result<Config, ConfigError> {
        let get = |name: &str, default: &str| env::var(name).unwrap_or_else(|_| default.into());
        let path = |name: &str, default: &str| env::var_os(name).map_or_else(|| default.into(), PathBuf::from);
        let filled = |name: &str| env::var(name).ok().filter(|value| !value.is_empty());
        let port = get("READER_PORT", "8095");
        Ok(Config {
            data: path("READER_DATA", "data"),
            public: path("READER_PUBLIC", "public"),
            host: get("READER_HOST", "127.0.0.1"),
            port: port.trim().parse().map_err(|_| ConfigError::Port(port))?,
            signups: get("READER_SIGNUPS", "open") != "closed",
            log_requests: filled("READER_LOG").is_some(),
            model: get("READER_MODEL", "claude-sonnet-5-5"),
            api_key: filled("ANTHROPIC_API_KEY"),
            urls: Urls {
                claude: filled("ANTHROPIC_BASE_URL").unwrap_or_else(|| "https://api.anthropic.com".into()),
                google: get("READER_GOOGLE_URL", "https://clients5.google.com/translate_a/t"),
                gutenberg: get("READER_GUTENBERG_URL", "https://www.gutenberg.org"),
                gutenberg_mirror: get("READER_GUTENBERG_MIRROR_URL", "https://gutenberg.pglaf.org"),
                wikisource: get("READER_WIKISOURCE_URL", "https://{lang}.wikisource.org"),
                wikisource_export: get("READER_WS_EXPORT_URL", "https://ws-export.wmcloud.org/"),
                archive: get("READER_ARCHIVE_URL", "https://archive.org"),
            },
        })
    }
}
