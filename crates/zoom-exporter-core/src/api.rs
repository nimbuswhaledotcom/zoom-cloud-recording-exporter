//! Zoom REST API client for authenticated-user recording enumeration.
//!
//! The client deliberately keeps Zoom's JSON shapes at this boundary: callers
//! receive exporter-owned models, and malformed provider responses become
//! explicit errors instead of partially populated records.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use reqwest::header::{HeaderMap, ACCEPT, ACCEPT_ENCODING};
use reqwest::{Client, Response};
use serde_json::Value;
use tokio::sync::Mutex as AsyncMutex;

use crate::error::{ExporterError, Result};
use crate::identity::ZoomIdentity;
use crate::model::{
    DateRange, MeetingListEntry, MeetingRecordings, MeetingSummary, RecordingFileInfo,
    UserRecordingsPage,
};
use crate::oauth::{Attempt, TokenManager};
use crate::rate_limit::{RateLimitSnapshot, RetryPolicy};

/// Zoom's maximum page size for the user-recordings endpoint.
pub const USER_RECORDINGS_PAGE_SIZE: u32 = 300;

/// API responses are metadata, not recording bytes. This cap prevents a broken
/// provider response from growing without bound in memory.
const MAX_API_BODY_BYTES: usize = 8 * 1024 * 1024;
const MAX_ERROR_BODY_CHARS: usize = 512;

struct RawResponse {
    status: u16,
    headers: HeaderMap,
    body: Vec<u8>,
}

/// Authenticated-user Zoom API client. All requests are serialized through one
/// async gate; enumeration is not parallelized by page.
pub struct ZoomApi {
    tokens: Arc<TokenManager>,
    http: Client,
    retry: RetryPolicy,
    gate: AsyncMutex<()>,
    last_rate_limit: Mutex<Option<RateLimitSnapshot>>,
}

impl ZoomApi {
    /// Production constructor using the exporter's shared API client policy.
    pub fn with_default_client(tokens: Arc<TokenManager>, retry: RetryPolicy) -> Result<Self> {
        Ok(Self::new(tokens, crate::http::build_api_client()?, retry))
    }

    pub fn new(tokens: Arc<TokenManager>, http: Client, retry: RetryPolicy) -> Self {
        Self {
            tokens,
            http,
            retry,
            gate: AsyncMutex::new(()),
            last_rate_limit: Mutex::new(None),
        }
    }

    /// Seeds the in-memory rate-limit view from persisted state so a restart
    /// respects a reset observed by a previous run.
    pub fn seed_rate_limit(&self, snapshot: RateLimitSnapshot) {
        if let Ok(mut guard) = self.last_rate_limit.lock() {
            *guard = Some(snapshot);
        }
    }

    /// The most recent rate-limit headers observed by this client. Callers
    /// persist this in exporter state after every request.
    pub fn last_rate_limit(&self) -> Option<RateLimitSnapshot> {
        self.last_rate_limit
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
    }

    fn remember_rate_limit(&self, snapshot: RateLimitSnapshot) {
        if let Ok(mut guard) = self.last_rate_limit.lock() {
            *guard = Some(snapshot);
        }
    }

    async fn proactive_wait(&self) -> Result<()> {
        let snapshot = match self.last_rate_limit() {
            Some(snapshot) => snapshot,
            None => return Ok(()),
        };
        let now = Utc::now();
        // A persisted daily quota that is exhausted until a far-away reset
        // pauses the run before it spends another request on a known 429.
        if snapshot.is_daily() && snapshot.remaining == Some(0) {
            if let Some(until) = snapshot.reset_at.filter(|value| *value > now) {
                if until > now + chrono_duration(self.retry.max_inline_wait) {
                    return Err(ExporterError::RateLimitedUntil {
                        until,
                        snapshot: Box::new(snapshot),
                    });
                }
            }
        }
        if let Some(until) = snapshot.proactive_wait(now, self.retry.max_inline_wait) {
            sleep_until(until).await;
        }
        Ok(())
    }

