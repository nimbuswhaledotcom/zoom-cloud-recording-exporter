//! Zoom OAuth 2.0 Authorization Code + PKCE, loopback callback handling, and
//! rotating token bundles.
//!
//! The exporter is a public OAuth client: it uses a public client ID, never a
//! client secret, and never sends an `Authorization` header to the token
//! endpoint. Tokens are persisted by a [`TokenStore`] implementation; the
//! production implementation is the OS keychain adapter in
//! `zoom-exporter-agent`. Tests use [`MemoryTokenStore`].

use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use url::Url;

use crate::error::{ExporterError, Result};
use crate::identity::ZoomIdentity;

pub const ZOOM_AUTHORIZE_URL: &str = "https://zoom.us/oauth/authorize";
pub const ZOOM_TOKEN_URL: &str = "https://zoom.us/oauth/token";
pub const DEFAULT_API_URL: &str = "https://api.zoom.us";
pub const CALLBACK_PATH: &str = "/callback";
pub const DEFAULT_KEYCHAIN_REFERENCE: &str = "zoom-cloud-exporter/zoom-oauth";

/// The complete authorization flow, including waiting for the browser, has this
/// upper bound.
pub const CALLBACK_TIMEOUT: Duration = Duration::from_secs(300);

/// Access tokens are refreshed proactively this long before they expire.
pub const REFRESH_MARGIN_SECONDS: i64 = 300;

const MAX_ERROR_BODY_CHARS: usize = 512;
const MAX_CALLBACK_REQUEST_BYTES: usize = 16 * 1024;
/// Zoom API and token responses are small JSON documents. Anything larger is a
/// provider problem, and buffering it without a limit can grow memory.
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
const CALLBACK_READ_TIMEOUT: Duration = Duration::from_secs(5);

// ---------------------------------------------------------------------------
// PKCE and state generation
// ---------------------------------------------------------------------------

/// A PKCE verifier and its S256 challenge.
#[derive(Clone, PartialEq, Eq)]
pub struct Pkce {
    pub verifier: String,
    pub challenge: String,
}

impl fmt::Debug for Pkce {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Pkce")
            .field("verifier", &"<redacted>")
            .field("challenge", &self.challenge)
            .finish()
    }
}

/// Generates a 32-byte random verifier and its S256 challenge. The verifier is
/// 43 base64url characters without padding, as RFC 7636 requires.
pub fn generate_pkce() -> Result<Pkce> {
    let verifier = random_base64url(32)?;
    let challenge = s256_challenge(&verifier);
    Ok(Pkce {
        verifier,
        challenge,
    })
}

/// Generates a 32-byte random OAuth state value, base64url without padding.
pub fn generate_state() -> Result<String> {
    random_base64url(32)
}

/// Computes the RFC 7636 S256 challenge for a verifier.
pub fn s256_challenge(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(digest)
}

fn random_base64url(bytes: usize) -> Result<String> {
    let mut buffer = vec![0u8; bytes];
    getrandom::getrandom(&mut buffer).map_err(|error| {
        ExporterError::Message(format!("secure random generation failed: {error}"))
    })?;
    Ok(URL_SAFE_NO_PAD.encode(buffer))
}

/// Builds the Zoom authorization URL. The public client ID is visible in the
/// URL; no client secret is ever included.
pub fn build_authorize_url(
    authorize_endpoint: &str,
    client_id: &str,
    redirect_uri: &str,
    state: &str,
    challenge: &str,
) -> Result<Url> {
    let mut url = Url::parse(authorize_endpoint)?;
    url.query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", client_id)
        .append_pair("redirect_uri", redirect_uri)
        .append_pair("state", state)
        .append_pair("code_challenge", challenge)
        .append_pair("code_challenge_method", "S256");
    Ok(url)
}

// ---------------------------------------------------------------------------
// Loopback callback listener
// ---------------------------------------------------------------------------

/// A loopback HTTP listener that accepts exactly one OAuth callback. Zoom's
/// public-client redirect is registered as `http://127.0.0.1/callback`; Zoom
/// ignores only the port when matching, so the listener may bind an ephemeral
/// port and use the real port in both the authorization and token requests.
pub struct LoopbackCallback {
    listener: TcpListener,
    port: u16,
}

impl LoopbackCallback {
    pub async fn bind() -> Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let port = listener.local_addr()?.port();
        Ok(Self { listener, port })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn redirect_uri(&self) -> String {
        format!("http://127.0.0.1:{}{}", self.port, CALLBACK_PATH)
    }

    /// Waits for the callback, validates the exact path, state, and parameter
    /// shape, responds to the browser, and returns the authorization code.
    ///
    /// Unrelated paths (for example a browser's `/favicon.ico`) are answered
    /// with 404 and do not count as the callback.
    pub async fn wait_for_code(self, expected_state: &str, timeout: Duration) -> Result<String> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return Err(ExporterError::CallbackTimeout);
            }
            let remaining = deadline - now;
            let (mut stream, _) =
                match tokio::time::timeout(remaining, self.listener.accept()).await {
                    Err(_) => return Err(ExporterError::CallbackTimeout),
                    Ok(Err(error)) => return Err(ExporterError::Io(error)),
                    Ok(Ok(pair)) => pair,
                };

            let request_line =
                match tokio::time::timeout(CALLBACK_READ_TIMEOUT, read_request_line(&mut stream))
                    .await
                {
                    // Browsers and port scanners often open speculative
                    // connections. A slow, empty, or malformed connection is
                    // not the OAuth callback, so answer best-effort and keep
                    // waiting until the overall deadline.
                    Err(_) => {
                        let _ = respond(&mut stream, 408, "The callback request timed out.").await;
                        continue;
                    }
                    Ok(Err(_)) => {
                        let _ =
                            respond(&mut stream, 400, "The callback request was malformed.").await;
                        continue;
                    }
                    Ok(Ok(line)) => line,
                };

            let mut parts = request_line.split_whitespace();
            let method = parts.next().unwrap_or_default();
            let target = parts.next().unwrap_or_default();
            if method != "GET" {
                respond(&mut stream, 405, "Only GET requests are accepted.").await;
                continue;
            }
            let (path, query) = target.split_once('?').unwrap_or((target, ""));
            if path != CALLBACK_PATH {
                respond(&mut stream, 404, "Waiting for the OAuth callback.").await;
                continue;
            }
            match parse_callback_query(query, expected_state) {
                Ok(code) => {
                    respond(
                        &mut stream,
                        200,
                        "Authorization complete. You can close this window.",
                    )
                    .await;
                    return Ok(code);
                }
                // A spoofed or malformed request must not end the login: the
                // real browser callback can still arrive before the deadline.
                Err(error) if is_ignorable_callback_error(&error) => {
                    respond(&mut stream, 400, &error.to_string()).await;
                    continue;
                }
                // A denial from Zoom carries a valid state, so it is final.
                Err(error) => {
                    respond(&mut stream, 400, &error.to_string()).await;
                    return Err(error);
                }
            }
        }
    }
}

fn is_ignorable_callback_error(error: &ExporterError) -> bool {
    matches!(
        error,
        ExporterError::StateMismatch
            | ExporterError::MissingCallbackParameter(_)
            | ExporterError::DuplicateCallbackParameter(_)
            | ExporterError::Callback(_)
    )
}

