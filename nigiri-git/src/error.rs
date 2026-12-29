use std::path::PathBuf;

use thiserror::Error;

/// Errors from `nigiri-git`.
#[derive(Debug, Error)]
pub enum Error {
    #[error("repository not found: {path}")]
    NotFound { path: PathBuf },
    #[error("not a git repository: {path}")]
    NotRepository { path: PathBuf },
    #[error("bare repository has no work tree")]
    BareRepository,
    #[error("invalid {what}: {value}")]
    InvalidArgument { what: &'static str, value: String },
    #[error("invalid URL: {message}")]
    InvalidUrl { message: String },
    #[error("permission denied: {message}")]
    PermissionDenied { message: String },
    #[error("unsupported transport: {message}")]
    UnsupportedTransport { message: String },
    #[error("network error: {message}")]
    Network { message: String },
    #[error("operation timed out after {ms} ms")]
    Timeout { ms: u64 },
    #[error("worktree error: {message}")]
    Worktree { message: String },
    #[error("config lock failed: {message}")]
    ConfigLock { message: String },
    #[error("unsupported: {message}")]
    Unsupported { message: String },
    #[error("git error in {context}: {message}")]
    Git { context: String, message: String },
    #[error("io error in {context}: {message}")]
    Io { context: String, message: String },
}

/// Redact credentials embedded in URLs in a message.
pub fn redact_urls(text: &str) -> String {
    text.split_inclusive(char::is_whitespace)
        .map(|part| {
            let word = part.trim_end_matches(char::is_whitespace);
            let whitespace = &part[word.len()..];
            redact_url(word) + whitespace
        })
        .collect()
}

/// Redact a single URL-like word.
pub fn redact_url(word: &str) -> String {
    match word.split_once("://") {
        Some((scheme, rest)) => match rest.rsplit_once('@') {
            Some((_creds, host)) if !host.contains('/') || host.split('/').next().is_some() => {
                format!("{scheme}://***@{host}")
            }
            _ => word.to_owned(),
        },
        None => word.to_owned(),
    }
}