    async fn execute(&self, path_and_query: &str) -> Result<RawResponse> {
        let mut last_transport_error: Option<ExporterError> = None;

        for attempt in 1..=self.retry.max_attempts.max(1) {
            self.proactive_wait().await?;
            let gate = self.gate.lock().await;
            let http = self.http.clone();
            let tokens = self.tokens.clone();
            let path_and_query = path_and_query.to_owned();
            let result = self
                .tokens
                .run_with_retry(|token| {
                    let http = http.clone();
                    let tokens = tokens.clone();
                    let path_and_query = path_and_query.clone();
                    async move {
                        // Read the API base URL for every attempt: a 401
                        // refresh may rotate `api_url`, and the retry must use
                        // the new value rather than the pre-refresh one.
                        let base_url = tokens.api_url().await;
                        let request_url = zoom_api_endpoint(&base_url, &path_and_query);
                        let response = http
                            .get(&request_url)
                            .bearer_auth(&token.value)
                            .header(ACCEPT, "application/json")
                            .header(ACCEPT_ENCODING, "identity")
                            .send()
                            .await?;
                        let status = response.status().as_u16();
                        if status == 401 {
                            return Ok(Attempt::Unauthorized);
                        }
                        let headers = response.headers().clone();
                        let body = read_bounded_body(response).await?;
                        Ok(Attempt::Success(RawResponse {
                            status,
                            headers,
                            body,
                        }))
                    }
                })
                .await;
            drop(gate);

            match result {
                Ok(response) => {
                    let snapshot = RateLimitSnapshot::from_headers(&response.headers);
                    self.remember_rate_limit(snapshot.clone());
                    match response.status {
                        200..=299 => return Ok(response),
                        401 => {
                            return Err(ExporterError::ReauthRequired(
                                "Zoom rejected the access token after one refresh; reauthorization is required"
                                    .into(),
                            ))
                        }
                        429 => {
                            let now = Utc::now();
                            if let Some(until) = snapshot.wait_until(now) {
                                if until > now + chrono_duration(self.retry.max_inline_wait)
                                    || attempt >= self.retry.max_attempts.max(1)
                                {
                                    return Err(ExporterError::RateLimitedUntil {
                                        until,
                                        snapshot: Box::new(snapshot),
                                    });
                                }
                                sleep_until(until).await;
                                continue;
                            }
                            if attempt < self.retry.max_attempts {
                                tokio::time::sleep(self.retry.delay_for_attempt(attempt)).await;
                                continue;
                            }
                            let until = Utc::now() + chrono_duration(self.retry.delay_for_attempt(attempt));
                            return Err(ExporterError::RateLimitedUntil {
                                until,
                                snapshot: Box::new(snapshot),
                            });
                        }
                        500..=599 => {
                            if attempt < self.retry.max_attempts {
                                tokio::time::sleep(self.retry.delay_for_attempt(attempt)).await;
                                continue;
                            }
                            return Err(status_error(response.status, &response.body, snapshot));
                        }
                        _ => return Err(status_error(response.status, &response.body, snapshot)),
                    }
                }
                Err(error @ ExporterError::Http(_)) => {
                    last_transport_error = Some(error);
                    if attempt < self.retry.max_attempts {
                        tokio::time::sleep(self.retry.delay_for_attempt(attempt)).await;
                        continue;
                    }
                    return Err(last_transport_error
                        .take()
                        .expect("transport error was stored"));
                }
                Err(error) => return Err(error),
            }
        }

        Err(last_transport_error
            .unwrap_or_else(|| ExporterError::Message("Zoom API retry loop ended".into())))
    }

    /// Fetches the authenticated user's non-secret identity from `GET /users/me`.
    pub async fn get_identity(&self) -> Result<ZoomIdentity> {
        let response = self.execute("/users/me").await?;
        let value = parse_json_body(&response.body)?;
        ZoomIdentity::from_user_json(&value)
    }

    /// Fetches one page of the authenticated user's recordings for a window.
    /// `next_page_token` is supplied by the caller from the previous page and is
    /// used exactly once.
    pub async fn list_user_recordings_page(
        &self,
        window: &DateRange,
        next_page_token: Option<&str>,
    ) -> Result<UserRecordingsPage> {
        let page_size = USER_RECORDINGS_PAGE_SIZE.to_string();
        let mut serializer = url::form_urlencoded::Serializer::new(String::new());
        serializer.append_pair("from", &window.from_query());
        serializer.append_pair("to", &window.to_query());
        serializer.append_pair("page_size", &page_size);
        if let Some(token) = next_page_token.filter(|token| !token.is_empty()) {
            serializer.append_pair("next_page_token", token);
        }
        let query = serializer.finish();
        let response = self
            .execute(&format!("/users/me/recordings?{query}"))
            .await?;
        let value = parse_json_body(&response.body)?;
        parse_user_recordings_page(&value)
    }

    /// Fetches authoritative recording-file details for one meeting. The raw
    /// Zoom meeting UUID is retained in the returned model; only the path is
    /// encoded.
    pub async fn get_meeting_recordings(&self, meeting_uuid: &str) -> Result<MeetingRecordings> {
        let encoded = encode_meeting_uuid(meeting_uuid);
        let response = self
            .execute(&format!("/meetings/{encoded}/recordings"))
            .await?;
        let value = parse_json_body(&response.body)?;
        parse_meeting_recordings(&value)
    }
}