async fn read_request_line(stream: &mut tokio::net::TcpStream) -> Result<String> {
    let mut buffer = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
        }
        if buffer.len() > MAX_CALLBACK_REQUEST_BYTES {
            return Err(ExporterError::Callback(
                "callback request headers are too large".into(),
            ));
        }
    }
    if buffer.is_empty() {
        return Err(ExporterError::Callback("empty callback request".into()));
    }
    let text = String::from_utf8_lossy(&buffer);
    let line = text.lines().next().unwrap_or_default().to_owned();
    Ok(line)
}

/// Answers a callback connection on a best-effort basis. Browsers, favicon
/// probes, and port scanners routinely close before the reply is read, and a
/// broken pipe on an unrelated request must not abort the OAuth flow.
async fn respond(stream: &mut tokio::net::TcpStream, status: u16, message: &str) {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        _ => "Response",
    };
    let escaped = escape_html(message);
    let body = format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>Zoom Cloud Recording Exporter</title></head><body><p>{escaped}</p></body></html>"
    );
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.flush().await;
}

fn escape_html(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('\'', "&#39;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Constant-time comparison for the OAuth state value. Length is not secret;
/// content comparison does not short-circuit.
fn constant_time_eq(left: &str, right: &str) -> bool {
    let left = left.as_bytes();
    let right = right.as_bytes();
    if left.len() != right.len() {
        return false;
    }
    let mut difference = 0u8;
    for (left_byte, right_byte) in left.iter().zip(right) {
        difference |= left_byte ^ right_byte;
    }
    difference == 0
}

fn parse_callback_query(query: &str, expected_state: &str) -> Result<String> {
    let mut code: Option<String> = None;
    let mut state: Option<String> = None;
    let mut error: Option<String> = None;
    let mut error_description: Option<String> = None;

    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        match key.as_ref() {
            "code" => set_once(&mut code, value.into_owned(), "code")?,
            "state" => set_once(&mut state, value.into_owned(), "state")?,
            "error" => set_once(&mut error, value.into_owned(), "error")?,
            "error_description" => set_once(
                &mut error_description,
                value.into_owned(),
                "error_description",
            )?,
            _ => {}
        }
    }

    // The state proves this response belongs to the flow we started. Validate
    // it before trusting any parameter, including an error from Zoom.
    let state = state.ok_or(ExporterError::MissingCallbackParameter("state"))?;
    if !constant_time_eq(&state, expected_state) {
        return Err(ExporterError::StateMismatch);
    }
    if let Some(error) = error {
        let message = match error_description {
            Some(description) if !description.is_empty() => format!("{error}: {description}"),
            _ => error,
        };
        return Err(ExporterError::AuthorizationDenied(message));
    }
    code.ok_or(ExporterError::MissingCallbackParameter("code"))
}

fn set_once(slot: &mut Option<String>, value: String, name: &'static str) -> Result<()> {
    if slot.is_some() {
        return Err(ExporterError::DuplicateCallbackParameter(name));
    }
    *slot = Some(value);
    Ok(())
}

// ---------------------------------------------------------------------------
// Browser opener
// ---------------------------------------------------------------------------

/// Abstracts opening the system browser so headless tests never launch one.
pub trait BrowserOpener: Send + Sync {
    fn open(&self, url: &str) -> Result<()>;
}

/// Opens the authorization URL with the platform's default browser.
pub struct SystemBrowser;

impl BrowserOpener for SystemBrowser {
    fn open(&self, url: &str) -> Result<()> {
        webbrowser::open(url)
            .map(|_| ())
            .map_err(|error| ExporterError::Browser(error.to_string()))
    }
}

// ---------------------------------------------------------------------------
// Token bundle and storage
// ---------------------------------------------------------------------------

/// The complete non-partial OAuth state persisted as one keychain value. Tokens
/// are redacted from `Debug` output so a stray log line cannot leak them.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct TokenBundle {
    pub client_id: String,
    pub access_token: String,
    pub refresh_token: String,
    pub expires_at: DateTime<Utc>,
    pub scope: Option<String>,
    pub token_type: Option<String>,
    pub api_url: String,
}

impl fmt::Debug for TokenBundle {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TokenBundle")
            .field("client_id", &self.client_id)
            .field("access_token", &"<redacted>")
            .field("refresh_token", &"<redacted>")
            .field("expires_at", &self.expires_at)
            .field("scope", &self.scope)
            .field("token_type", &self.token_type)
            .field("api_url", &self.api_url)
            .finish()
    }
}

impl TokenBundle {
    /// Parses a token endpoint response into a bundle. A refresh token is
    /// required because the exporter rotates it; an absent refresh token is a
    /// protocol error rather than a silently non-renewable session.
    pub fn from_token_response(client_id: &str, response: TokenResponse) -> Result<Self> {
        let access_token = require_nonempty("access_token", response.access_token)?;
        let refresh_token = require_nonempty("refresh_token", response.refresh_token)?;
        let expires_in = require_expires_in(response.expires_in)?;
        let api_url = match response.api_url {
            Some(api_url) => validate_api_url(&api_url)?,
            None => DEFAULT_API_URL.to_owned(),
        };
        Ok(Self {
            client_id: client_id.to_owned(),
            access_token,
            refresh_token,
            expires_at: Utc::now() + ChronoDuration::seconds(expires_in),
            scope: response.scope,
            token_type: response.token_type,
            api_url,
        })
    }

    /// Builds the rotated bundle from a refresh response. The old refresh token
    /// is never reused after a successful refresh because Zoom rotates it.
    pub fn rotated(&self, response: TokenResponse) -> Result<Self> {
        let access_token = require_nonempty("access_token", response.access_token)?;
        let refresh_token = require_nonempty("refresh_token", response.refresh_token)?;
        let expires_in = require_expires_in(response.expires_in)?;
        let api_url = match response.api_url {
            Some(api_url) => validate_api_url(&api_url)?,
            None => self.api_url.clone(),
        };
        Ok(Self {
            client_id: self.client_id.clone(),
            access_token,
            refresh_token,
            expires_at: Utc::now() + ChronoDuration::seconds(expires_in),
            scope: response.scope.or_else(|| self.scope.clone()),
            token_type: response.token_type.or_else(|| self.token_type.clone()),
            api_url,
        })
    }

    pub fn validate(&self) -> Result<()> {
        if self.access_token.trim().is_empty() || self.refresh_token.trim().is_empty() {
            return Err(ExporterError::InvalidTokenResponse(
                "stored token bundle is missing an access or refresh token".into(),
            ));
        }
        validate_api_url(&self.api_url)?;
        Ok(())
    }
}

fn require_nonempty(field: &'static str, value: Option<String>) -> Result<String> {
    match value {
        Some(value) if !value.trim().is_empty() => Ok(value),
        _ => Err(ExporterError::InvalidTokenResponse(format!(
            "token response is missing {field}"
        ))),
    }
}

fn require_expires_in(value: Option<i64>) -> Result<i64> {
    match value {
        Some(seconds) if seconds > 0 => Ok(seconds),
        _ => Err(ExporterError::InvalidTokenResponse(
            "token response is missing a positive expires_in".into(),
        )),
    }
}

fn validate_api_url(api_url: &str) -> Result<String> {
    let parsed = Url::parse(api_url)?;
    if !crate::http::is_secure_or_loopback(&parsed) {
        return Err(ExporterError::InvalidTokenResponse(format!(
            "Zoom api_url must use HTTPS (HTTP is accepted only for loopback test servers): {api_url}"
        )));
    }
    Ok(parsed.as_str().trim_end_matches('/').to_owned())
}

