//! Authenticated-user recording enumeration orchestration.
//!
//! This module owns exporter-specific state: the Zoom recording IDs, the
//! download phase, sync windows, and the review model. The shared uploader core
//! ledger remains authoritative for upload verification and manifest state.

use std::collections::{HashSet, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};

use crate::api::ZoomApi;
use crate::db::ExporterDb;
use crate::error::{ExporterError, Result};
use crate::model::{
    classify_file, DateRange, EnumerationReview, FileAvailability, ItemFailure, MeetingListEntry,
    MeetingReview, ReviewFile,
};
use crate::sync::{NoopSyncControl, SyncControl};

/// Rate-limit state is scoped to the authenticated user's recording-list
/// endpoint. Zoom rate limits are shared across apps on the account.
pub const RATE_LIMIT_SCOPE: &str = "users_me_recordings";

/// A rejected window is split at most this many times before it is treated as
/// a hard failure. Eight splits turn a month window into day-sized pieces.
const MAX_WINDOW_SPLITS: u32 = 8;

enum MeetingOutcome {
    Continue,
    Paused { until: DateTime<Utc> },
}

/// Runs one authenticated-user enumeration and persists exporter-owned state.
///
/// The caller supplies the account ID from the stored Zoom identity. The
/// returned review always exposes the requested range and every window that
/// was actually queried.
pub struct EnumerationEngine<'a> {
    api: &'a ZoomApi,
    db: &'a ExporterDb,
    control: Arc<dyn SyncControl>,
}

impl<'a> EnumerationEngine<'a> {
    pub fn new(api: &'a ZoomApi, db: &'a ExporterDb) -> Self {
        Self {
            api,
            db,
            control: Arc::new(NoopSyncControl),
        }
    }

    /// Adds cooperative pause/cancel control. Pauses wait; cancellation stops
    /// enumeration and returns the partial review flagged as paused.
    pub fn with_control(mut self, control: Arc<dyn SyncControl>) -> Self {
        self.control = control;
        self
    }