async fn read_bounded_body(mut response: Response) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if body.len() + chunk.len() > MAX_API_BODY_BYTES {
            return Err(ExporterError::MalformedResponse(
                "Zoom API response body exceeded the 8 MiB limit".into(),
            ));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn status_error(status: u16, body: &[u8], snapshot: RateLimitSnapshot) -> ExporterError {
    ExporterError::ApiEndpoint {
        status,
        body: truncate_body(body),
        rate_limit: Some(Box::new(snapshot)),
    }
}

fn truncate_body(body: &[u8]) -> String {
    let text = String::from_utf8_lossy(body);
    let trimmed = text.trim();
    if trimmed.chars().count() <= MAX_ERROR_BODY_CHARS {
        return trimmed.to_owned();
    }
    let mut truncated: String = trimmed.chars().take(MAX_ERROR_BODY_CHARS).collect();
    truncated.push('…');
    truncated
}

fn chrono_duration(duration: Duration) -> chrono::Duration {
    chrono::Duration::from_std(duration)
        .unwrap_or_else(|_| chrono::Duration::seconds(i64::MAX / 1000))
}

async fn sleep_until(until: DateTime<Utc>) {
    let duration = (until - Utc::now()).to_std().unwrap_or(Duration::ZERO);
    tokio::time::sleep(duration).await;
}

/// Builds a Zoom REST URL below the documented `/v2` API root.
///
/// Zoom token responses sometimes include `/v2` in `api_url` and sometimes
/// omit it. Callers pass paths relative to the API root (for example
/// `/users/me`), and this helper guarantees exactly one `/v2` segment.
pub fn zoom_api_endpoint(api_url: &str, path_and_query: &str) -> String {
    let base = api_url.trim_end_matches('/');
    let base = base
        .strip_suffix("/v2")
        .or_else(|| base.strip_suffix("/V2"))
        .unwrap_or(base);
    let mut path = path_and_query.trim_start_matches('/');
    if path.eq_ignore_ascii_case("v2") {
        path = "";
    } else if let Some((first, rest)) = path.split_once('/') {
        if first.eq_ignore_ascii_case("v2") {
            path = rest;
        }
    }
    format!("{base}/v2/{path}")
}

/// Encodes a Zoom meeting UUID for a URL path. Zoom requires a second encoding
/// pass when the UUID begins with `/` or contains `//`.
pub fn encode_meeting_uuid(uuid: &str) -> String {
    let once = percent_encode_component(uuid);
    if uuid.starts_with('/') || uuid.contains("//") {
        percent_encode_component(&once)
    } else {
        once
    }
}

fn percent_encode_component(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                encoded.push(*byte as char)
            }
            other => encoded.push_str(&format!("%{other:02X}")),
        }
    }
    encoded
}

fn parse_json_body(body: &[u8]) -> Result<Value> {
    serde_json::from_slice(body).map_err(|error| {
        ExporterError::MalformedResponse(format!("Zoom API response is invalid JSON: {error}"))
    })
}

fn parse_user_recordings_page(value: &Value) -> Result<UserRecordingsPage> {
    let meetings = match value.get("meetings") {
        None => Vec::new(),
        Some(Value::Array(entries)) => entries
            .iter()
            .map(parse_meeting_list_entry)
            .collect::<Result<Vec<_>>>()?,
        Some(_) => {
            return Err(ExporterError::MalformedResponse(
                "Zoom recordings response field meetings is not an array".into(),
            ))
        }
    };
    let next_page_token = optional_string(value, "next_page_token")?;
    let total_records = optional_i64(value, "total_records")?;
    Ok(UserRecordingsPage {
        meetings,
        next_page_token,
        total_records,
    })
}

fn parse_meeting_list_entry(value: &Value) -> Result<MeetingListEntry> {
    let meeting = parse_meeting_summary(value)?;
    let files = match value.get("recording_files") {
        None => Vec::new(),
        Some(Value::Array(files)) => files
            .iter()
            .map(|file| parse_recording_file(file, &meeting.meeting_uuid))
            .collect::<Result<Vec<_>>>()?,
        Some(_) => {
            return Err(ExporterError::MalformedResponse(
                "Zoom recording entry field recording_files is not an array".into(),
            ))
        }
    };
    Ok(MeetingListEntry { meeting, files })
}

fn parse_meeting_recordings(value: &Value) -> Result<MeetingRecordings> {
    let meeting = parse_meeting_summary(value)?;
    let files = match value.get("recording_files") {
        None => Vec::new(),
        Some(Value::Array(files)) => files
            .iter()
            .map(|file| parse_recording_file(file, &meeting.meeting_uuid))
            .collect::<Result<Vec<_>>>()?,
        Some(_) => {
            return Err(ExporterError::MalformedResponse(
                "Zoom meeting recordings field recording_files is not an array".into(),
            ))
        }
    };
    Ok(MeetingRecordings { meeting, files })
}