/// A token response from Zoom's OAuth token endpoint. Optional fields are kept
/// optional so provider additions do not break parsing.
#[derive(Debug, Clone, Deserialize)]
pub struct TokenResponse {
    pub access_token: Option<String>,
    pub refresh_token: Option<String>,
    pub expires_in: Option<i64>,
    pub scope: Option<String>,
    pub token_type: Option<String>,
    pub api_url: Option<String>,
}

/// Storage abstraction for the token bundle. The production implementation is
/// the OS keychain adapter; tests use [`MemoryTokenStore`].
pub trait TokenStore: Send + Sync {
    fn load(&self) -> Result<Option<String>>;
    fn store(&self, value: &str) -> Result<()>;
    fn delete(&self) -> Result<()>;
}

/// In-memory token store for tests and headless mock runs. One `store` call is
/// one bundle write; tests assert that refresh rotation performs exactly one.
pub struct MemoryTokenStore {
    value: Mutex<Option<String>>,
    writes: AtomicUsize,
    fail_writes: AtomicBool,
}

impl Default for MemoryTokenStore {
    fn default() -> Self {
        Self::new()
    }
}

impl MemoryTokenStore {
    pub fn new() -> Self {
        Self {
            value: Mutex::new(None),
            writes: AtomicUsize::new(0),
            fail_writes: AtomicBool::new(false),
        }
    }

    pub fn with_value(value: impl Into<String>) -> Self {
        Self {
            value: Mutex::new(Some(value.into())),
            writes: AtomicUsize::new(0),
            fail_writes: AtomicBool::new(false),
        }
    }

    pub fn value(&self) -> Option<String> {
        self.value.lock().expect("token store poisoned").clone()
    }

    pub fn write_count(&self) -> usize {
        self.writes.load(Ordering::SeqCst)
    }

    pub fn set_fail_writes(&self, fail: bool) {
        self.fail_writes.store(fail, Ordering::SeqCst);
    }
}

impl TokenStore for MemoryTokenStore {
    fn load(&self) -> Result<Option<String>> {
        Ok(self
            .value
            .lock()
            .map_err(|_| ExporterError::Keychain("in-memory token store was poisoned".into()))?
            .clone())
    }

    fn store(&self, value: &str) -> Result<()> {
        if self.fail_writes.load(Ordering::SeqCst) {
            return Err(ExporterError::Keychain(
                "in-memory token store write failed".into(),
            ));
        }
        *self
            .value
            .lock()
            .map_err(|_| ExporterError::Keychain("in-memory token store was poisoned".into()))? =
            Some(value.to_owned());
        self.writes.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn delete(&self) -> Result<()> {
        *self
            .value
            .lock()
            .map_err(|_| ExporterError::Keychain("in-memory token store was poisoned".into()))? =
            None;
        Ok(())
    }
}

/// Persists the entire bundle as one JSON value. One store call is one atomic
/// keychain write from the caller's perspective.
pub fn save_bundle(store: &dyn TokenStore, bundle: &TokenBundle) -> Result<()> {
    let value = serde_json::to_string(bundle).map_err(|error| {
        ExporterError::Message(format!("unable to serialize token bundle: {error}"))
    })?;
    store.store(&value)
}

pub fn load_bundle(store: &dyn TokenStore) -> Result<TokenBundle> {
    let value = store
        .load()?
        .ok_or_else(|| ExporterError::ReauthRequired("no stored Zoom authorization".into()))?;
    let bundle: TokenBundle = serde_json::from_str(&value).map_err(|error| {
        ExporterError::ReauthRequired(format!("stored Zoom authorization is unreadable: {error}"))
    })?;
    bundle.validate()?;
    Ok(bundle)
}

// ---------------------------------------------------------------------------
// Token endpoint requests
// ---------------------------------------------------------------------------

async fn post_token(
    http: &reqwest::Client,
    token_endpoint: &str,
    fields: &[(&str, &str)],
    refresh: bool,
) -> Result<TokenResponse> {
    let body = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(fields.iter().map(|(name, value)| (*name, *value)))
        .finish();
    let response = http
        .post(token_endpoint)
        .header(
            reqwest::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded",
        )
        .header(reqwest::header::ACCEPT, "application/json")
        .body(body)
        .send()
        .await?;
    let status = response.status().as_u16();
    let text = read_body_limited(response).await?;
    if !(200..300).contains(&status) {
        return Err(token_error(status, &text, refresh));
    }
    serde_json::from_str(&text).map_err(|error| {
        ExporterError::InvalidTokenResponse(format!(
            "token endpoint returned invalid JSON: {error}"
        ))
    })
}

fn token_error(status: u16, body: &str, refresh: bool) -> ExporterError {
    let body = redact_token_body(body);
    if refresh && (status == 400 || status == 401) && is_invalid_grant(&body) {
        return ExporterError::ReauthRequired(format!(
            "Zoom rejected the refresh token (HTTP {status}): {body}"
        ));
    }
    ExporterError::TokenEndpoint { status, body }
}

/// Token error bodies are short, but a provider may echo token values. Parse
/// JSON when possible and blank the secret fields before truncating.
fn redact_token_body(body: &str) -> String {
    if let Ok(mut value) = serde_json::from_str::<serde_json::Value>(body.trim()) {
        if let Some(object) = value.as_object_mut() {
            for key in ["access_token", "refresh_token"] {
                if object.contains_key(key) {
                    object.insert(
                        key.to_owned(),
                        serde_json::Value::String("<redacted>".into()),
                    );
                }
            }
        }
        return truncate_for_error(&value.to_string());
    }
    truncate_for_error(body)
}

fn is_invalid_grant(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    lower.contains("invalid_grant") || lower.contains("invalid token")
}

fn truncate_for_error(body: &str) -> String {
    let trimmed = body.trim();
    if trimmed.chars().count() <= MAX_ERROR_BODY_CHARS {
        return trimmed.to_owned();
    }
    let mut truncated: String = trimmed.chars().take(MAX_ERROR_BODY_CHARS).collect();
    truncated.push('…');
    truncated
}

/// Exchanges an authorization code using the public-client PKCE flow. No
/// `Authorization` header and no client secret are sent.
pub async fn exchange_authorization_code(
    http: &reqwest::Client,
    token_endpoint: &str,
    client_id: &str,
    redirect_uri: &str,
    code: &str,
    code_verifier: &str,
) -> Result<TokenBundle> {
    let response = post_token(
        http,
        token_endpoint,
        &[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("client_id", client_id),
            ("redirect_uri", redirect_uri),
            ("code_verifier", code_verifier),
        ],
        false,
    )
    .await?;
    TokenBundle::from_token_response(client_id, response)
}

async fn request_refresh(
    http: &reqwest::Client,
    token_endpoint: &str,
    bundle: &TokenBundle,
) -> Result<TokenBundle> {
    let response = post_token(
        http,
        token_endpoint,
        &[
            ("grant_type", "refresh_token"),
            ("refresh_token", &bundle.refresh_token),
            ("client_id", &bundle.client_id),
        ],
        true,
    )
    .await?;
    bundle.rotated(response)
}

// ---------------------------------------------------------------------------
// Token manager
// ---------------------------------------------------------------------------

/// A non-secret view of the current authorization state, suitable for UI and
/// logs. It intentionally exposes no token values.
#[derive(Debug, Clone)]
pub struct TokenStatus {
    pub expires_at: DateTime<Utc>,
    pub scope: Option<String>,
    pub api_url: String,
}

/// A bearer token plus the generation it belongs to. The generation lets a 401
/// handler detect that another task already refreshed the token, avoiding a
/// second rotation of the same refresh token.
#[derive(Clone, PartialEq, Eq)]
pub struct AccessToken {
    pub value: String,
    pub generation: u64,
}

impl fmt::Debug for AccessToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AccessToken")
            .field("value", &"<redacted>")
            .field("generation", &self.generation)
            .finish()
    }
}

