use thiserror::Error;

use chrono::{DateTime, Utc};

/// Errors surfaced by the exporter engine.
///
/// Variants are added as the engine grows; callers should not exhaustively match
/// on this type outside the crate.
#[derive(Debug, Error)]
pub enum ExporterError {
    #[error(transparent)]
    Core(#[from] zoom_recording_core::CoreError),

    #[error("authorization is required: {0}")]
    ReauthRequired(String),

    #[error("authorization callback timed out")]
    CallbackTimeout,

    #[error("authorization callback failed: {0}")]
    Callback(String),

    #[error("authorization state did not match")]
    StateMismatch,

    #[error("authorization response is missing the {0} parameter")]
    MissingCallbackParameter(&'static str),

    #[error("authorization response has a duplicate {0} parameter")]
    DuplicateCallbackParameter(&'static str),

    #[error("authorization was denied: {0}")]
    AuthorizationDenied(String),

    #[error("browser could not be opened: {0}")]
    Browser(String),

    #[error("token endpoint returned HTTP {status}: {body}")]
    TokenEndpoint { status: u16, body: String },

    #[error("Zoom API returned HTTP {status}: {body}")]
    ApiEndpoint {
        status: u16,
        body: String,
        rate_limit: Option<Box<crate::rate_limit::RateLimitSnapshot>>,
    },

    #[error("Zoom rate limit exhausted until {until}")]
    RateLimitedUntil {
        until: DateTime<Utc>,
        snapshot: Box<crate::rate_limit::RateLimitSnapshot>,
    },

    #[error("Zoom API response is malformed: {0}")]
    MalformedResponse(String),

    #[error("download URL expired or was rejected (HTTP {status})")]
    DownloadUrlExpired { status: u16 },

    #[error("download request failed with HTTP {status}")]
    DownloadHttp { status: u16 },

    #[error("{0}")]
    ControlPaused(String),

    #[error("download integrity check failed: {0}")]
    DownloadIntegrity(String),

    #[error("insufficient disk space: need {required} bytes, have {available}")]
    DiskSpacePaused { required: u64, available: u64 },

    #[error("invalid date range: {0}")]
    InvalidDateRange(String),

    #[error("keychain operation failed: {0}")]
    Keychain(String),

    #[error("invalid token response: {0}")]
    InvalidTokenResponse(String),

    #[error("HTTP request failed: {0}")]
    Http(String),

    #[error("invalid URL: {0}")]
    Url(String),

    #[error("database error: {0}")]
    Database(String),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("{0}")]
    Message(String),

    #[error("{0}")]
    Usage(String),
}

impl From<reqwest::Error> for ExporterError {
    fn from(error: reqwest::Error) -> Self {
        Self::Http(crate::http::redacted_reqwest_error(&error))
    }
}

impl From<url::ParseError> for ExporterError {
    fn from(error: url::ParseError) -> Self {
        Self::Url(error.to_string())
    }
}

impl From<rusqlite::Error> for ExporterError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Database(error.to_string())
    }
}

impl ExporterError {
    /// True when Zoom reports that the recording no longer exists. These
    /// failures are terminal: retrying them on every run only creates noise.
    pub fn is_permanently_unavailable(&self) -> bool {
        matches!(
            self,
            Self::ApiEndpoint {
                status: 404 | 410,
                ..
            } | Self::DownloadHttp { status: 404 | 410 }
                | Self::DownloadUrlExpired { status: 410 }
        )
    }

    /// True when the error means the run cannot continue until the operator
    /// intervenes (credentials, keychain, database, or local I/O).
    pub fn is_fatal(&self) -> bool {
        matches!(
            self,
            Self::ReauthRequired(_)
                | Self::TokenEndpoint { .. }
                | Self::Keychain(_)
                | Self::Database(_)
                | Self::Io(_)
                | Self::Url(_)
                | Self::InvalidTokenResponse(_)
        )
    }
}

pub type Result<T> = std::result::Result<T, ExporterError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reqwest_errors_do_not_leak_the_request_url() {
        let error = reqwest::Client::new()
            .get("http://127.0.0.1:1/private/signed-url?token=secret-token")
            .send()
            .await
            .expect_err("connection refused");
        let text = ExporterError::from(error).to_string();
        assert!(!text.contains("127.0.0.1"));
        assert!(!text.contains("secret-token"));
        assert!(text.contains("connection failed"));
    }
}