    pub async fn run(&self, account_id: &str, requested: DateRange) -> Result<EnumerationReview> {
        let run_id = self.db.start_sync_run(account_id, &requested)?;
        self.db.record_event(
            account_id,
            "info",
            "enumeration_started",
            Some(&format!(
                "requested {} to {}",
                requested.start, requested.end
            )),
        )?;
        if let Some(snapshot) = self.db.load_rate_limit(RATE_LIMIT_SCOPE)? {
            self.api.seed_rate_limit(snapshot);
        }

        let mut review = EnumerationReview {
            requested: requested.clone(),
            effective_windows: Vec::new(),
            meetings: Vec::new(),
            empty: false,
            empty_message: None,
            item_failures: Vec::new(),
            rate_limited_until: None,
            paused: None,
        };
        let mut seen_meetings: HashSet<String> = HashSet::new();
        let mut pending: VecDeque<(DateRange, u32)> = requested
            .month_windows()?
            .into_iter()
            .map(|window| (window, 0))
            .collect();
        let mut paused_until: Option<DateTime<Utc>> = None;

        'windows: while let Some((window, split_depth)) = pending.pop_front() {
            self.wait_while_paused().await;
            if self.control.cancelled() {
                return self.cancelled_review(account_id, run_id, &window, review);
            }
            review.effective_windows.push(window.clone());
            let mut next_page_token: Option<String> = None;
            let mut used_tokens: HashSet<String> = HashSet::new();
            let mut pages_completed: u32 = 0;
            let mut window_entries: Vec<MeetingListEntry> = Vec::new();
            let mut window_seen: HashSet<String> = HashSet::new();

            loop {
                self.wait_while_paused().await;
                if self.control.cancelled() {
                    return self.cancelled_review(account_id, run_id, &window, review);
                }
                let page_result = self
                    .api
                    .list_user_recordings_page(&window, next_page_token.as_deref())
                    .await;
                match page_result {
                    Ok(page) => {
                        pages_completed += 1;
                        self.persist_observed_rate_limit()?;
                        for entry in page.meetings {
                            // Zoom's next_page_token expires quickly, so the
                            // whole window is drained before detail calls.
                            if window_seen.insert(entry.meeting.meeting_uuid.clone()) {
                                window_entries.push(entry);
                            }
                        }

                        match page.next_page_token {
                            Some(next) if !next.is_empty() => {
                                if !used_tokens.insert(next.clone()) {
                                    self.db.record_sync_window(account_id, &window, "failed")?;
                                    self.db.finish_sync_run(run_id, "failed", false)?;
                                    let _ = self.db.record_event(
                                        account_id,
                                        "error",
                                        "enumeration_failed",
                                        Some("Zoom repeated a next_page_token; refusing to loop"),
                                    );
                                    return Err(ExporterError::MalformedResponse(
                                        "Zoom repeated a next_page_token; refusing to loop".into(),
                                    ));
                                }
                                next_page_token = Some(next);
                            }
                            _ => break,
                        }
                    }
                    Err(ExporterError::RateLimitedUntil { until, snapshot }) => {
                        self.db
                            .save_rate_limit(RATE_LIMIT_SCOPE, snapshot.as_ref())?;
                        self.db.record_sync_window(account_id, &window, "paused")?;
                        let _ = self.db.record_event(
                            account_id,
                            "warn",
                            "enumeration_paused",
                            Some(&format!("rate limit until {}", until.to_rfc3339())),
                        );
                        paused_until = Some(until);
                        break 'windows;
                    }
                    Err(ExporterError::ApiEndpoint {
                        status,
                        body,
                        rate_limit,
                    }) => {
                        if let Some(snapshot) = rate_limit.as_ref() {
                            self.db
                                .save_rate_limit(RATE_LIMIT_SCOPE, snapshot.as_ref())?;
                        }
                        if status == 400 && pages_completed == 0 && split_depth < MAX_WINDOW_SPLITS
                        {
                            if let Some((first, second)) = window.split() {
                                review.effective_windows.pop();
                                pending.push_front((second, split_depth + 1));
                                pending.push_front((first, split_depth + 1));
                                continue 'windows;
                            }
                        }
                        self.db.record_sync_window(account_id, &window, "failed")?;
                        self.db.finish_sync_run(run_id, "failed", false)?;
                        let _ = self.db.record_event(
                            account_id,
                            "error",
                            "enumeration_failed",
                            Some(&format!("Zoom API returned HTTP {status}")),
                        );
                        return Err(ExporterError::ApiEndpoint {
                            status,
                            body,
                            rate_limit,
                        });
                    }
                    Err(error) => {
                        self.db.record_sync_window(account_id, &window, "failed")?;
                        self.db.finish_sync_run(run_id, "failed", false)?;
                        let _ = self.db.record_event(
                            account_id,
                            "error",
                            "enumeration_failed",
                            Some(&enumeration_error_detail(&error)),
                        );
                        return Err(error);
                    }
                }
            }

            for entry in window_entries {
                self.wait_while_paused().await;
                if self.control.cancelled() {
                    return self.cancelled_review(account_id, run_id, &window, review);
                }
                if !seen_meetings.insert(entry.meeting.meeting_uuid.clone()) {
                    continue;
                }
                match self.process_meeting(account_id, entry, &mut review).await {
                    Ok(MeetingOutcome::Continue) => {}
                    Ok(MeetingOutcome::Paused { until }) => {
                        self.db.record_sync_window(account_id, &window, "paused")?;
                        let _ = self.db.record_event(
                            account_id,
                            "warn",
                            "enumeration_paused",
                            Some(&format!("rate limit until {}", until.to_rfc3339())),
                        );
                        paused_until = Some(until);
                        break 'windows;
                    }
                    Err(error) => {
                        self.db.record_sync_window(account_id, &window, "failed")?;
                        self.db.finish_sync_run(run_id, "failed", false)?;
                        let _ = self.db.record_event(
                            account_id,
                            "error",
                            "enumeration_failed",
                            Some(&enumeration_error_detail(&error)),
                        );
                        return Err(error);
                    }
                }
            }

            self.db
                .record_sync_window(account_id, &window, "completed")?;
        }