fn parse_meeting_summary(value: &Value) -> Result<MeetingSummary> {
    Ok(MeetingSummary {
        meeting_uuid: required_string(value, "uuid")?,
        numeric_id: optional_i64(value, "id")?,
        topic: optional_string(value, "topic")?,
        start_time: optional_datetime(value, "start_time")?,
        duration_minutes: optional_i64(value, "duration")?,
        total_size: optional_i64(value, "total_size")?,
        recording_count: optional_i64(value, "recording_count")?,
    })
}

fn parse_recording_file(value: &Value, meeting_uuid: &str) -> Result<RecordingFileInfo> {
    Ok(RecordingFileInfo {
        zoom_file_id: required_string(value, "id")?,
        meeting_uuid: meeting_uuid.to_owned(),
        file_type: optional_string(value, "file_type")?,
        file_extension: optional_string(value, "file_extension")?,
        file_size: optional_i64(value, "file_size")?,
        recording_start: optional_datetime(value, "recording_start")?,
        recording_end: optional_datetime(value, "recording_end")?,
        recording_type: optional_string(value, "recording_type")?,
        status: optional_string(value, "status")?,
        download_url: optional_string(value, "download_url")?,
    })
}

fn required_string(value: &Value, field: &str) -> Result<String> {
    match value.get(field) {
        Some(Value::String(text)) if !text.trim().is_empty() => Ok(text.clone()),
        Some(Value::String(_)) => Err(ExporterError::MalformedResponse(format!(
            "Zoom API field {field} is empty"
        ))),
        Some(_) => Err(ExporterError::MalformedResponse(format!(
            "Zoom API field {field} is not a string"
        ))),
        None => Err(ExporterError::MalformedResponse(format!(
            "Zoom API field {field} is missing"
        ))),
    }
}

fn optional_string(value: &Value, field: &str) -> Result<Option<String>> {
    match value.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) if text.trim().is_empty() => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(ExporterError::MalformedResponse(format!(
            "Zoom API field {field} is not a string"
        ))),
    }
}

fn optional_i64(value: &Value, field: &str) -> Result<Option<i64>> {
    match value.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => number.as_i64().map(Some).ok_or_else(|| {
            ExporterError::MalformedResponse(format!(
                "Zoom API field {field} is not a signed integer"
            ))
        }),
        Some(Value::String(text)) if text.trim().is_empty() => Ok(None),
        Some(Value::String(text)) => text.parse::<i64>().map(Some).map_err(|_| {
            ExporterError::MalformedResponse(format!(
                "Zoom API field {field} is not a signed integer"
            ))
        }),
        Some(_) => Err(ExporterError::MalformedResponse(format!(
            "Zoom API field {field} is not a number"
        ))),
    }
}