struct TokenState {
    bundle: TokenBundle,
    generation: u64,
}

impl TokenState {
    fn access_token(&self) -> AccessToken {
        AccessToken {
            value: self.bundle.access_token.clone(),
            generation: self.generation,
        }
    }
}

/// Owns the in-memory token bundle and serializes refresh operations. The
/// rotated bundle is written to the token store before the new access token is
/// returned; a keychain failure fails the operation closed.
pub struct TokenManager {
    store: Arc<dyn TokenStore>,
    http: reqwest::Client,
    token_endpoint: String,
    state: tokio::sync::Mutex<TokenState>,
}

impl TokenManager {
    /// Production constructor using the exporter's shared API client policy.
    pub fn with_default_client(
        store: Arc<dyn TokenStore>,
        token_endpoint: impl Into<String>,
    ) -> Result<Self> {
        Self::new(store, crate::http::build_api_client()?, token_endpoint)
    }

    pub fn new(
        store: Arc<dyn TokenStore>,
        http: reqwest::Client,
        token_endpoint: impl Into<String>,
    ) -> Result<Self> {
        let bundle = load_bundle(store.as_ref())?;
        Ok(Self {
            store,
            http,
            token_endpoint: token_endpoint.into(),
            state: tokio::sync::Mutex::new(TokenState {
                bundle,
                generation: 0,
            }),
        })
    }

    /// Returns a usable access token, refreshing proactively within the safety
    /// margin. Concurrent callers share one refresh because the state mutex is
    /// held across the refresh and persistence.
    pub async fn access_token(&self) -> Result<AccessToken> {
        let mut state = self.state.lock().await;
        if needs_refresh(&state.bundle) {
            self.refresh_locked(&mut state).await?;
        }
        Ok(state.access_token())
    }

    /// Handles a 401. If another task already refreshed since `observed` was
    /// issued, returns that token without refreshing again. Otherwise performs
    /// exactly one refresh.
    pub async fn refresh_after_unauthorized(&self, observed: &AccessToken) -> Result<AccessToken> {
        let mut state = self.state.lock().await;
        if state.generation != observed.generation {
            return Ok(state.access_token());
        }
        self.refresh_locked(&mut state).await?;
        Ok(state.access_token())
    }

    async fn refresh_locked(&self, state: &mut TokenState) -> Result<()> {
        let rotated = request_refresh(&self.http, &self.token_endpoint, &state.bundle).await?;
        save_bundle(self.store.as_ref(), &rotated)?;
        state.bundle = rotated;
        state.generation = state.generation.wrapping_add(1);
        Ok(())
    }

    pub async fn status(&self) -> TokenStatus {
        let state = self.state.lock().await;
        TokenStatus {
            expires_at: state.bundle.expires_at,
            scope: state.bundle.scope.clone(),
            api_url: state.bundle.api_url.clone(),
        }
    }

    pub async fn api_url(&self) -> String {
        self.state.lock().await.bundle.api_url.clone()
    }

    /// Runs `attempt` with the current access token. On an unauthorized result,
    /// refreshes once and runs `attempt` once more. A second unauthorized result
    /// becomes a reauthorization requirement instead of a loop.
    pub async fn run_with_retry<F, Fut, T>(&self, mut attempt: F) -> Result<T>
    where
        F: FnMut(AccessToken) -> Fut,
        Fut: std::future::Future<Output = Result<Attempt<T>>>,
    {
        let token = self.access_token().await?;
        match attempt(token.clone()).await? {
            Attempt::Success(value) => Ok(value),
            Attempt::Unauthorized => {
                let refreshed = self.refresh_after_unauthorized(&token).await?;
                match attempt(refreshed).await? {
                    Attempt::Success(value) => Ok(value),
                    Attempt::Unauthorized => Err(ExporterError::ReauthRequired(
                        "Zoom rejected the access token after one refresh; reauthorization is required"
                            .into(),
                    )),
                }
            }
        }
    }
}

fn needs_refresh(bundle: &TokenBundle) -> bool {
    bundle.expires_at <= Utc::now() + ChronoDuration::seconds(REFRESH_MARGIN_SECONDS)
}

/// The outcome of one API attempt used with [`TokenManager::run_with_retry`].
pub enum Attempt<T> {
    Success(T),
    Unauthorized,
}

// ---------------------------------------------------------------------------
// Identity lookup
// ---------------------------------------------------------------------------

/// Fetches the authenticated user's non-secret identity from `GET /users/me`.
/// The caller stores the result in the exporter database; tokens never go there.
pub async fn fetch_identity(
    http: &reqwest::Client,
    api_url: &str,
    access_token: &str,
) -> Result<ZoomIdentity> {
    let endpoint = crate::api::zoom_api_endpoint(api_url, "/users/me");
    let response = http
        .get(endpoint)
        .bearer_auth(access_token)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await?;
    let status = response.status().as_u16();
    let text = read_body_limited(response).await?;
    if !(200..300).contains(&status) {
        return Err(ExporterError::ApiEndpoint {
            status,
            body: truncate_for_error(&text),
            rate_limit: None,
        });
    }
    let value: serde_json::Value = serde_json::from_str(&text).map_err(|error| {
        ExporterError::InvalidTokenResponse(format!("Zoom user response is invalid JSON: {error}"))
    })?;
    ZoomIdentity::from_user_json(&value)
}

/// Reads a JSON response body with a hard size cap so a misbehaving provider
/// cannot grow memory without bound. The body never appears in error text.
async fn read_body_limited(mut response: reqwest::Response) -> Result<String> {
    if let Some(length) = response.content_length() {
        if length > MAX_RESPONSE_BYTES as u64 {
            return Err(ExporterError::Message(format!(
                "response body is too large ({length} bytes; limit {MAX_RESPONSE_BYTES})"
            )));
        }
    }
    let mut body: Vec<u8> = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if body.len() + chunk.len() > MAX_RESPONSE_BYTES {
            return Err(ExporterError::Message(format!(
                "response body exceeded the {MAX_RESPONSE_BYTES}-byte limit"
            )));
        }
        body.extend_from_slice(&chunk);
    }
    String::from_utf8(body)
        .map_err(|error| ExporterError::Message(format!("response body is not UTF-8: {error}")))
}

// ---------------------------------------------------------------------------
// Authorization flow orchestration
// ---------------------------------------------------------------------------

/// Token and authorization endpoints. Production uses the Zoom defaults; tests
/// point the token endpoint at a local mock server.
#[derive(Debug, Clone)]
pub struct OAuthEndpoints {
    pub authorize_url: String,
    pub token_url: String,
}

impl Default for OAuthEndpoints {
    fn default() -> Self {
        Self {
            authorize_url: ZOOM_AUTHORIZE_URL.to_owned(),
            token_url: ZOOM_TOKEN_URL.to_owned(),
        }
    }
}

/// Coordinates PKCE generation, the loopback listener, browser opening, and the
/// code exchange. It does not persist anything; [`Self::authorize_and_store`]
/// writes the bundle before returning.
pub struct OAuthFlow {
    client_id: String,
    endpoints: OAuthEndpoints,
    http: reqwest::Client,
    opener: Arc<dyn BrowserOpener>,
    timeout: Duration,
}