        let paused = paused_until.is_some();
        let empty = review.meetings.is_empty() && !paused;
        if empty {
            review.empty_message = Some("no recordings in this range".into());
        }
        review.empty = empty;
        review.rate_limited_until = paused_until;
        let status = if paused { "paused" } else { "completed" };
        self.db.finish_sync_run(run_id, status, empty)?;
        self.db.record_event(
            account_id,
            if paused { "warn" } else { "info" },
            "enumeration_finished",
            Some(&format!(
                "status={status} windows={} meetings={} empty={empty}",
                review.effective_windows.len(),
                review.meetings.len()
            )),
        )?;
        Ok(review)
    }

    async fn process_meeting(
        &self,
        account_id: &str,
        entry: MeetingListEntry,
        review: &mut EnumerationReview,
    ) -> Result<MeetingOutcome> {
        let meeting_uuid = entry.meeting.meeting_uuid.clone();
        self.db.upsert_meeting(account_id, &entry.meeting)?;

        // The list response is a fallback: if the detail call is denied or the
        // meeting was deleted, the file IDs are still available for a targeted
        // retry. Persist them before attempting the detail call.
        let mut fallback_files = Vec::new();
        for file in &entry.files {
            let (availability, reason) = classify_file(file);
            self.db
                .upsert_recording_file(account_id, file, availability, reason.as_deref())?;
            fallback_files.push(file.clone());
        }

        let detail_result = self.api.get_meeting_recordings(&meeting_uuid).await;
        self.persist_observed_rate_limit()?;
        match detail_result {
            Ok(recordings) => {
                self.db.upsert_meeting(account_id, &recordings.meeting)?;
                let mut files = Vec::new();
                for file in recordings.files {
                    let (availability, reason) = classify_file(&file);
                    self.db.upsert_recording_file(
                        account_id,
                        &file,
                        availability,
                        reason.as_deref(),
                    )?;
                    files.push(ReviewFile {
                        file,
                        availability,
                        reason,
                    });
                }
                review.meetings.push(MeetingReview {
                    meeting: recordings.meeting,
                    files,
                    detail_error: None,
                });
                Ok(MeetingOutcome::Continue)
            }
            Err(ExporterError::RateLimitedUntil { until, snapshot }) => {
                self.db
                    .save_rate_limit(RATE_LIMIT_SCOPE, snapshot.as_ref())?;
                Ok(MeetingOutcome::Paused { until })
            }
            Err(error) if is_run_fatal(&error) => Err(error),
            Err(error) => {
                let reason = detail_failure_reason(&error);
                // A vanished meeting is terminal. Its fallback files stay
                // visible as skipped rather than failing every future run.
                let terminal = error.is_permanently_unavailable();
                let mut files = Vec::new();
                if fallback_files.is_empty() {
                    if !terminal {
                        review.item_failures.push(ItemFailure {
                            meeting_uuid: meeting_uuid.clone(),
                            zoom_file_id: None,
                            reason: reason.clone(),
                        });
                    }
                } else {
                    for file in fallback_files {
                        let file_id = file.zoom_file_id.clone();
                        if terminal {
                            self.db.upsert_recording_file(
                                account_id,
                                &file,
                                FileAvailability::Skipped,
                                Some(&reason),
                            )?;
                            files.push(ReviewFile {
                                file,
                                availability: FileAvailability::Skipped,
                                reason: Some(reason.clone()),
                            });
                        } else {
                            self.db.upsert_recording_file(
                                account_id,
                                &file,
                                FileAvailability::Failed,
                                Some(&reason),
                            )?;
                            files.push(ReviewFile {
                                file,
                                availability: FileAvailability::Failed,
                                reason: Some(reason.clone()),
                            });
                            review.item_failures.push(ItemFailure {
                                meeting_uuid: meeting_uuid.clone(),
                                zoom_file_id: Some(file_id),
                                reason: reason.clone(),
                            });
                        }
                    }
                }
                review.meetings.push(MeetingReview {
                    meeting: entry.meeting,
                    files,
                    detail_error: Some(reason),
                });
                Ok(MeetingOutcome::Continue)
            }
        }
    }

    fn persist_observed_rate_limit(&self) -> Result<()> {
        if let Some(snapshot) = self.api.last_rate_limit() {
            self.db.save_rate_limit(RATE_LIMIT_SCOPE, &snapshot)?;
        }
        Ok(())
    }

    async fn wait_while_paused(&self) {
        while self.control.paused() && !self.control.cancelled() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    fn cancelled_review(
        &self,
        account_id: &str,
        run_id: i64,
        window: &DateRange,
        mut review: EnumerationReview,
    ) -> Result<EnumerationReview> {
        review.paused = Some("sync cancelled by user".into());
        self.db.record_sync_window(account_id, window, "paused")?;
        self.db.finish_sync_run(run_id, "paused", false)?;
        let _ = self.db.record_event(
            account_id,
            "warn",
            "enumeration_paused",
            Some("sync cancelled by user"),
        );
        Ok(review)
    }
}