fn optional_datetime(value: &Value, field: &str) -> Result<Option<DateTime<Utc>>> {
    let text = match optional_string(value, field)? {
        Some(text) => text,
        None => return Ok(None),
    };
    DateTime::parse_from_rfc3339(&text)
        .map(|parsed| Some(parsed.with_timezone(&Utc)))
        .map_err(|_| {
            ExporterError::MalformedResponse(format!(
                "Zoom API field {field} is not an RFC 3339 timestamp"
            ))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::oauth::{MemoryTokenStore, TokenBundle, DEFAULT_API_URL};
    use crate::test_server::{TestResponse, TestServer};
    use chrono::Duration as ChronoDuration;
    use serde_json::json;
    use std::sync::Arc;

    fn test_bundle(base_url: &str) -> TokenBundle {
        TokenBundle {
            client_id: "client-123".into(),
            access_token: "access-1".into(),
            refresh_token: "refresh-1".into(),
            expires_at: Utc::now() + ChronoDuration::hours(1),
            scope: Some("user:read:user recording:read".into()),
            token_type: Some("bearer".into()),
            api_url: base_url.to_owned(),
        }
    }

    fn test_retry() -> RetryPolicy {
        RetryPolicy {
            max_attempts: 3,
            base_delay: Duration::from_millis(10),
            max_delay: Duration::from_millis(50),
            max_inline_wait: Duration::from_millis(500),
            jitter: false,
        }
    }

    #[test]
    fn production_constructors_use_the_shared_client_policy() {
        let store = Arc::new(MemoryTokenStore::with_value(
            serde_json::to_string(&test_bundle(DEFAULT_API_URL)).unwrap(),
        ));
        let tokens = Arc::new(
            TokenManager::with_default_client(store, crate::oauth::ZOOM_TOKEN_URL).unwrap(),
        );
        let api = ZoomApi::with_default_client(tokens, test_retry()).unwrap();
        assert_eq!(api.last_rate_limit(), None);
    }

    async fn test_api(server: &TestServer, retry: RetryPolicy) -> (ZoomApi, Arc<MemoryTokenStore>) {
        let store = Arc::new(MemoryTokenStore::with_value(
            serde_json::to_string(&test_bundle(&server.base_url())).unwrap(),
        ));
        let tokens = Arc::new(
            TokenManager::new(
                store.clone(),
                Client::new(),
                format!("{}/oauth/token", server.base_url()),
            )
            .unwrap(),
        );
        (ZoomApi::new(tokens, Client::new(), retry), store)
    }

    fn recording_file(id: &str) -> Value {
        json!({
            "id": id,
            "file_type": "MP4",
            "file_extension": "MP4",
            "file_size": 1024,
            "recording_start": "2024-01-10T10:00:00Z",
            "recording_end": "2024-01-10T10:30:00Z",
            "recording_type": "shared_screen",
            "status": "completed",
            "download_url": "https://zoom.example/file?token=signed"
        })
    }

    fn meeting_entry(uuid: &str, file_id: &str) -> Value {
        json!({
            "uuid": uuid,
            "id": 123456789,
            "topic": "Synthetic meeting",
            "start_time": "2024-01-10T10:00:00Z",
            "duration": 30,
            "total_size": 1024,
            "recording_count": 1,
            "recording_files": [recording_file(file_id)]
        })
    }

    fn identity_json() -> Value {
        json!({
            "id": "zoom-user-1",
            "account_id": "account-1",
            "display_name": "Ada Lovelace",
            "email": "ada@example.com"
        })
    }

    #[tokio::test]
    async fn lists_recordings_with_pagination_and_one_use_tokens() {
        let server = TestServer::start(vec![
            TestResponse::json(
                200,
                &json!({
                    "page_count": 2,
                    "page_size": 300,
                    "total_records": 2,
                    "next_page_token": "token-2",
                    "meetings": [meeting_entry("meeting-1", "file-1")]
                }),
            ),
            TestResponse::json(
                200,
                &json!({
                    "page_count": 2,
                    "page_size": 300,
                    "total_records": 2,
                    "meetings": [meeting_entry("meeting-2", "file-2")]
                }),
            ),
        ])
        .await;
        let (api, _store) = test_api(&server, test_retry()).await;
        let window = DateRange::new(
            chrono::NaiveDate::from_ymd_opt(2024, 1, 1).unwrap(),
            chrono::NaiveDate::from_ymd_opt(2024, 1, 31).unwrap(),
        )
        .unwrap();
        let first = api.list_user_recordings_page(&window, None).await.unwrap();
        assert_eq!(first.meetings.len(), 1);
        assert_eq!(first.next_page_token.as_deref(), Some("token-2"));
        let second = api
            .list_user_recordings_page(&window, first.next_page_token.as_deref())
            .await
            .unwrap();
        assert_eq!(second.meetings.len(), 1);
        assert_eq!(second.next_page_token, None);

        let requests = server.requests();
        assert_eq!(requests.len(), 2);
        assert!(requests[0].target.starts_with("/v2/users/me/recordings?"));
        assert!(requests[1].target.starts_with("/v2/users/me/recordings?"));
        assert!(requests[0]
            .target
            .contains("from=2024-01-01&to=2024-01-31&page_size=300"));
        assert!(!requests[0].target.contains("next_page_token"));
        assert!(requests[1].target.contains("next_page_token=token-2"));
        assert_eq!(requests[0].header("authorization"), Some("Bearer access-1"));
        assert_eq!(requests[0].header("accept-encoding"), Some("identity"));
        server.shutdown().await;
    }

    #[tokio::test]
    async fn empty_recordings_page_is_successful() {
        let server = TestServer::start(vec![TestResponse::json(
            200,
            &json!({"page_count": 0, "page_size": 300, "total_records": 0, "meetings": []}),
        )])
        .await;
        let (api, _store) = test_api(&server, test_retry()).await;
        let window = DateRange::new(
            chrono::NaiveDate::from_ymd_opt(2024, 1, 1).unwrap(),
            chrono::NaiveDate::from_ymd_opt(2024, 1, 31).unwrap(),
        )
        .unwrap();
        let page = api.list_user_recordings_page(&window, None).await.unwrap();
        assert!(page.meetings.is_empty());
        assert_eq!(page.next_page_token, None);
        assert_eq!(page.total_records, Some(0));
        server.shutdown().await;
    }

    #[tokio::test]
    async fn malformed_recordings_response_is_an_error() {
        let server = TestServer::start(vec![TestResponse::json(
            200,
            &json!({"meetings": {"not": "an array"}}),
        )])
        .await;
        let (api, _store) = test_api(&server, test_retry()).await;
        let window = DateRange::new(
            chrono::NaiveDate::from_ymd_opt(2024, 1, 1).unwrap(),
            chrono::NaiveDate::from_ymd_opt(2024, 1, 31).unwrap(),
        )
        .unwrap();
        let error = api
            .list_user_recordings_page(&window, None)
            .await
            .unwrap_err();
        assert!(matches!(error, ExporterError::MalformedResponse(_)));
        server.shutdown().await;
    }

    #[tokio::test]
    async fn malformed_recording_file_is_an_error() {
        let server = TestServer::start(vec![TestResponse::json(
            200,
            &json!({
                "meetings": [{
                    "uuid": "meeting-1",
                    "recording_files": [{"file_type": "MP4"}]
                }]
            }),
        )])
        .await;
        let (api, _store) = test_api(&server, test_retry()).await;
        let window = DateRange::new(
            chrono::NaiveDate::from_ymd_opt(2024, 1, 1).unwrap(),
            chrono::NaiveDate::from_ymd_opt(2024, 1, 31).unwrap(),
        )
        .unwrap();
        let error = api
            .list_user_recordings_page(&window, None)
            .await
            .unwrap_err();
        assert!(matches!(error, ExporterError::MalformedResponse(_)));
        server.shutdown().await;
    }

    #[tokio::test]
    async fn meeting_uuid_double_encoding_is_used_for_slash_uuids() {
        let server = TestServer::start(vec![TestResponse::json(
            200,
            &json!({"uuid": "/abc//def", "recording_files": []}),
        )])
        .await;
        let (api, _store) = test_api(&server, test_retry()).await;
        let recordings = api.get_meeting_recordings("/abc//def").await.unwrap();
        assert_eq!(recordings.meeting.meeting_uuid, "/abc//def");
        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0].target,
            "/v2/meetings/%252Fabc%252F%252Fdef/recordings"
        );
        server.shutdown().await;
    }

    #[test]
    fn meeting_uuid_encoding_handles_normal_and_slash_uuids() {
        assert_eq!(encode_meeting_uuid("abc-123"), "abc-123");
        assert_eq!(encode_meeting_uuid("/abc//def"), "%252Fabc%252F%252Fdef");
    }

    #[tokio::test]
    async fn retries_a_short_429_response() {
        let server = TestServer::start(vec![
            TestResponse::json(429, &json!({"code": 429})).with_header("retry-after", "0"),
            TestResponse::json(200, &identity_json()),
        ])
        .await;
        let (api, _store) = test_api(&server, test_retry()).await;
        let identity = api.get_identity().await.unwrap();
        assert_eq!(identity.zoom_user_id, "zoom-user-1");
        assert_eq!(server.requests().len(), 2);
        server.shutdown().await;
    }

    #[tokio::test]
    async fn daily_limit_pauses_instead_of_sleeping() {
        let reset = (Utc::now() + ChronoDuration::hours(1))
            .timestamp()
            .to_string();
        let server = TestServer::start(vec![TestResponse::json(429, &json!({"code": 429}))
            .with_header("retry-after", "3600")
            .with_header("x-ratelimit-type", "Daily")
            .with_header("x-ratelimit-remaining", "0")
            .with_header("x-ratelimit-reset", reset)])
        .await;
        let (api, _store) = test_api(&server, test_retry()).await;
        let error = api.get_identity().await.unwrap_err();
        match error {
            ExporterError::RateLimitedUntil { snapshot, .. } => {
                assert!(snapshot.is_daily());
                assert_eq!(snapshot.remaining, Some(0));
            }
            other => panic!("expected rate-limited pause, got {other:?}"),
        }
        assert_eq!(server.requests().len(), 1);
        server.shutdown().await;
    }

    #[tokio::test]
    async fn final_attempt_429_returns_rate_limited_until() {
        let server = TestServer::start(vec![
            TestResponse::json(429, &json!({"code": 429})).with_header("retry-after", "1")
        ])
        .await;
        let retry = RetryPolicy {
            max_attempts: 1,
            base_delay: Duration::from_millis(10),
            max_delay: Duration::from_millis(50),
            max_inline_wait: Duration::from_secs(5),
            jitter: false,
        };
        let (api, _store) = test_api(&server, retry).await;
        let error = api.get_identity().await.unwrap_err();
        match error {
            ExporterError::RateLimitedUntil { until, .. } => assert!(until > Utc::now()),
            other => panic!("expected rate-limited pause, got {other:?}"),
        }
        assert_eq!(server.requests().len(), 1);
        server.shutdown().await;
    }

    #[tokio::test]
    async fn persisted_daily_limit_pauses_before_requesting() {
        let server = TestServer::start(vec![TestResponse::json(200, &identity_json())]).await;
        let (api, _store) = test_api(&server, test_retry()).await;
        let now = Utc::now();
        api.seed_rate_limit(RateLimitSnapshot {
            category: Some("heavy".into()),
            limit_type: Some("Daily".into()),
            limit: Some(100),
            remaining: Some(0),
            reset_at: Some(now + ChronoDuration::hours(2)),
            retry_after: None,
            observed_at: Some(now),
        });
        let error = api.get_identity().await.unwrap_err();
        match error {
            ExporterError::RateLimitedUntil { snapshot, until } => {
                assert!(snapshot.is_daily());
                assert!(until > now);
            }
            other => panic!("expected persisted daily pause, got {other:?}"),
        }
        assert_eq!(server.requests().len(), 0);
        server.shutdown().await;
    }

    #[tokio::test]
    async fn server_error_is_retried_with_backoff() {
        let server = TestServer::start(vec![
            TestResponse::new(500, "temporary failure"),
            TestResponse::json(200, &identity_json()),
        ])
        .await;
        let (api, _store) = test_api(&server, test_retry()).await;
        let identity = api.get_identity().await.unwrap();
        assert_eq!(identity.account_id, "account-1");
        assert_eq!(server.requests().len(), 2);
        server.shutdown().await;
    }

    #[tokio::test]
    async fn unauthorized_response_refreshes_once_and_retries() {
        let server = TestServer::start(vec![
            TestResponse::json(401, &json!({"code": 124})),
            TestResponse::json(
                200,
                &json!({
                    "access_token": "access-2",
                    "refresh_token": "refresh-2",
                    "expires_in": 3600,
                    "token_type": "bearer"
                }),
            ),
            TestResponse::json(200, &identity_json()),
        ])
        .await;
        let (api, store) = test_api(&server, test_retry()).await;
        let identity = api.get_identity().await.unwrap();
        assert_eq!(identity.zoom_user_id, "zoom-user-1");
        let requests = server.requests();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[1].method, "POST");
        assert_eq!(requests[1].target, "/oauth/token");
        assert_eq!(
            requests[1].form_value("grant_type").as_deref(),
            Some("refresh_token")
        );
        assert_eq!(
            requests[1].form_value("refresh_token").as_deref(),
            Some("refresh-1")
        );
        assert_eq!(
            requests[1].form_value("client_id").as_deref(),
            Some("client-123")
        );
        assert_eq!(requests[2].header("authorization"), Some("Bearer access-2"));
        assert_eq!(store.write_count(), 1);
        let stored = store.value().unwrap();
        let bundle: TokenBundle = serde_json::from_str(&stored).unwrap();
        assert_eq!(bundle.access_token, "access-2");
        assert_eq!(bundle.refresh_token, "refresh-2");
        server.shutdown().await;
    }

    #[tokio::test]
    async fn rotated_api_url_after_refresh_is_used_for_the_retry() {
        let first_api =
            TestServer::start(vec![TestResponse::json(401, &json!({"code": 124}))]).await;
        let second_api = TestServer::start(vec![TestResponse::json(200, &identity_json())]).await;
        let token_server = TestServer::start(vec![TestResponse::json(
            200,
            &json!({
                "access_token": "access-2",
                "refresh_token": "refresh-2",
                "expires_in": 3600,
                "token_type": "bearer",
                "api_url": second_api.base_url()
            }),
        )])
        .await;
        let store = Arc::new(MemoryTokenStore::with_value(
            serde_json::to_string(&test_bundle(&first_api.base_url())).unwrap(),
        ));
        let tokens = Arc::new(
            TokenManager::new(
                store,
                Client::new(),
                format!("{}/oauth/token", token_server.base_url()),
            )
            .unwrap(),
        );
        let api = ZoomApi::new(tokens, Client::new(), test_retry());
        let identity = api.get_identity().await.unwrap();
        assert_eq!(identity.zoom_user_id, "zoom-user-1");
        assert_eq!(first_api.requests().len(), 1);
        assert_eq!(token_server.requests().len(), 1);
        let retried = second_api.requests();
        assert_eq!(retried.len(), 1);
        assert_eq!(retried[0].target, "/v2/users/me");
        assert_eq!(retried[0].header("authorization"), Some("Bearer access-2"));
        first_api.shutdown().await;
        second_api.shutdown().await;
        token_server.shutdown().await;
    }

    #[tokio::test]
    async fn second_unauthorized_response_requires_reauthorization() {
        let server = TestServer::start(vec![
            TestResponse::json(401, &json!({"code": 124})),
            TestResponse::json(
                200,
                &json!({
                    "access_token": "access-2",
                    "refresh_token": "refresh-2",
                    "expires_in": 3600
                }),
            ),
            TestResponse::json(401, &json!({"code": 124})),
        ])
        .await;
        let (api, _store) = test_api(&server, test_retry()).await;
        let error = api.get_identity().await.unwrap_err();
        assert!(matches!(error, ExporterError::ReauthRequired(_)));
        assert_eq!(server.requests().len(), 3);
        server.shutdown().await;
    }

    #[tokio::test]
    async fn identity_request_uses_bearer_and_parses_fields() {
        let server = TestServer::start(vec![TestResponse::json(200, &identity_json())]).await;
        let (api, _store) = test_api(&server, test_retry()).await;
        let identity = api.get_identity().await.unwrap();
        assert_eq!(identity.zoom_user_id, "zoom-user-1");
        assert_eq!(identity.account_id, "account-1");
        assert_eq!(identity.display_name.as_deref(), Some("Ada Lovelace"));
        assert_eq!(identity.email.as_deref(), Some("ada@example.com"));
        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].target, "/v2/users/me");
        assert_eq!(requests[0].header("authorization"), Some("Bearer access-1"));
        server.shutdown().await;
    }

    #[tokio::test]
    async fn api_url_with_v2_suffix_produces_single_v2_paths() {
        let server = TestServer::start(vec![
            TestResponse::json(200, &identity_json()),
            TestResponse::json(200, &json!({"uuid": "meeting-1", "recording_files": []})),
            TestResponse::json(200, &json!({"meetings": []})),
        ])
        .await;
        let store = Arc::new(MemoryTokenStore::with_value(
            serde_json::to_string(&test_bundle(&format!("{}/v2", server.base_url()))).unwrap(),
        ));
        let tokens = Arc::new(
            TokenManager::new(
                store,
                Client::new(),
                format!("{}/oauth/token", server.base_url()),
            )
            .unwrap(),
        );
        let api = ZoomApi::new(tokens, Client::new(), test_retry());
        api.get_identity().await.unwrap();
        api.get_meeting_recordings("meeting-1").await.unwrap();
        let window = DateRange::new(
            chrono::NaiveDate::from_ymd_opt(2024, 1, 1).unwrap(),
            chrono::NaiveDate::from_ymd_opt(2024, 1, 31).unwrap(),
        )
        .unwrap();
        api.list_user_recordings_page(&window, None).await.unwrap();

        let requests = server.requests();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[0].target, "/v2/users/me");
        assert_eq!(requests[1].target, "/v2/meetings/meeting-1/recordings");
        assert!(requests[2].target.starts_with("/v2/users/me/recordings?"));
        for request in &requests {
            assert!(
                !request.target.contains("/v2/v2"),
                "unexpected doubled prefix in {}",
                request.target
            );
        }
        server.shutdown().await;
    }

    #[tokio::test]
    async fn proactive_rate_limit_wait_is_short_and_then_retries() {
        let server = TestServer::start(vec![TestResponse::json(200, &identity_json())]).await;
        let (api, _store) = test_api(&server, test_retry()).await;
        let now = Utc::now();
        api.seed_rate_limit(RateLimitSnapshot {
            category: Some("heavy".into()),
            limit_type: Some("per-second".into()),
            limit: Some(100),
            remaining: Some(0),
            reset_at: Some(now + ChronoDuration::milliseconds(100)),
            retry_after: None,
            observed_at: Some(now),
        });
        let started = tokio::time::Instant::now();
        api.get_identity().await.unwrap();
        assert!(started.elapsed() >= Duration::from_millis(50));
        assert_eq!(server.requests().len(), 1);
        server.shutdown().await;
    }

    #[test]
    fn default_api_url_is_https() {
        assert_eq!(DEFAULT_API_URL, "https://api.zoom.us");
    }

    #[test]
    fn zoom_api_endpoint_normalizes_the_v2_prefix() {
        assert_eq!(
            zoom_api_endpoint("https://api.zoom.us", "/users/me"),
            "https://api.zoom.us/v2/users/me"
        );
        assert_eq!(
            zoom_api_endpoint("https://api.zoom.us/", "users/me"),
            "https://api.zoom.us/v2/users/me"
        );
        assert_eq!(
            zoom_api_endpoint("https://api.zoom.us/v2", "/users/me"),
            "https://api.zoom.us/v2/users/me"
        );
        assert_eq!(
            zoom_api_endpoint("https://api.zoom.us/v2/", "/users/me"),
            "https://api.zoom.us/v2/users/me"
        );
        assert_eq!(
            zoom_api_endpoint("https://api.zoom.us/v2", "/v2/users/me"),
            "https://api.zoom.us/v2/users/me"
        );
        assert_eq!(
            zoom_api_endpoint(
                "https://api.zoom.us/v2",
                "/users/me/recordings?from=2024-01-01"
            ),
            "https://api.zoom.us/v2/users/me/recordings?from=2024-01-01"
        );
    }
}
