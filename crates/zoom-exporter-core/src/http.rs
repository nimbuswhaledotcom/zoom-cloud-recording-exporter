//! Shared HTTP client policy for the exporter.
//!
//! Production code must build every HTTP client through this module so the
//! documented timeout, TLS, redirect, and redaction policy is applied
//! consistently to the API, token endpoint, and download hosts.

use std::time::Duration;

use reqwest::redirect;
use reqwest::{Client, Url};

use crate::error::{ExporterError, Result};

/// Connection establishment timeout for every production client.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Overall request timeout for Zoom API and token-endpoint calls.
pub const API_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
/// Idle read timeout for a download stream.
pub const DOWNLOAD_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
/// Maximum redirect hops followed by any production client.
pub const MAX_REDIRECTS: usize = 5;

/// Builds the client used for Zoom API and OAuth token requests.
pub fn build_api_client() -> Result<Client> {
    common_builder()
        .timeout(API_REQUEST_TIMEOUT)
        .build()
        .map_err(|error| ExporterError::Http(redacted_reqwest_error(&error)))
}

/// Builds the client used for recording downloads.
///
/// The client has no whole-request timeout because recordings can take hours;
/// the streaming reader enforces [`DOWNLOAD_IDLE_TIMEOUT`] between chunks.
pub fn build_download_client() -> Result<Client> {
    common_builder()
        .read_timeout(DOWNLOAD_IDLE_TIMEOUT)
        .build()
        .map_err(|error| ExporterError::Http(redacted_reqwest_error(&error)))
}

fn common_builder() -> reqwest::ClientBuilder {
    Client::builder()
        .use_rustls_tls()
        .connect_timeout(CONNECT_TIMEOUT)
        .redirect(redirect::Policy::custom(|attempt| {
            if attempt.previous().len() > MAX_REDIRECTS {
                attempt.error("too many redirects")
            } else if !redirect_is_allowed(attempt.previous(), attempt.url()) {
                attempt.error("redirect used a non-HTTPS host or downgraded the scheme")
            } else {
                attempt.follow()
            }
        }))
        .user_agent(format!("zoom-cloud-exporter/{}", crate::VERSION))
}

/// Allows HTTPS everywhere and plain HTTP only for loopback test/dev hosts.
pub fn is_secure_or_loopback(url: &Url) -> bool {
    match url.scheme() {
        "https" => true,
        "http" => is_loopback_host(url),
        _ => false,
    }
}

/// Validates a download URL before the first request. The URL itself is a
/// signed secret and must not be included in error text.
pub fn validate_download_url(value: &str) -> Result<Url> {
    let url = Url::parse(value).map_err(|error| ExporterError::Url(error.to_string()))?;
    if !is_secure_or_loopback(&url) {
        return Err(ExporterError::Url(
            "download URL must use HTTPS (HTTP is allowed only for loopback hosts)".into(),
        ));
    }
    Ok(url)
}

/// Parses a configured endpoint URL. HTTPS is accepted anywhere; plain HTTP is
/// accepted only for loopback hosts, which keeps local mock servers usable.
pub fn parse_secure_url(value: &str) -> Result<Url> {
    let url = Url::parse(value).map_err(|error| ExporterError::Url(error.to_string()))?;
    if !is_secure_or_loopback(&url) {
        return Err(ExporterError::Url(format!(
            "URL must use HTTPS (HTTP is allowed only for loopback hosts): {value}"
        )));
    }
    Ok(url)
}

fn redirect_is_allowed(previous: &[Url], next: &Url) -> bool {
    if !is_secure_or_loopback(next) {
        return false;
    }
    // No HTTPS -> HTTP downgrade, even for loopback.
    if let Some(last) = previous.last() {
        if last.scheme() == "https" && next.scheme() == "http" {
            return false;
        }
    }
    true
}

fn is_loopback_host(url: &Url) -> bool {
    match url.host() {
        Some(url::Host::Ipv4(address)) => address.is_loopback(),
        Some(url::Host::Ipv6(address)) => address.is_loopback(),
        Some(url::Host::Domain(name)) => name.eq_ignore_ascii_case("localhost"),
        None => false,
    }
}

/// Maps a reqwest transport error to structural text that never contains the
/// request URL. Signed download URLs stay out of logs and persisted errors.
pub fn redacted_reqwest_error(error: &reqwest::Error) -> String {
    let mut message = if error.is_timeout() {
        "request timed out"
    } else if error.is_connect() {
        "connection failed"
    } else if error.is_redirect() {
        "redirect failed"
    } else if error.is_body() {
        "response body failed"
    } else if error.is_decode() {
        "response decode failed"
    } else {
        "request failed"
    }
    .to_owned();
    if let Some(status) = error.status() {
        message.push_str(&format!(" (HTTP {status})"));
    }
    message
}

/// Redacts a URL for a log line: scheme, host, and path only, never the query.
pub fn redacted_url(url: &Url) -> String {
    match url.port() {
        Some(port) => format!(
            "{}://{}:{port}{}",
            url.scheme(),
            url.host_str().unwrap_or("?"),
            url.path()
        ),
        None => format!(
            "{}://{}{}",
            url.scheme(),
            url.host_str().unwrap_or("?"),
            url.path()
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn https_and_loopback_http_are_allowed() {
        assert!(validate_download_url("https://zoom.us/rec/download?token=secret").is_ok());
        assert!(validate_download_url("http://127.0.0.1:8080/file").is_ok());
        assert!(validate_download_url("http://localhost/file").is_ok());
        assert!(validate_download_url("http://[::1]:8080/file").is_ok());
    }

    #[test]
    fn non_loopback_http_is_rejected() {
        let error = validate_download_url("http://example.com/file?sig=secret").unwrap_err();
        let text = error.to_string();
        assert!(text.contains("HTTPS"));
        assert!(!text.contains("sig=secret"));
    }

    #[test]
    fn redirects_reject_https_to_http_downgrade() {
        let https = Url::parse("https://zoom.us/file").unwrap();
        let http = Url::parse("http://cdn.example.com/file").unwrap();
        let http_loopback = Url::parse("http://127.0.0.1/file").unwrap();
        assert!(!redirect_is_allowed(std::slice::from_ref(&https), &http));
        assert!(!redirect_is_allowed(
            std::slice::from_ref(&https),
            &http_loopback
        ));
        assert!(redirect_is_allowed(
            &[Url::parse("http://127.0.0.1/a").unwrap()],
            &http_loopback
        ));
        assert!(redirect_is_allowed(
            &[https],
            &Url::parse("https://cdn.example.com/file").unwrap()
        ));
    }

    #[test]
    fn redacted_url_keeps_host_and_path_only() {
        let url = Url::parse("https://zoom.us/rec/download?token=secret").unwrap();
        assert_eq!(redacted_url(&url), "https://zoom.us/rec/download");
        assert!(!redacted_url(&url).contains("secret"));
    }

    #[test]
    fn production_clients_build() {
        assert_eq!(CONNECT_TIMEOUT, Duration::from_secs(15));
        assert_eq!(API_REQUEST_TIMEOUT, Duration::from_secs(60));
        assert_eq!(DOWNLOAD_IDLE_TIMEOUT, Duration::from_secs(60));
        assert_eq!(MAX_REDIRECTS, 5);
        assert!(build_api_client().is_ok());
        assert!(build_download_client().is_ok());
    }
}