impl OAuthFlow {
    /// Production constructor using the exporter's shared API client policy.
    pub fn with_default_client(
        client_id: impl Into<String>,
        endpoints: OAuthEndpoints,
        opener: Arc<dyn BrowserOpener>,
    ) -> Result<Self> {
        Ok(Self::new(
            client_id,
            endpoints,
            crate::http::build_api_client()?,
            opener,
        ))
    }

    pub fn new(
        client_id: impl Into<String>,
        endpoints: OAuthEndpoints,
        http: reqwest::Client,
        opener: Arc<dyn BrowserOpener>,
    ) -> Self {
        Self {
            client_id: client_id.into(),
            endpoints,
            http,
            opener,
            timeout: CALLBACK_TIMEOUT,
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub async fn authorize(&self) -> Result<TokenBundle> {
        let pkce = generate_pkce()?;
        let state = generate_state()?;
        let callback = LoopbackCallback::bind().await?;
        let redirect_uri = callback.redirect_uri();
        let authorize_url = build_authorize_url(
            &self.endpoints.authorize_url,
            &self.client_id,
            &redirect_uri,
            &state,
            &pkce.challenge,
        )?;
        self.opener.open(authorize_url.as_str())?;
        let code = callback.wait_for_code(&state, self.timeout).await?;
        exchange_authorization_code(
            &self.http,
            &self.endpoints.token_url,
            &self.client_id,
            &redirect_uri,
            &code,
            &pkce.verifier,
        )
        .await
    }

    pub async fn authorize_and_store(&self, store: &dyn TokenStore) -> Result<TokenBundle> {
        let bundle = self.authorize().await?;
        save_bundle(store, &bundle)?;
        Ok(bundle)
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_server::{TestResponse, TestServer};
    use std::collections::HashMap;
    use std::sync::atomic::AtomicUsize;

    fn bundle(access: &str, refresh: &str, expires_at: DateTime<Utc>) -> TokenBundle {
        TokenBundle {
            client_id: "client-123".into(),
            access_token: access.into(),
            refresh_token: refresh.into(),
            expires_at,
            scope: Some("user:read:user".into()),
            token_type: Some("bearer".into()),
            api_url: DEFAULT_API_URL.into(),
        }
    }

    fn token_json(access: &str, refresh: &str, expires_in: i64) -> serde_json::Value {
        serde_json::json!({
            "access_token": access,
            "refresh_token": refresh,
            "expires_in": expires_in,
            "scope": "user:read:user",
            "token_type": "bearer"
        })
    }

    fn stored(bundle: &TokenBundle) -> Arc<MemoryTokenStore> {
        Arc::new(MemoryTokenStore::with_value(
            serde_json::to_string(bundle).expect("bundle serializes"),
        ))
    }

    #[test]
    fn pkce_matches_rfc7636_vector() {
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        assert_eq!(
            s256_challenge(verifier),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn pkce_verifier_has_expected_shape_and_is_random() {
        let first = generate_pkce().unwrap();
        let second = generate_pkce().unwrap();
        assert_eq!(first.verifier.len(), 43);
        assert_eq!(first.challenge.len(), 43);
        assert_ne!(first.verifier, second.verifier);
        assert_ne!(first.challenge, second.challenge);
        assert!(first
            .verifier
            .chars()
            .all(|character| character.is_ascii_alphanumeric()
                || character == '-'
                || character == '_'));
        assert_eq!(first.challenge, s256_challenge(&first.verifier));
    }

    #[test]
    fn callback_html_escapes_apostrophes() {
        assert_eq!(escape_html("it's <ok>"), "it&#39;s &lt;ok&gt;");
    }

    #[test]
    fn state_is_random_and_url_safe() {
        let first = generate_state().unwrap();
        let second = generate_state().unwrap();
        assert_eq!(first.len(), 43);
        assert_ne!(first, second);
        assert!(first
            .chars()
            .all(|character| character.is_ascii_alphanumeric()
                || character == '-'
                || character == '_'));
    }

    #[test]
    fn authorize_url_contains_pkce_and_no_secret() {
        let url = build_authorize_url(
            ZOOM_AUTHORIZE_URL,
            "client-123",
            "http://127.0.0.1:4321/callback",
            "state-1",
            "challenge-1",
        )
        .unwrap();
        let pairs: HashMap<String, String> = url.query_pairs().into_owned().collect();
        assert_eq!(pairs.get("response_type").map(String::as_str), Some("code"));
        assert_eq!(
            pairs.get("client_id").map(String::as_str),
            Some("client-123")
        );
        assert_eq!(
            pairs.get("redirect_uri").map(String::as_str),
            Some("http://127.0.0.1:4321/callback")
        );
        assert_eq!(pairs.get("state").map(String::as_str), Some("state-1"));
        assert_eq!(
            pairs.get("code_challenge").map(String::as_str),
            Some("challenge-1")
        );
        assert_eq!(
            pairs.get("code_challenge_method").map(String::as_str),
            Some("S256")
        );
        assert!(!pairs.contains_key("client_secret"));
        assert_eq!(url.scheme(), "https");
    }

    async fn send_callback(port: u16, target: &str) {
        let url = format!("http://127.0.0.1:{port}{target}");
        let _ = reqwest::Client::new().get(url).send().await;
    }

    #[tokio::test]
    async fn callback_accepts_matching_state_and_code() {
        let callback = LoopbackCallback::bind().await.unwrap();
        let port = callback.port();
        let wait = tokio::spawn(async move {
            callback
                .wait_for_code("state-1", Duration::from_secs(5))
                .await
        });
        send_callback(port, "/callback?code=code-1&state=state-1").await;
        let code = wait.await.unwrap().unwrap();
        assert_eq!(code, "code-1");
    }

    #[tokio::test]
    async fn callback_ignores_an_empty_connection_then_accepts_the_code() {
        let callback = LoopbackCallback::bind().await.unwrap();
        let port = callback.port();
        let wait = tokio::spawn(async move {
            callback
                .wait_for_code("state-1", Duration::from_secs(5))
                .await
        });
        // A speculative connection that sends no bytes and closes must not
        // abort the login.
        let empty = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        drop(empty);
        send_callback(port, "/callback?code=code-1&state=state-1").await;
        let code = wait.await.unwrap().unwrap();
        assert_eq!(code, "code-1");
    }

    #[tokio::test]
    async fn callback_ignores_a_spoofed_state_and_accepts_the_real_callback() {
        let callback = LoopbackCallback::bind().await.unwrap();
        let port = callback.port();
        let wait = tokio::spawn(async move {
            callback
                .wait_for_code("expected", Duration::from_secs(5))
                .await
        });
        send_callback(port, "/callback?code=code-1&state=wrong").await;
        send_callback(port, "/callback?code=code-1&state=expected").await;
        assert_eq!(wait.await.unwrap().unwrap(), "code-1");
    }

    #[tokio::test]
    async fn callback_ignores_duplicate_parameters_and_keeps_waiting() {
        let callback = LoopbackCallback::bind().await.unwrap();
        let port = callback.port();
        let wait = tokio::spawn(async move {
            callback
                .wait_for_code("state-1", Duration::from_secs(5))
                .await
        });
        send_callback(port, "/callback?code=one&code=two&state=state-1").await;
        send_callback(port, "/callback?code=code-1&state=state-1").await;
        assert_eq!(wait.await.unwrap().unwrap(), "code-1");
    }

    #[tokio::test]
    async fn callback_ignores_an_error_with_a_mismatched_state() {
        let callback = LoopbackCallback::bind().await.unwrap();
        let port = callback.port();
        let wait = tokio::spawn(async move {
            callback
                .wait_for_code("state-1", Duration::from_secs(5))
                .await
        });
        // A denial from a different flow (or a spoof) must not end this login.
        send_callback(port, "/callback?error=access_denied&state=other").await;
        send_callback(port, "/callback?code=code-1&state=state-1").await;
        assert_eq!(wait.await.unwrap().unwrap(), "code-1");
    }

    #[tokio::test]
    async fn callback_ignores_missing_code_and_keeps_waiting() {
        let callback = LoopbackCallback::bind().await.unwrap();
        let port = callback.port();
        let wait = tokio::spawn(async move {
            callback
                .wait_for_code("state-1", Duration::from_secs(5))
                .await
        });
        send_callback(port, "/callback?state=state-1").await;
        send_callback(port, "/callback?code=code-1&state=state-1").await;
        assert_eq!(wait.await.unwrap().unwrap(), "code-1");
    }

    #[tokio::test]
    async fn callback_rejects_authorization_error() {
        let callback = LoopbackCallback::bind().await.unwrap();
        let port = callback.port();
        let wait = tokio::spawn(async move {
            callback
                .wait_for_code("state-1", Duration::from_secs(5))
                .await
        });
        send_callback(
            port,
            "/callback?error=access_denied&error_description=User%20denied&state=state-1",
        )
        .await;
        let error = wait.await.unwrap().unwrap_err();
        match error {
            ExporterError::AuthorizationDenied(message) => {
                assert!(message.contains("access_denied"));
                assert!(message.contains("User denied"));
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[tokio::test]
    async fn callback_ignores_unrelated_paths() {
        let callback = LoopbackCallback::bind().await.unwrap();
        let port = callback.port();
        let wait = tokio::spawn(async move {
            callback
                .wait_for_code("state-1", Duration::from_secs(5))
                .await
        });
        send_callback(port, "/favicon.ico").await;
        send_callback(port, "/callback?code=code-1&state=state-1").await;
        assert_eq!(wait.await.unwrap().unwrap(), "code-1");
    }

    #[tokio::test]
    async fn callback_times_out_without_a_request() {
        let callback = LoopbackCallback::bind().await.unwrap();
        let error = callback
            .wait_for_code("state-1", Duration::from_millis(100))
            .await
            .unwrap_err();
        assert!(matches!(error, ExporterError::CallbackTimeout));
    }

    #[tokio::test]
    async fn exchange_sends_public_client_form_without_secret_or_auth_header() {
        let server = TestServer::start(vec![TestResponse::json(
            200,
            &token_json("access-1", "refresh-1", 3600),
        )])
        .await;
        let http = reqwest::Client::new();
        let bundle = exchange_authorization_code(
            &http,
            &format!("{}/oauth/token", server.base_url()),
            "client-123",
            "http://127.0.0.1:4444/callback",
            "auth-code",
            "verifier-43chars-abcdefghijklmnopqrstuvwxyz01",
        )
        .await
        .unwrap();
        assert_eq!(bundle.access_token, "access-1");
        assert_eq!(bundle.refresh_token, "refresh-1");
        assert_eq!(bundle.client_id, "client-123");
        assert_eq!(bundle.api_url, DEFAULT_API_URL);
        assert!(bundle.expires_at > Utc::now());

        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        let request = &requests[0];
        assert_eq!(request.method, "POST");
        assert!(request.header("authorization").is_none());
        assert!(request
            .header("content-type")
            .unwrap_or_default()
            .starts_with("application/x-www-form-urlencoded"));
        assert_eq!(
            request.form_value("grant_type").as_deref(),
            Some("authorization_code")
        );
        assert_eq!(request.form_value("code").as_deref(), Some("auth-code"));
        assert_eq!(
            request.form_value("client_id").as_deref(),
            Some("client-123")
        );
        assert_eq!(
            request.form_value("redirect_uri").as_deref(),
            Some("http://127.0.0.1:4444/callback")
        );
        assert_eq!(
            request.form_value("code_verifier").as_deref(),
            Some("verifier-43chars-abcdefghijklmnopqrstuvwxyz01")
        );
        assert!(request.form_value("client_secret").is_none());
        server.shutdown().await;
    }

    #[tokio::test]
    async fn exchange_rejects_malformed_token_response() {
        let server = TestServer::start(vec![TestResponse::json(
            200,
            &serde_json::json!({"access_token": "access-1"}),
        )])
        .await;
        let error = exchange_authorization_code(
            &reqwest::Client::new(),
            &format!("{}/oauth/token", server.base_url()),
            "client-123",
            "http://127.0.0.1:4444/callback",
            "code",
            "verifier",
        )
        .await
        .unwrap_err();
        assert!(matches!(error, ExporterError::InvalidTokenResponse(_)));
        server.shutdown().await;
    }

    #[tokio::test]
    async fn exchange_rejects_non_https_api_url() {
        let mut response = token_json("access-1", "refresh-1", 3600);
        response["api_url"] = serde_json::json!("http://api.zoom.us");
        let server = TestServer::start(vec![TestResponse::json(200, &response)]).await;
        let error = exchange_authorization_code(
            &reqwest::Client::new(),
            &format!("{}/oauth/token", server.base_url()),
            "client-123",
            "http://127.0.0.1:4444/callback",
            "code",
            "verifier",
        )
        .await
        .unwrap_err();
        assert!(matches!(error, ExporterError::InvalidTokenResponse(_)));
        server.shutdown().await;
    }

    #[tokio::test]
    async fn refresh_rotates_and_persists_one_bundle() {
        let original = bundle(
            "access-1",
            "refresh-1",
            Utc::now() - ChronoDuration::hours(1),
        );
        let store = stored(&original);
        let server = TestServer::start(vec![TestResponse::json(
            200,
            &token_json("access-2", "refresh-2", 3600),
        )])
        .await;
        let manager = TokenManager::new(
            store.clone(),
            reqwest::Client::new(),
            format!("{}/oauth/token", server.base_url()),
        )
        .unwrap();

        let token = manager.access_token().await.unwrap();
        assert_eq!(token.value, "access-2");
        assert_eq!(token.generation, 1);
        assert_eq!(store.write_count(), 1);

        let persisted: TokenBundle = serde_json::from_str(&store.value().unwrap()).unwrap();
        assert_eq!(persisted.access_token, "access-2");
        assert_eq!(persisted.refresh_token, "refresh-2");
        assert_eq!(persisted.client_id, "client-123");
        assert_eq!(persisted.api_url, DEFAULT_API_URL);
        assert!(persisted.expires_at > Utc::now());

        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        let request = &requests[0];
        assert_eq!(request.method, "POST");
        assert!(request.header("authorization").is_none());
        assert_eq!(
            request.form_value("grant_type").as_deref(),
            Some("refresh_token")
        );
        assert_eq!(
            request.form_value("refresh_token").as_deref(),
            Some("refresh-1")
        );
        assert_eq!(
            request.form_value("client_id").as_deref(),
            Some("client-123")
        );
        assert!(request.form_value("client_secret").is_none());
        server.shutdown().await;
    }

    #[tokio::test]
    async fn refresh_fails_closed_when_keychain_write_fails() {
        let original = bundle(
            "access-1",
            "refresh-1",
            Utc::now() - ChronoDuration::hours(1),
        );
        let original_json = serde_json::to_string(&original).unwrap();
        let store = Arc::new(MemoryTokenStore::with_value(original_json.clone()));
        store.set_fail_writes(true);
        let server = TestServer::start(vec![
            TestResponse::json(200, &token_json("access-2", "refresh-2", 3600)),
            TestResponse::json(200, &token_json("access-3", "refresh-3", 3600)),
        ])
        .await;
        let manager = TokenManager::new(
            store.clone(),
            reqwest::Client::new(),
            format!("{}/oauth/token", server.base_url()),
        )
        .unwrap();

        let error = manager.access_token().await.unwrap_err();
        assert!(matches!(error, ExporterError::Keychain(_)));
        assert_eq!(store.write_count(), 0);
        assert_eq!(store.value().unwrap(), original_json);

        store.set_fail_writes(false);
        let token = manager.access_token().await.unwrap();
        assert_eq!(token.value, "access-3");
        assert_eq!(store.write_count(), 1);
        server.shutdown().await;
    }

    #[tokio::test]
    async fn refresh_invalid_grant_requires_reauthorization() {
        let original = bundle(
            "access-1",
            "refresh-1",
            Utc::now() - ChronoDuration::hours(1),
        );
        let store = stored(&original);
        let server = TestServer::start(vec![TestResponse::new(
            400,
            r#"{"reason":"Invalid Token!"}"#,
        )])
        .await;
        let manager = TokenManager::new(
            store.clone(),
            reqwest::Client::new(),
            format!("{}/oauth/token", server.base_url()),
        )
        .unwrap();
        let error = manager.access_token().await.unwrap_err();
        assert!(matches!(error, ExporterError::ReauthRequired(_)));
        assert_eq!(store.write_count(), 0);
        assert_eq!(
            serde_json::from_str::<TokenBundle>(&store.value().unwrap()).unwrap(),
            original
        );
        server.shutdown().await;
    }

    #[tokio::test]
    async fn concurrent_refresh_is_single_flight() {
        let original = bundle(
            "access-1",
            "refresh-1",
            Utc::now() - ChronoDuration::hours(1),
        );
        let store = stored(&original);
        let server = TestServer::start(vec![TestResponse::json(
            200,
            &token_json("access-2", "refresh-2", 3600),
        )])
        .await;
        let manager = Arc::new(
            TokenManager::new(
                store.clone(),
                reqwest::Client::new(),
                format!("{}/oauth/token", server.base_url()),
            )
            .unwrap(),
        );
        let (first, second) = tokio::join!(manager.access_token(), manager.access_token());
        assert_eq!(first.unwrap().value, "access-2");
        assert_eq!(second.unwrap().value, "access-2");
        assert_eq!(server.requests().len(), 1);
        assert_eq!(store.write_count(), 1);
        server.shutdown().await;
    }

    #[tokio::test]
    async fn stale_generation_does_not_double_refresh() {
        let original = bundle(
            "access-1",
            "refresh-1",
            Utc::now() + ChronoDuration::hours(1),
        );
        let store = stored(&original);
        let server = TestServer::start(vec![TestResponse::json(
            200,
            &token_json("access-2", "refresh-2", 3600),
        )])
        .await;
        let manager = TokenManager::new(
            store.clone(),
            reqwest::Client::new(),
            format!("{}/oauth/token", server.base_url()),
        )
        .unwrap();
        let observed = manager.access_token().await.unwrap();
        assert_eq!(observed.generation, 0);
        let refreshed = manager.refresh_after_unauthorized(&observed).await.unwrap();
        assert_eq!(refreshed.value, "access-2");
        let again = manager.refresh_after_unauthorized(&observed).await.unwrap();
        assert_eq!(again.value, "access-2");
        assert_eq!(server.requests().len(), 1);
        assert_eq!(store.write_count(), 1);
        server.shutdown().await;
    }

    #[tokio::test]
    async fn run_with_retry_refreshes_once_after_unauthorized() {
        let original = bundle(
            "access-1",
            "refresh-1",
            Utc::now() + ChronoDuration::hours(1),
        );
        let store = stored(&original);
        let server = TestServer::start(vec![TestResponse::json(
            200,
            &token_json("access-2", "refresh-2", 3600),
        )])
        .await;
        let manager = TokenManager::new(
            store.clone(),
            reqwest::Client::new(),
            format!("{}/oauth/token", server.base_url()),
        )
        .unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let result = manager
            .run_with_retry(|token| {
                let calls = calls.clone();
                async move {
                    let call = calls.fetch_add(1, Ordering::SeqCst);
                    assert!(!token.value.is_empty());
                    if call == 0 {
                        Ok(Attempt::Unauthorized)
                    } else {
                        Ok(Attempt::Success("ok"))
                    }
                }
            })
            .await
            .unwrap();
        assert_eq!(result, "ok");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(server.requests().len(), 1);
        assert_eq!(store.write_count(), 1);
        server.shutdown().await;
    }

    #[tokio::test]
    async fn run_with_retry_gives_up_after_second_unauthorized() {
        let original = bundle(
            "access-1",
            "refresh-1",
            Utc::now() + ChronoDuration::hours(1),
        );
        let store = stored(&original);
        let server = TestServer::start(vec![TestResponse::json(
            200,
            &token_json("access-2", "refresh-2", 3600),
        )])
        .await;
        let manager = TokenManager::new(
            store.clone(),
            reqwest::Client::new(),
            format!("{}/oauth/token", server.base_url()),
        )
        .unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let error = manager
            .run_with_retry(|_token| {
                let calls = calls.clone();
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Ok::<_, ExporterError>(Attempt::<()>::Unauthorized)
                }
            })
            .await
            .unwrap_err();
        assert!(matches!(error, ExporterError::ReauthRequired(_)));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(server.requests().len(), 1);
        server.shutdown().await;
    }

    #[test]
    fn token_debug_output_redacts_secrets() {
        let bundle = bundle(
            "access-secret-value",
            "refresh-secret-value",
            Utc::now() + ChronoDuration::hours(1),
        );
        let debug = format!("{bundle:?}");
        assert!(!debug.contains("access-secret-value"));
        assert!(!debug.contains("refresh-secret-value"));
        assert!(debug.contains("client-123"));
        assert!(debug.contains("<redacted>"));
    }

    #[test]
    fn pkce_debug_output_redacts_the_verifier() {
        let pkce = generate_pkce().expect("pkce");
        let debug = format!("{pkce:?}");
        assert!(!debug.contains(&pkce.verifier));
        assert!(debug.contains(&pkce.challenge));
        assert!(debug.contains("<redacted>"));
    }

    #[test]
    fn token_error_body_redacts_echoed_token_values() {
        let error = token_error(
            401,
            r#"{"access_token":"secret-access","refresh_token":"secret-refresh","error":"invalid_client"}"#,
            false,
        );
        let text = error.to_string();
        assert!(!text.contains("secret-access"));
        assert!(!text.contains("secret-refresh"));
        assert!(text.contains("invalid_client"));
        assert!(text.contains("<redacted>"));
    }

    #[test]
    fn token_bundle_json_has_no_client_secret() {
        let bundle = bundle("access-1", "refresh-1", Utc::now());
        let json = serde_json::to_string(&bundle).unwrap();
        assert!(json.contains("access-1"));
        assert!(json.contains("refresh-1"));
        assert!(json.contains("client-123"));
        assert!(!json.contains("client_secret"));
    }

    #[tokio::test]
    async fn identity_fetch_uses_bearer_and_parses_non_secret_fields() {
        let server = TestServer::start(vec![TestResponse::json(
            200,
            &serde_json::json!({
                "id": "zoom-user-1",
                "account_id": "account-1",
                "display_name": "Ada Lovelace",
                "email": "ada@example.com"
            }),
        )])
        .await;
        let identity = fetch_identity(
            &reqwest::Client::new(),
            &server.base_url(),
            "access-token-1",
        )
        .await
        .unwrap();
        assert_eq!(identity.zoom_user_id, "zoom-user-1");
        assert_eq!(identity.account_id, "account-1");
        assert_eq!(identity.display_name.as_deref(), Some("Ada Lovelace"));
        assert_eq!(identity.email.as_deref(), Some("ada@example.com"));
        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "GET");
        assert_eq!(requests[0].target, "/v2/users/me");
        assert_eq!(
            requests[0].header("authorization"),
            Some("Bearer access-token-1")
        );
        server.shutdown().await;
    }

    #[tokio::test]
    async fn identity_fetch_with_v2_api_url_is_not_doubled() {
        let server = TestServer::start(vec![TestResponse::json(
            200,
            &serde_json::json!({
                "id": "zoom-user-1",
                "account_id": "account-1"
            }),
        )])
        .await;
        let api_url = format!("{}/v2", server.base_url());
        let identity = fetch_identity(&reqwest::Client::new(), &api_url, "access-token-1")
            .await
            .unwrap();
        assert_eq!(identity.zoom_user_id, "zoom-user-1");
        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].target, "/v2/users/me");
        assert!(!requests[0].target.contains("/v2/v2"));
        server.shutdown().await;
    }

    #[test]
    fn api_url_accepts_https_and_loopback_ipv6_but_rejects_plain_http() {
        assert_eq!(
            validate_api_url("https://api.zoom.us/").unwrap(),
            "https://api.zoom.us"
        );
        assert_eq!(
            validate_api_url("http://[::1]:8080").unwrap(),
            "http://[::1]:8080"
        );
        assert_eq!(
            validate_api_url("http://127.0.0.1:9").unwrap(),
            "http://127.0.0.1:9"
        );
        assert!(validate_api_url("http://api.zoom.us").is_err());
    }

    #[tokio::test]
    async fn oversized_token_response_is_rejected_before_parsing() {
        let huge = format!("{{\"padding\":\"{}\"}}", "x".repeat(MAX_RESPONSE_BYTES + 1));
        let server = TestServer::start(vec![TestResponse::new(200, huge)]).await;
        let error = post_token(
            &reqwest::Client::new(),
            &server.base_url(),
            &[("grant_type", "authorization_code")],
            false,
        )
        .await
        .unwrap_err();
        assert!(
            error.to_string().contains("too large")
                || error.to_string().contains(&MAX_RESPONSE_BYTES.to_string()),
            "unexpected error: {error}"
        );
        server.shutdown().await;
    }

    #[tokio::test]
    async fn oversized_identity_response_is_rejected() {
        let huge = format!("{{\"padding\":\"{}\"}}", "x".repeat(MAX_RESPONSE_BYTES + 1));
        let server = TestServer::start(vec![TestResponse::new(200, huge)]).await;
        let error = fetch_identity(&reqwest::Client::new(), &server.base_url(), "token")
            .await
            .unwrap_err();
        assert!(error.to_string().contains(&MAX_RESPONSE_BYTES.to_string()));
        server.shutdown().await;
    }

    struct MockBrowser {
        http: reqwest::Client,
        opened: Arc<Mutex<Vec<String>>>,
    }

    impl BrowserOpener for MockBrowser {
        fn open(&self, url: &str) -> Result<()> {
            self.opened.lock().unwrap().push(url.to_owned());
            let parsed = Url::parse(url)?;
            let mut state = None;
            let mut redirect = None;
            for (key, value) in parsed.query_pairs() {
                match key.as_ref() {
                    "state" => state = Some(value.into_owned()),
                    "redirect_uri" => redirect = Some(value.into_owned()),
                    _ => {}
                }
            }
            let state = state.ok_or_else(|| ExporterError::Browser("missing state".into()))?;
            let redirect =
                redirect.ok_or_else(|| ExporterError::Browser("missing redirect".into()))?;
            let http = self.http.clone();
            tokio::spawn(async move {
                let callback_url = format!("{redirect}?code=test-code&state={state}");
                let _ = http.get(callback_url).send().await;
            });
            Ok(())
        }
    }

    struct FailingBrowser;

    impl BrowserOpener for FailingBrowser {
        fn open(&self, _url: &str) -> Result<()> {
            Err(ExporterError::Browser("no browser available".into()))
        }
    }

    #[test]
    fn production_oauth_flow_uses_the_shared_client_policy() {
        let opener = Arc::new(MockBrowser {
            http: reqwest::Client::new(),
            opened: Arc::new(Mutex::new(Vec::new())),
        });
        let flow = OAuthFlow::with_default_client("client-123", OAuthEndpoints::default(), opener)
            .unwrap();
        assert_eq!(flow.client_id, "client-123");
        assert_eq!(flow.endpoints.token_url, ZOOM_TOKEN_URL);
    }

    #[tokio::test]
    async fn authorize_flow_opens_browser_and_exchanges_code() {
        let server = TestServer::start(vec![TestResponse::json(
            200,
            &token_json("access-flow", "refresh-flow", 3600),
        )])
        .await;
        let http = reqwest::Client::new();
        let opened = Arc::new(Mutex::new(Vec::new()));
        let flow = OAuthFlow::new(
            "client-123",
            OAuthEndpoints {
                authorize_url: ZOOM_AUTHORIZE_URL.to_owned(),
                token_url: format!("{}/oauth/token", server.base_url()),
            },
            http.clone(),
            Arc::new(MockBrowser {
                http: http.clone(),
                opened: opened.clone(),
            }),
        );
        let store = MemoryTokenStore::new();
        let bundle = flow.authorize_and_store(&store).await.unwrap();
        assert_eq!(bundle.access_token, "access-flow");
        assert_eq!(bundle.refresh_token, "refresh-flow");
        assert_eq!(store.write_count(), 1);

        let opened_urls = opened.lock().unwrap().clone();
        assert_eq!(opened_urls.len(), 1);
        let parsed = Url::parse(&opened_urls[0]).unwrap();
        let pairs: HashMap<String, String> = parsed.query_pairs().into_owned().collect();
        assert_eq!(pairs.get("response_type").map(String::as_str), Some("code"));
        assert_eq!(
            pairs.get("client_id").map(String::as_str),
            Some("client-123")
        );
        assert_eq!(
            pairs.get("code_challenge_method").map(String::as_str),
            Some("S256")
        );
        assert_eq!(pairs.get("code_challenge").map(String::len), Some(43));
        assert!(!pairs.contains_key("client_secret"));

        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].form_value("code").as_deref(), Some("test-code"));
        assert_eq!(
            requests[0]
                .form_value("code_verifier")
                .map(|value| value.len()),
            Some(43)
        );
        assert!(requests[0].header("authorization").is_none());
        server.shutdown().await;
    }

    #[tokio::test]
    async fn browser_open_failure_is_reported() {
        let server = TestServer::start(Vec::new()).await;
        let flow = OAuthFlow::new(
            "client-123",
            OAuthEndpoints {
                authorize_url: ZOOM_AUTHORIZE_URL.to_owned(),
                token_url: format!("{}/oauth/token", server.base_url()),
            },
            reqwest::Client::new(),
            Arc::new(FailingBrowser),
        );
        let error = flow.authorize().await.unwrap_err();
        assert!(matches!(error, ExporterError::Browser(_)));
        server.shutdown().await;
    }
}
