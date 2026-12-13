use thiserror::Error;

#[derive(Debug, Error)]
pub enum AppError {
    #[error("Database error: {0}")]
    Db(#[from] rusqlite::Error),
    /// Built from a `reqwest::Error` without its URL (P1-24): the URL of an Xtream request
    /// carries the username and password.
    #[error("Network error: {0}")]
    Http(String),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("Security / vault error: {0}")]
    Security(String),
    #[error("Player error: {0}")]
    Player(String),
    #[error("Invalid input: {0}")]
    Invalid(String),
    #[error("Relay error: {0}")]
    Relay(String),
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    /// A job stopped because the user cancelled it (P2-12); the previous data is kept.
    #[error("Cancelled")]
    Cancelled,
}

impl From<reqwest::Error> for AppError {
    fn from(e: reqwest::Error) -> Self {
        AppError::Http(describe_reqwest_error(e))
    }
}

/// A `reqwest::Error` as text, without its URL and with its causes ("error sending request:
/// connection refused"), scrubbed in case a cause quotes the URL anyway.
pub fn describe_reqwest_error(e: reqwest::Error) -> String {
    let e = e.without_url();
    let mut text = e.to_string();
    let mut source = std::error::Error::source(&e);
    while let Some(cause) = source {
        let c = cause.to_string();
        if !text.contains(&c) {
            text.push_str(": ");
            text.push_str(&c);
        }
        source = cause.source();
    }
    crate::security::log_scrub::scrub_sensitive(&text)
}

/// Every error that reaches the UI is scrubbed on the way out (P1-24).
impl serde::Serialize for AppError {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&crate::security::log_scrub::scrub_sensitive(&self.to_string()))
    }
}

pub type AppResult<T> = Result<T, AppError>;