/// Structural, redacted enumeration failure text. Raw API bodies can contain
/// signed download URLs, so they are not persisted here.
fn enumeration_error_detail(error: &ExporterError) -> String {
    match error {
        ExporterError::ApiEndpoint { status, .. } => format!("Zoom API returned HTTP {status}"),
        ExporterError::RateLimitedUntil { until, .. } => {
            format!("rate limit exhausted until {}", until.to_rfc3339())
        }
        ExporterError::MalformedResponse(message) => {
            format!("malformed Zoom response: {message}")
        }
        other => other.to_string(),
    }
}

fn is_run_fatal(error: &ExporterError) -> bool {
    matches!(
        error,
        ExporterError::ReauthRequired(_)
            | ExporterError::TokenEndpoint { .. }
            | ExporterError::Keychain(_)
            | ExporterError::Database(_)
            | ExporterError::Io(_)
            | ExporterError::Url(_)
            | ExporterError::InvalidTokenResponse(_)
    )
}

fn detail_failure_reason(error: &ExporterError) -> String {
    match error {
        ExporterError::ApiEndpoint { status, .. } => {
            format!("meeting detail returned HTTP {status}")
        }
        ExporterError::MalformedResponse(message) => {
            format!("meeting detail response was malformed: {message}")
        }
        ExporterError::Http(message) => format!("meeting detail request failed: {message}"),
        other => format!("meeting detail failed: {other}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::oauth::{MemoryTokenStore, TokenBundle};
    use crate::rate_limit::RetryPolicy;
    use crate::test_server::{TestResponse, TestServer};
    use chrono::{Duration as ChronoDuration, NaiveDate};
    use reqwest::Client;
    use serde_json::json;
    use std::sync::Arc;
    use std::time::Duration;

    fn date(year: i32, month: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(year, month, day).unwrap()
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

    async fn test_api(server: &TestServer) -> (ZoomApi, Arc<MemoryTokenStore>) {
        let bundle = TokenBundle {
            client_id: "client-123".into(),
            access_token: "access-1".into(),
            refresh_token: "refresh-1".into(),
            expires_at: Utc::now() + ChronoDuration::hours(1),
            scope: Some("user:read:user recording:read".into()),
            token_type: Some("bearer".into()),
            api_url: server.base_url(),
        };
        let store = Arc::new(MemoryTokenStore::with_value(
            serde_json::to_string(&bundle).unwrap(),
        ));
        let tokens = Arc::new(
            crate::oauth::TokenManager::new(
                store.clone(),
                Client::new(),
                format!("{}/oauth/token", server.base_url()),
            )
            .unwrap(),
        );
        (ZoomApi::new(tokens, Client::new(), test_retry()), store)
    }

    fn recording_file(id: &str) -> serde_json::Value {
        json!({
            "id": id,
            "file_type": "MP4",
            "file_extension": "MP4",
            "file_size": 2048,
            "recording_start": "2024-01-10T10:00:00Z",
            "recording_end": "2024-01-10T10:30:00Z",
            "recording_type": "shared_screen",
            "status": "completed",
            "download_url": "https://zoom.example/file?token=signed"
        })
    }

    fn meeting_entry(uuid: &str, file_id: &str) -> serde_json::Value {
        json!({
            "uuid": uuid,
            "id": 123456789,
            "topic": "Synthetic meeting",
            "start_time": "2024-01-10T10:00:00Z",
            "duration": 30,
            "total_size": 2048,
            "recording_count": 1,
            "recording_files": [recording_file(file_id)]
        })
    }

    fn empty_page() -> TestResponse {
        TestResponse::json(
            200,
            &json!({"page_count": 0, "page_size": 300, "total_records": 0, "meetings": []}),
        )
    }

    #[tokio::test]
    async fn drains_all_window_pages_before_fetching_meeting_details() {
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
            TestResponse::json(
                200,
                &json!({"uuid": "meeting-1", "recording_files": [recording_file("file-1")]}),
            ),
            TestResponse::json(
                200,
                &json!({"uuid": "meeting-2", "recording_files": [recording_file("file-2")]}),
            ),
        ])
        .await;
        let (api, _store) = test_api(&server).await;
        let db = ExporterDb::open_in_memory().unwrap();
        let engine = EnumerationEngine::new(&api, &db);
        let requested = DateRange::new(date(2024, 1, 1), date(2024, 1, 31)).unwrap();
        let review = engine.run("account-1", requested.clone()).await.unwrap();

        assert_eq!(review.meetings.len(), 2);
        assert_eq!(review.effective_windows, vec![requested]);
        assert!(!review.empty);
        assert_eq!(db.sync_window_count("account-1").unwrap(), 1);

        let requests = server.requests();
        assert_eq!(requests.len(), 4);
        assert!(!requests[0].target.contains("next_page_token"));
        assert!(requests[1].target.contains("next_page_token=token-2"));
        assert_eq!(requests[2].target, "/v2/meetings/meeting-1/recordings");
        assert_eq!(requests[3].target, "/v2/meetings/meeting-2/recordings");
        server.shutdown().await;
    }

    #[tokio::test]
    async fn month_windows_are_used_for_a_multi_month_range() {
        let server = TestServer::start(vec![empty_page(), empty_page(), empty_page()]).await;
        let (api, _store) = test_api(&server).await;
        let db = ExporterDb::open_in_memory().unwrap();
        let engine = EnumerationEngine::new(&api, &db);
        let requested = DateRange::new(date(2024, 1, 15), date(2024, 3, 10)).unwrap();
        let review = engine.run("account-1", requested.clone()).await.unwrap();

        assert!(review.empty);
        assert_eq!(
            review.empty_message.as_deref(),
            Some("no recordings in this range")
        );
        assert_eq!(review.effective_windows.len(), 3);
        assert_eq!(db.sync_window_count("account-1").unwrap(), 3);

        let requests = server.requests();
        assert_eq!(requests.len(), 3);
        assert!(requests[0].target.contains("from=2024-01-15&to=2024-01-31"));
        assert!(requests[1].target.contains("from=2024-02-01&to=2024-02-29"));
        assert!(requests[2].target.contains("from=2024-03-01&to=2024-03-10"));
        server.shutdown().await;
    }

    #[tokio::test]
    async fn empty_range_is_explicit_not_an_error() {
        let server = TestServer::start(vec![empty_page()]).await;
        let (api, _store) = test_api(&server).await;
        let db = ExporterDb::open_in_memory().unwrap();
        let engine = EnumerationEngine::new(&api, &db);
        let requested = DateRange::new(date(2024, 1, 1), date(2024, 1, 31)).unwrap();
        let review = engine.run("account-1", requested.clone()).await.unwrap();
        assert!(review.empty);
        assert_eq!(
            review.empty_message.as_deref(),
            Some("no recordings in this range")
        );
        assert_eq!(review.effective_windows, vec![requested]);
        server.shutdown().await;
    }

    #[tokio::test]
    async fn meeting_detail_403_is_isolated_and_persisted() {
        let server = TestServer::start(vec![
            TestResponse::json(
                200,
                &json!({"meetings": [meeting_entry("meeting-1", "file-1")]}),
            ),
            TestResponse::json(403, &json!({"code": 403})),
        ])
        .await;
        let (api, _store) = test_api(&server).await;
        let db = ExporterDb::open_in_memory().unwrap();
        let engine = EnumerationEngine::new(&api, &db);
        let requested = DateRange::new(date(2024, 1, 1), date(2024, 1, 31)).unwrap();
        let review = engine.run("account-1", requested).await.unwrap();

        assert_eq!(review.meetings.len(), 1);
        assert_eq!(review.item_failures.len(), 1);
        assert_eq!(
            review.item_failures[0].zoom_file_id.as_deref(),
            Some("file-1")
        );
        assert!(review.item_failures[0].reason.contains("403"));
        let failed = db.failed_files("account-1").unwrap();
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].file.zoom_file_id, "file-1");
        assert!(failed[0].reason.as_deref().unwrap().contains("403"));
        server.shutdown().await;
    }

    #[tokio::test]
    async fn meeting_detail_404_is_persisted_as_skipped() {
        let server = TestServer::start(vec![
            TestResponse::json(
                200,
                &json!({"meetings": [meeting_entry("meeting-1", "file-1")]}),
            ),
            TestResponse::json(404, &json!({"code": 404})),
        ])
        .await;
        let (api, _store) = test_api(&server).await;
        let db = ExporterDb::open_in_memory().unwrap();
        let engine = EnumerationEngine::new(&api, &db);
        let requested = DateRange::new(date(2024, 1, 1), date(2024, 1, 31)).unwrap();
        let review = engine.run("account-1", requested).await.unwrap();
        assert_eq!(review.meetings.len(), 1);
        assert!(review.meetings[0]
            .detail_error
            .as_deref()
            .unwrap()
            .contains("404"));
        assert!(review.item_failures.is_empty());
        assert_eq!(review.meetings[0].files.len(), 1);
        assert_eq!(
            review.meetings[0].files[0].availability,
            FileAvailability::Skipped
        );
        assert_eq!(db.failed_files("account-1").unwrap().len(), 0);
        server.shutdown().await;
    }

    #[tokio::test]
    async fn invalid_window_is_split_and_retried() {
        let server = TestServer::start(vec![
            TestResponse::json(400, &json!({"code": 300})),
            empty_page(),
            empty_page(),
        ])
        .await;
        let (api, _store) = test_api(&server).await;
        let db = ExporterDb::open_in_memory().unwrap();
        let engine = EnumerationEngine::new(&api, &db);
        let requested = DateRange::new(date(2024, 1, 1), date(2024, 1, 31)).unwrap();
        let review = engine.run("account-1", requested.clone()).await.unwrap();

        assert_eq!(review.requested, requested);
        assert_eq!(review.effective_windows.len(), 2);
        assert_eq!(
            review.effective_windows[0],
            DateRange::new(date(2024, 1, 1), date(2024, 1, 16)).unwrap()
        );
        assert_eq!(
            review.effective_windows[1],
            DateRange::new(date(2024, 1, 17), date(2024, 1, 31)).unwrap()
        );
        assert!(review.empty);
        assert_eq!(db.sync_window_count("account-1").unwrap(), 2);
        assert_eq!(server.requests().len(), 3);
        server.shutdown().await;
    }

    #[tokio::test]
    async fn daily_limit_pauses_enumeration_with_effective_window() {
        let reset = (Utc::now() + ChronoDuration::hours(1))
            .timestamp()
            .to_string();
        let server = TestServer::start(vec![TestResponse::json(429, &json!({"code": 429}))
            .with_header("retry-after", "3600")
            .with_header("x-ratelimit-type", "Daily")
            .with_header("x-ratelimit-remaining", "0")
            .with_header("x-ratelimit-reset", reset)])
        .await;
        let (api, _store) = test_api(&server).await;
        let db = ExporterDb::open_in_memory().unwrap();
        let engine = EnumerationEngine::new(&api, &db);
        let requested = DateRange::new(date(2024, 1, 1), date(2024, 1, 31)).unwrap();
        let review = engine.run("account-1", requested.clone()).await.unwrap();

        assert!(!review.empty);
        assert!(review.rate_limited_until.is_some());
        assert_eq!(review.effective_windows, vec![requested]);
        assert_eq!(db.sync_window_count("account-1").unwrap(), 1);
        let run_status: Option<(String, bool)> = db.sync_run_status(1).unwrap();
        assert_eq!(run_status.unwrap().0, "paused");
        let stored = db.load_rate_limit(RATE_LIMIT_SCOPE).unwrap().unwrap();
        assert!(stored.is_daily());
        assert_eq!(server.requests().len(), 1);
        server.shutdown().await;
    }

    #[tokio::test]
    async fn enumeration_401_refreshes_and_continues() {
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
            empty_page(),
        ])
        .await;
        let (api, store) = test_api(&server).await;
        let db = ExporterDb::open_in_memory().unwrap();
        let engine = EnumerationEngine::new(&api, &db);
        let requested = DateRange::new(date(2024, 1, 1), date(2024, 1, 31)).unwrap();
        let review = engine.run("account-1", requested).await.unwrap();
        assert!(review.empty);
        let requests = server.requests();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[1].target, "/oauth/token");
        assert_eq!(store.write_count(), 1);
        server.shutdown().await;
    }

    #[tokio::test]
    async fn malformed_meeting_detail_is_isolated() {
        let server = TestServer::start(vec![
            TestResponse::json(
                200,
                &json!({"meetings": [meeting_entry("meeting-1", "file-1")]}),
            ),
            TestResponse::new(200, "not json"),
        ])
        .await;
        let (api, _store) = test_api(&server).await;
        let db = ExporterDb::open_in_memory().unwrap();
        let engine = EnumerationEngine::new(&api, &db);
        let requested = DateRange::new(date(2024, 1, 1), date(2024, 1, 31)).unwrap();
        let review = engine.run("account-1", requested).await.unwrap();
        assert_eq!(review.meetings.len(), 1);
        assert!(review.meetings[0]
            .detail_error
            .as_deref()
            .unwrap()
            .contains("malformed"));
        assert_eq!(review.item_failures.len(), 1);
        assert_eq!(db.failed_files("account-1").unwrap().len(), 1);
        server.shutdown().await;
    }
}
