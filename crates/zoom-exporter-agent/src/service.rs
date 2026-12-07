//! Headless application service used by both the CLI and the Tauri shell.
//!
//! The shell must stay thin: every operation that touches the exporter database,
//! the core ledger, the keychain, the provider factory, or the network lives
//! here. Tests exercise this service with an in-memory keychain, a scripted
//! Zoom HTTP server, and an injectable disk probe.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, RwLock};
use std::time::Duration;

use chrono::{DateTime, NaiveDate, Utc};
use fs2::FileExt;
use serde::Serialize;
use zoom_exporter_core::api::ZoomApi;
use zoom_exporter_core::db::{DownloadJobRecord, ExporterDb, FailedFileRecord, RunEvent};
use zoom_exporter_core::download::{
    cleanup_orphaned_parts, redacted_error_text, DiskProbe, Downloader, SystemDiskProbe,
};
use zoom_exporter_core::enumeration::EnumerationEngine;
use zoom_exporter_core::error::{ExporterError, Result};
use zoom_exporter_core::http::build_api_client;
use zoom_exporter_core::identity::ZoomIdentity;
use zoom_exporter_core::model::{
    DateRange, DownloadPhase, EnumerationReview, ItemFailure, MeetingReview, ReviewFile,
};
use zoom_exporter_core::oauth::{
    fetch_identity, load_bundle, BrowserOpener, OAuthEndpoints, OAuthFlow, SystemBrowser,
    TokenBundle, TokenManager, CALLBACK_TIMEOUT,
};
use zoom_exporter_core::rate_limit::RetryPolicy;
use zoom_exporter_core::sync::{local_destination_root, SyncControl, SyncEngine};
use zoom_recording_core::ledger::{DestinationConfig, Ledger};

use crate::config::{default_config_path, AppConfig, ConfigView, DestinationView};
use crate::keychain::{KeychainTokenStore, OsKeychainBackend, SecretBackend};
use crate::provider::{destination_provider_with_resolver, OsKeychainResolver, SecretResolver};

/// Non-secret view of a stored Zoom authorization.
#[derive(Debug, Clone)]
struct TokenSnapshot {
    expires_at: DateTime<Utc>,
    scope: Option<String>,
    api_url: String,
}

/// Non-secret keychain reference status. Only the reference name and whether a
/// value exists are exposed; values never leave the service.
#[derive(Debug, Clone, Serialize)]
pub struct SecretReferenceView {
    pub reference: String,
    pub present: bool,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct StatusCounts {
    pub total_jobs: usize,
    pub by_phase: BTreeMap<String, usize>,
    pub active_parts: usize,
    pub failed_files: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct EventView {
    pub level: String,
    pub event: String,
    pub detail: Option<String>,
    pub created_at: DateTime<Utc>,
}

impl From<RunEvent> for EventView {
    fn from(event: RunEvent) -> Self {
        Self {
            level: event.level,
            event: event.event,
            detail: event.detail,
            created_at: event.created_at,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct FailedFileView {
    pub meeting_uuid: String,
    pub zoom_file_id: String,
    pub file_type: Option<String>,
    pub file_extension: Option<String>,
    pub file_size: Option<i64>,
    pub reason: Option<String>,
}

impl From<FailedFileRecord> for FailedFileView {
    fn from(record: FailedFileRecord) -> Self {
        Self {
            meeting_uuid: record.file.meeting_uuid,
            zoom_file_id: record.file.zoom_file_id,
            file_type: record.file.file_type,
            file_extension: record.file.file_extension,
            file_size: record.file.file_size,
            reason: record.reason,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct JobView {
    pub meeting_uuid: String,
    pub zoom_file_id: String,
    pub destination_id: String,
    pub phase: String,
    pub staging_path: Option<String>,
    pub expected_size: Option<u64>,
    pub bytes_downloaded: u64,
    pub asset_id: Option<String>,
    pub failure_reason: Option<String>,
    pub next_retry_at: Option<DateTime<Utc>>,
    pub updated_at: DateTime<Utc>,
}

impl From<DownloadJobRecord> for JobView {
    fn from(job: DownloadJobRecord) -> Self {
        Self {
            meeting_uuid: job.meeting_uuid,
            zoom_file_id: job.zoom_file_id,
            destination_id: job.destination_id,
            phase: job.phase.as_str().to_owned(),
            staging_path: job.staging_path.map(|path| path.display().to_string()),
            expected_size: job.expected_size,
            bytes_downloaded: job.bytes_downloaded,
            asset_id: job.asset_id,
            failure_reason: job.failure_reason,
            next_retry_at: job.next_retry_at,
            updated_at: job.updated_at,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct StatusReport {
    pub version: String,
    pub core_version: String,
    pub config: ConfigView,
    pub connected: bool,
    pub connection_state: String,
    pub identity: Option<ZoomIdentity>,
    pub zoom_token_expires_at: Option<DateTime<Utc>>,
    pub zoom_token_scope: Option<String>,
    pub zoom_api_url: Option<String>,
    pub secret_references: Vec<SecretReferenceView>,
    pub destination: Option<DestinationView>,
    pub counts: StatusCounts,
    pub recent_events: Vec<EventView>,
    pub failed_files: Vec<FailedFileView>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ConnectReport {
    pub identity: ZoomIdentity,
    pub token_reference: String,
    pub expires_at: DateTime<Utc>,
    pub scope: Option<String>,
    pub api_url: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct LogoutReport {
    pub token_reference: String,
    pub removed: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct SecretStoredReport {
    pub reference: String,
    pub stored: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct FileView {
    pub zoom_file_id: String,
    pub file_type: Option<String>,
    pub file_extension: Option<String>,
    pub file_size: Option<i64>,
    pub recording_start: Option<DateTime<Utc>>,
    pub recording_end: Option<DateTime<Utc>>,
    pub status: Option<String>,
    pub availability: String,
    pub reason: Option<String>,
    /// The signed download URL itself is not exposed; the UI only needs to know
    /// whether Zoom supplied one.
    pub download_url_present: bool,
}

impl From<&ReviewFile> for FileView {
    fn from(review: &ReviewFile) -> Self {
        Self {
            zoom_file_id: review.file.zoom_file_id.clone(),
            file_type: review.file.file_type.clone(),
            file_extension: review.file.file_extension.clone(),
            file_size: review.file.file_size,
            recording_start: review.file.recording_start,
            recording_end: review.file.recording_end,
            status: review.file.status.clone(),
            availability: review.availability.as_str().to_owned(),
            reason: review.reason.clone(),
            download_url_present: review.file.download_url.is_some(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct MeetingView {
    pub meeting_uuid: String,
    pub numeric_id: Option<i64>,
    pub topic: Option<String>,
    pub start_time: Option<DateTime<Utc>>,
    pub duration_minutes: Option<i64>,
    pub files: Vec<FileView>,
    pub detail_error: Option<String>,
}

impl From<&MeetingReview> for MeetingView {
    fn from(review: &MeetingReview) -> Self {
        Self {
            meeting_uuid: review.meeting.meeting_uuid.clone(),
            numeric_id: review.meeting.numeric_id,
            topic: review.meeting.topic.clone(),
            start_time: review.meeting.start_time,
            duration_minutes: review.meeting.duration_minutes,
            files: review.files.iter().map(FileView::from).collect(),
            detail_error: review.detail_error.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ItemFailureView {
    pub meeting_uuid: String,
    pub zoom_file_id: Option<String>,
    pub reason: String,
}

impl From<&ItemFailure> for ItemFailureView {
    fn from(failure: &ItemFailure) -> Self {
        Self {
            meeting_uuid: failure.meeting_uuid.clone(),
            zoom_file_id: failure.zoom_file_id.clone(),
            reason: failure.reason.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ReviewView {
    pub requested: DateRange,
    pub effective_windows: Vec<DateRange>,
    pub empty: bool,
    pub empty_message: Option<String>,
    pub rate_limited_until: Option<DateTime<Utc>>,
    pub paused: Option<String>,
    pub meetings: Vec<MeetingView>,
    pub item_failures: Vec<ItemFailureView>,
}

impl From<&EnumerationReview> for ReviewView {
    fn from(review: &EnumerationReview) -> Self {
        Self {
            requested: review.requested.clone(),
            effective_windows: review.effective_windows.clone(),
            empty: review.empty,
            empty_message: review.empty_message.clone(),
            rate_limited_until: review.rate_limited_until,
            paused: review.paused.clone(),
            meetings: review.meetings.iter().map(MeetingView::from).collect(),
            item_failures: review
                .item_failures
                .iter()
                .map(ItemFailureView::from)
                .collect(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct SyncOutcome {
    pub requested: DateRange,
    pub effective_windows: Vec<DateRange>,
    pub empty: bool,
    pub empty_message: Option<String>,
    pub rate_limited_until: Option<DateTime<Utc>>,
    pub meetings: usize,
    pub files_ready: usize,
    pub downloads_completed: usize,
    pub downloads_reused: usize,
    pub already_manifested: usize,
    pub assets_enqueued: usize,
    pub manifested: usize,
    pub paused: Option<String>,
    pub failed_files: Vec<ItemFailureView>,
    pub core_processed: usize,
    pub core_verified: usize,
    pub core_manifested: usize,
    pub core_failed: usize,
    pub core_stopped: usize,
    pub staging_cleaned: usize,
    pub cancelled: bool,
}

/// A keychain-free snapshot for desktop progress polling. It reads only the
/// local SQLite cache, so a 2-second poll cannot hammer the OS keychain.
#[derive(Debug, Clone, Serialize)]
pub struct ProgressReport {
    pub counts: StatusCounts,
    pub jobs: Vec<JobView>,
    pub events: Vec<EventView>,
    pub failed_files: Vec<FailedFileView>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct CleanupReport {
    pub removed_orphaned_parts: Vec<String>,
    pub removed_manifested_files: Vec<String>,
    pub retained_active_parts: usize,
    pub protected_pending_files: usize,
    pub errors: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TestDestinationReport {
    pub id: String,
    pub kind: String,
    pub ok: bool,
    pub message: String,
}

/// The production service. Every operation constructs the same non-secret
/// configuration from the config file; tokens and destination credentials are
/// read from the OS keychain on demand.
#[derive(Debug)]
struct SyncRunLock {
    _file: std::fs::File,
}

pub struct ExporterService {
    config: RwLock<AppConfig>,
    config_path: PathBuf,
    backend: Arc<dyn SecretBackend>,
    resolver: Arc<dyn SecretResolver>,
    probe: Arc<dyn DiskProbe>,
    opener: Arc<dyn BrowserOpener>,
    connect_timeout: Duration,
    token_manager: StdMutex<Option<Arc<TokenManager>>>,
}

impl ExporterService {
    /// Builds the production service from the default config path, creating a
    /// zero-credential local destination config on first run.
    pub fn production() -> Result<Self> {
        Self::production_with_config_path(default_config_path())
    }

    pub fn production_with_config_path(path: PathBuf) -> Result<Self> {
        let (config, _) = AppConfig::load_or_create(&path)?;
        Self::new(
            config,
            path,
            Arc::new(OsKeychainBackend),
            Arc::new(OsKeychainResolver::new()),
            Arc::new(SystemDiskProbe),
            Arc::new(SystemBrowser),
        )
    }

    /// Test seam: inject the keychain backend, provider resolver, disk probe,
    /// and browser opener. Production uses the OS implementations above.
    pub fn new(
        mut config: AppConfig,
        config_path: PathBuf,
        backend: Arc<dyn SecretBackend>,
        resolver: Arc<dyn SecretResolver>,
        probe: Arc<dyn DiskProbe>,
        opener: Arc<dyn BrowserOpener>,
    ) -> Result<Self> {
        config.normalize()?;
        Ok(Self {
            config: RwLock::new(config),
            config_path,
            backend,
            resolver,
            probe,
            opener,
            connect_timeout: CALLBACK_TIMEOUT,
            token_manager: StdMutex::new(None),
        })
    }

    pub fn with_connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = timeout;
        self
    }

    pub fn config_path(&self) -> &Path {
        &self.config_path
    }

    /// Returns one consistent snapshot of the live configuration. The lock is
    /// never held across an await; callers that need several values use the
    /// same snapshot.
    fn config_snapshot(&self) -> AppConfig {
        self.config.read().expect("config lock poisoned").clone()
    }

    pub fn config_view(&self) -> ConfigView {
        self.config_snapshot().view(&self.config_path)
    }

    /// The active destination as currently configured, used by the shell to
    /// resolve local roots without duplicating config parsing.
    pub fn active_destination_config(&self) -> Result<DestinationConfig> {
        self.config_snapshot().active_destination().cloned()
    }

    fn open_db(&self) -> Result<ExporterDb> {
        let config = self.config_snapshot();
        ExporterDb::open(&config.exporter_db_path())
    }

    fn token_store(&self) -> KeychainTokenStore {
        let config = self.config_snapshot();
        KeychainTokenStore::with_backend(config.zoom_token_reference.clone(), self.backend.clone())
    }

    fn token_snapshot(&self) -> Option<TokenSnapshot> {
        let store = self.token_store();
        load_bundle(&store).ok().map(|bundle| TokenSnapshot {
            expires_at: bundle.expires_at,
            scope: bundle.scope,
            api_url: bundle.api_url,
        })
    }

    fn token_manager(&self) -> Result<Arc<TokenManager>> {
        let config = self.config_snapshot();
        let mut guard = self
            .token_manager
            .lock()
            .expect("token manager lock poisoned");
        if let Some(manager) = guard.as_ref() {
            return Ok(manager.clone());
        }
        let store = Arc::new(self.token_store());
        let manager = Arc::new(TokenManager::new(
            store,
            build_api_client()?,
            config.zoom_token_endpoint.clone(),
        )?);
        *guard = Some(manager.clone());
        Ok(manager)
    }

    fn invalidate_token_manager(&self) {
        if let Ok(mut guard) = self.token_manager.lock() {
            *guard = None;
        }
    }

    /// Holds the exporter's exclusive run lock for one sync. It lives in the
    /// exporter data directory and is deliberately separate from the core
    /// ledger's per-destination run lock, which `run_until_idle` acquires
    /// itself. The lock is released when the guard is dropped, including on
    /// error or panic.
    fn acquire_sync_lock(&self, config: &AppConfig) -> Result<SyncRunLock> {
        zoom_exporter_core::fs_security::create_private_dir(&config.data_dir)?;
        let path = config.data_dir.join("sync.lock");
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)?;
        file.try_lock_exclusive().map_err(|_| {
            ExporterError::Message(format!(
                "another sync is already running for {}",
                config.data_dir.display()
            ))
        })?;
        Ok(SyncRunLock { _file: file })
    }

    fn require_identity(&self, db: &ExporterDb) -> Result<ZoomIdentity> {
        db.load_identity()?.ok_or_else(|| {
            ExporterError::ReauthRequired(
                "no Zoom account is connected; run `connect` first".into(),
            )
        })
    }

    fn secret_present(&self, reference: &str) -> bool {
        self.backend
            .load(reference)
            .map(|value| value.is_some())
            .unwrap_or(false)
    }

    /// Non-secret status. It never reads a token value into the report; only
    /// expiry, scope, API URL, identity, reference names, and presence flags.
    pub fn status(&self) -> Result<StatusReport> {
        let config = self.config_snapshot();
        let db = self.open_db()?;
        let identity = db.load_identity()?;
        let token = self.token_snapshot();
        let jobs = match &identity {
            Some(identity) => db.download_jobs(&identity.account_id)?,
            None => Vec::new(),
        };
        let events = match &identity {
            Some(identity) => db.recent_events(&identity.account_id, 20)?,
            None => Vec::new(),
        };
        let failed_files = match &identity {
            Some(identity) => db.failed_files(&identity.account_id)?,
            None => Vec::new(),
        };
        let active_parts = match &identity {
            Some(identity) => db.active_part_paths(&identity.account_id)?.len(),
            None => 0,
        };
        let mut by_phase = BTreeMap::new();
        for job in &jobs {
            *by_phase.entry(job.phase.as_str().to_owned()).or_insert(0) += 1;
        }
        let counts = StatusCounts {
            total_jobs: jobs.len(),
            by_phase,
            active_parts,
            failed_files: failed_files.len(),
        };
        let connected = identity.is_some() && token.is_some();
        let connection_state = match (&identity, &token) {
            (Some(_), Some(_)) => "connected",
            (Some(_), None) => "reauth_required",
            (None, Some(_)) => "identity_missing",
            (None, None) => "not_connected",
        }
        .to_owned();
        let secret_references = vec![
            SecretReferenceView {
                reference: config.zoom_client_id_reference.clone(),
                present: self.secret_present(&config.zoom_client_id_reference),
            },
            SecretReferenceView {
                reference: config.zoom_token_reference.clone(),
                present: token.is_some(),
            },
            SecretReferenceView {
                reference: config.drive_client_id_reference.clone(),
                present: self.secret_present(&config.drive_client_id_reference),
            },
            SecretReferenceView {
                reference: config.drive_client_secret_reference.clone(),
                present: self.secret_present(&config.drive_client_secret_reference),
            },
            SecretReferenceView {
                reference: config.drive_refresh_token_reference.clone(),
                present: self.secret_present(&config.drive_refresh_token_reference),
            },
        ];
        let destination = config.active_destination().ok().map(DestinationView::from);
        Ok(StatusReport {
            version: crate::version().to_owned(),
            core_version: zoom_exporter_core::VERSION.to_owned(),
            config: config.view(&self.config_path),
            connected,
            connection_state,
            identity,
            zoom_token_expires_at: token.as_ref().map(|token| token.expires_at),
            zoom_token_scope: token.as_ref().and_then(|token| token.scope.clone()),
            zoom_api_url: token.map(|token| token.api_url),
            secret_references,
            destination,
            counts,
            recent_events: events.into_iter().map(EventView::from).collect(),
            failed_files: failed_files.into_iter().map(FailedFileView::from).collect(),
        })
    }

    /// Runs Authorization Code + PKCE with a loopback callback, stores the
    /// rotated bundle as one keychain value, fetches the non-secret identity,
    /// and records it in the exporter database.
    pub async fn connect(&self, client_id_override: Option<&str>) -> Result<ConnectReport> {
        let config = self.config_snapshot();
        let client_id = match client_id_override.map(str::trim).filter(|id| !id.is_empty()) {
            Some(client_id) => {
                self.backend
                    .store(&config.zoom_client_id_reference, client_id)?;
                client_id.to_owned()
            }
            None => self
                .backend
                .load(&config.zoom_client_id_reference)?
                .ok_or_else(|| {
                    ExporterError::Keychain(format!(
                        "Zoom public client ID is not stored under keychain reference '{}'; enter it through the secret form or pass --client-id",
                        config.zoom_client_id_reference
                    ))
                })?,
        };
        let http = build_api_client()?;
        let endpoints = OAuthEndpoints {
            authorize_url: config.zoom_authorize_url.clone(),
            token_url: config.zoom_token_endpoint.clone(),
        };
        let flow = OAuthFlow::new(
            client_id.clone(),
            endpoints,
            http.clone(),
            self.opener.clone(),
        )
        .with_timeout(self.connect_timeout);
        let store = self.token_store();
        let bundle: TokenBundle = flow.authorize_and_store(&store).await?;
        self.invalidate_token_manager();
        let identity = fetch_identity(&http, &bundle.api_url, &bundle.access_token).await?;
        let db = self.open_db()?;
        db.upsert_identity(&identity, &config.zoom_token_reference)?;
        Ok(ConnectReport {
            identity,
            token_reference: config.zoom_token_reference.clone(),
            expires_at: bundle.expires_at,
            scope: bundle.scope,
            api_url: bundle.api_url,
        })
    }

    /// Enumerates the authenticated user's recordings and returns a redacted
    /// review view. The signed download URLs stay inside the engine; the view
    /// only says whether Zoom supplied one. Listing does not touch destination
    /// credentials, so a review is available before a destination is set up.
    pub async fn enumerate(&self, range: DateRange) -> Result<ReviewView> {
        let db = self.open_db()?;
        let identity = self.require_identity(&db)?;
        let tokens = self.token_manager()?;
        let api = ZoomApi::with_default_client(tokens, RetryPolicy::default())?;
        let review = EnumerationEngine::new(&api, &db)
            .run(&identity.account_id, range)
            .await?;
        Ok(ReviewView::from(&review))
    }

    /// Enumerates and syncs. The local-folder destination root is wired into the
    /// engine so the disk preflight can require two copies when staging and the
    /// destination share a volume. Cloud destinations pass `None`.
    pub async fn sync(
        &self,
        range: DateRange,
        control: Arc<dyn SyncControl>,
    ) -> Result<SyncOutcome> {
        let config = self.config_snapshot();
        let _sync_lock = self.acquire_sync_lock(&config)?;
        let db = self.open_db()?;
        let identity = self.require_identity(&db)?;
        let tokens = self.token_manager()?;
        let api = ZoomApi::with_default_client(tokens.clone(), RetryPolicy::default())?;
        // Resolve the destination before enumeration so a missing destination
        // secret fails the run before any Zoom API request is made.
        let destination = config.active_destination()?.clone();
        let provider = destination_provider_with_resolver(&destination, self.resolver.as_ref())
            .map_err(|error| augment_drive_error(&destination, error, &config))?;
        let review = EnumerationEngine::new(&api, &db)
            .with_control(control.clone())
            .run(&identity.account_id, range.clone())
            .await?;
        let ledger = Arc::new(Ledger::open(config.core_ledger_path())?);
        let downloader = Downloader::new(tokens)?.with_control(control.clone());
        zoom_exporter_core::fs_security::create_private_dir(&config.staging_root())?;
        let destination_root = local_destination_root(&destination);
        let engine = SyncEngine::new(
            &db,
            ledger,
            provider,
            destination.clone(),
            &api,
            &downloader,
            self.probe.as_ref(),
            config.staging_root(),
            destination_root,
        )
        .with_control(control);
        let report = engine.sync_review(&identity.account_id, &review).await?;
        let fully_successful = report.paused.is_none()
            && report.failed_files.is_empty()
            && review.item_failures.is_empty()
            && review.rate_limited_until.is_none()
            && report.core.failed == 0
            && report.core.stopped == 0;
        let staging_cleaned = if fully_successful {
            self.cleanup_manifested_files(&db, Some(&identity.account_id))
                .await
                .map(|(removed, _)| removed.len())
                .unwrap_or(0)
        } else {
            0
        };
        let cancelled = report.paused.as_deref() == Some("sync cancelled by user");
        Ok(SyncOutcome {
            requested: review.requested.clone(),
            effective_windows: review.effective_windows.clone(),
            empty: review.empty,
            empty_message: review.empty_message.clone(),
            rate_limited_until: review.rate_limited_until,
            meetings: report.meetings,
            files_ready: report.files_ready,
            downloads_completed: report.downloads_completed,
            downloads_reused: report.downloads_reused,
            already_manifested: report.already_manifested,
            assets_enqueued: report.assets_enqueued,
            manifested: report.manifested,
            paused: report.paused,
            failed_files: review
                .item_failures
                .iter()
                .chain(report.failed_files.iter())
                .map(ItemFailureView::from)
                .collect(),
            core_processed: report.core.processed,
            core_verified: report.core.verified,
            core_manifested: report.core.manifested,
            core_failed: report.core.failed,
            core_stopped: report.core.stopped,
            staging_cleaned,
            cancelled,
        })
    }

    /// Builds the configured provider through the shared factory and runs its
    /// temporary write/read/delete probe. Google Drive errors always include the
    /// manual refresh-token setup instructions because this MVP does not run a
    /// browser OAuth flow for Drive.
    pub async fn test_destination(&self, id: Option<&str>) -> Result<TestDestinationReport> {
        let config = self.config_snapshot();
        let destination = config.destination(id)?.clone();
        let provider = destination_provider_with_resolver(&destination, self.resolver.as_ref())
            .map_err(|error| augment_drive_error(&destination, error, &config))?;
        let report = provider.test_connection().await.map_err(|error| {
            let error = ExporterError::Message(format!("destination test failed: {error}"));
            augment_drive_error(&destination, error, &config)
        })?;
        Ok(TestDestinationReport {
            id: destination.id,
            kind: destination.kind,
            ok: report.ok,
            message: report.message,
        })
    }

    /// Deletes only the Zoom OAuth bundle. The public client ID, the exporter
    /// database identity, and all Google Drive credential entries remain.
    pub fn logout(&self) -> Result<LogoutReport> {
        let config = self.config_snapshot();
        self.backend.delete(&config.zoom_token_reference)?;
        self.invalidate_token_manager();
        Ok(LogoutReport {
            token_reference: config.zoom_token_reference.clone(),
            removed: true,
        })
    }

    /// Stores one non-empty secret value under a `service/account` reference.
    /// The value is never included in the returned report.
    pub fn set_secret(&self, reference: &str, value: &str) -> Result<SecretStoredReport> {
        let reference = reference.trim();
        crate::keychain::parse_reference(reference)?;
        if value.is_empty() {
            return Err(ExporterError::Message(format!(
                "secret value for reference '{reference}' is empty"
            )));
        }
        self.backend.store(reference, value)?;
        if reference == self.config_snapshot().zoom_token_reference {
            self.invalidate_token_manager();
        }
        Ok(SecretStoredReport {
            reference: reference.to_owned(),
            stored: true,
        })
    }

    /// Adds or replaces a destination in the config file. The config contains
    /// only `$secret` placeholders; a caller must not pass resolved values.
    pub fn save_destination(
        &self,
        destination: DestinationConfig,
        make_active: bool,
    ) -> Result<ConfigView> {
        let mut guard = self.config.write().expect("config lock poisoned");
        let mut updated = guard.clone();
        updated.upsert_destination(destination, make_active)?;
        updated.save(&self.config_path)?;
        *guard = updated.clone();
        Ok(updated.view(&self.config_path))
    }

    pub fn jobs(&self) -> Result<Vec<JobView>> {
        let db = self.open_db()?;
        let Some(identity) = db.load_identity()? else {
            return Ok(Vec::new());
        };
        Ok(db
            .download_jobs(&identity.account_id)?
            .into_iter()
            .map(JobView::from)
            .collect())
    }

    /// Lightweight status for UI polling: counts, jobs, events, and failures
    /// from the local database. It never reads the OS keychain.
    pub fn progress(&self) -> Result<ProgressReport> {
        let db = self.open_db()?;
        let identity = db.load_identity()?;
        let (jobs, events, failed_files, active_parts) = match &identity {
            Some(identity) => (
                db.download_jobs(&identity.account_id)?,
                db.recent_events(&identity.account_id, 20)?,
                db.failed_files(&identity.account_id)?,
                db.active_part_paths(&identity.account_id)?.len(),
            ),
            None => (Vec::new(), Vec::new(), Vec::new(), 0),
        };
        let mut by_phase = BTreeMap::new();
        for job in &jobs {
            *by_phase.entry(job.phase.as_str().to_owned()).or_insert(0) += 1;
        }
        let counts = StatusCounts {
            total_jobs: jobs.len(),
            by_phase,
            active_parts,
            failed_files: failed_files.len(),
        };
        Ok(ProgressReport {
            counts,
            jobs: jobs.into_iter().map(JobView::from).collect(),
            events: events.into_iter().map(EventView::from).collect(),
            failed_files: failed_files.into_iter().map(FailedFileView::from).collect(),
        })
    }

    pub fn events(&self, limit: usize) -> Result<Vec<EventView>> {
        let db = self.open_db()?;
        let Some(identity) = db.load_identity()? else {
            return Ok(Vec::new());
        };
        Ok(db
            .recent_events(&identity.account_id, limit)?
            .into_iter()
            .map(EventView::from)
            .collect())
    }

    /// Startup and explicit cleanup. Removes orphaned `.part` files that are not
    /// referenced by an active download job, and final staging files whose
    /// exporter record is `manifested` and that no pending job still references.
    /// Failed, paused, downloaded, and core-queued staging is retained for retry.
    pub async fn cleanup(&self) -> Result<CleanupReport> {
        let config = self.config_snapshot();
        let db = self.open_db()?;
        let identity = db.load_identity()?;
        let active: HashSet<PathBuf> = match &identity {
            Some(identity) => db
                .active_part_paths(&identity.account_id)?
                .into_iter()
                .collect(),
            None => HashSet::new(),
        };
        let mut report = CleanupReport {
            retained_active_parts: active.len(),
            ..CleanupReport::default()
        };
        match cleanup_orphaned_parts(&config.staging_root(), &active).await {
            Ok(removed) => {
                report.removed_orphaned_parts = removed
                    .iter()
                    .map(|path| path.display().to_string())
                    .collect();
            }
            Err(error) => report.errors.push(error.to_string()),
        }
        match self
            .cleanup_manifested_files(
                &db,
                identity
                    .as_ref()
                    .map(|identity| identity.account_id.as_str()),
            )
            .await
        {
            Ok((removed, protected)) => {
                report.removed_manifested_files = removed
                    .iter()
                    .map(|path| path.display().to_string())
                    .collect();
                report.protected_pending_files = protected;
            }
            Err(error) => report.errors.push(error.to_string()),
        }
        Ok(report)
    }

    async fn cleanup_manifested_files(
        &self,
        db: &ExporterDb,
        account_id: Option<&str>,
    ) -> Result<(Vec<PathBuf>, usize)> {
        let Some(account_id) = account_id else {
            return Ok((Vec::new(), 0));
        };
        let jobs = db.download_jobs(account_id)?;
        let mut protected: HashSet<PathBuf> =
            db.active_part_paths(account_id)?.into_iter().collect();
        for job in &jobs {
            if job.phase != DownloadPhase::Manifested {
                if let Some(path) = &job.staging_path {
                    protected.insert(path.clone());
                }
            }
        }
        let protected_count = protected.len();
        let mut removed = Vec::new();
        for job in jobs {
            if job.phase != DownloadPhase::Manifested {
                continue;
            }
            let Some(path) = job.staging_path else {
                continue;
            };
            if path.extension().and_then(|value| value.to_str()) == Some("part") {
                // Orphan cleanup owns `.part` files and already keeps active ones.
                continue;
            }
            if protected.contains(&path) {
                continue;
            }
            if tokio::fs::try_exists(&path).await.unwrap_or(false) {
                tokio::fs::remove_file(&path).await?;
                removed.push(path);
            }
        }
        Ok((removed, protected_count))
    }
}

/// Parses the CLI/UI date range. Dates are calendar dates in UTC, matching the
/// Zoom recording-list query parameters.
pub fn date_range_from_strings(start: &str, end: &str) -> Result<DateRange> {
    let start = NaiveDate::parse_from_str(start, "%Y-%m-%d").map_err(|error| {
        ExporterError::InvalidDateRange(format!("invalid start date '{start}': {error}"))
    })?;
    let end = NaiveDate::parse_from_str(end, "%Y-%m-%d").map_err(|error| {
        ExporterError::InvalidDateRange(format!("invalid end date '{end}': {error}"))
    })?;
    DateRange::new(start, end)
}

/// The default review window: the last 12 months ending today in UTC.
pub fn default_date_range() -> Result<DateRange> {
    DateRange::last_months(Utc::now().date_naive(), 12)
}

/// Adds explicit Google Drive setup instructions to provider errors. This MVP
/// uses an out-of-band refresh token; it does not run a Drive browser flow.
fn augment_drive_error(
    destination: &DestinationConfig,
    error: ExporterError,
    config: &AppConfig,
) -> ExporterError {
    if destination.kind != "google_drive" {
        return error;
    }
    let text = redacted_error_text(&error);
    let guidance = format!(
        "Google Drive credentials are supplied out-of-band in this MVP: create a Google Cloud Desktop OAuth client, enable the Drive API, authorize the Drive scope, obtain a refresh token, and store the client ID, client secret, and refresh token under the keychain references shown above (default refresh-token reference '{}'). See README 'Google Drive destination setup'. A browser-based Drive OAuth flow is post-MVP.",
        config.drive_refresh_token_reference
    );
    if text.contains("Google Drive credentials are supplied out-of-band") {
        error
    } else {
        ExporterError::Message(format!("{text}. {guidance}"))
    }
}

/// A convenience constructor for tests and embedders that want the default
/// local destination without touching the real OS keychain.
pub fn local_only_config(data_dir: PathBuf, destination_root: PathBuf) -> Result<AppConfig> {
    let mut config = AppConfig {
        data_dir: data_dir.clone(),
        staging_root: Some(data_dir.join("staging")),
        exporter_db_path: Some(data_dir.join("exporter.sqlite3")),
        core_ledger_path: Some(data_dir.join("core-ledger.sqlite3")),
        ..AppConfig::default()
    };
    config.destinations = vec![crate::config::local_destination(
        crate::config::DEFAULT_LOCAL_DESTINATION_ID,
        crate::config::DEFAULT_LOCAL_DESTINATION_NAME,
        &destination_root,
    )?];
    config.active_destination = crate::config::DEFAULT_LOCAL_DESTINATION_ID.to_owned();
    config.normalize()?;
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory_secret::MemorySecretBackend;
    use crate::provider::{
        GOOGLE_DRIVE_CLIENT_ID_REFERENCE, GOOGLE_DRIVE_CLIENT_SECRET_REFERENCE,
        GOOGLE_DRIVE_REFRESH_TOKEN_REFERENCE,
    };
    use std::sync::Mutex;
    use zoom_exporter_core::db::DownloadJobUpdate;
    use zoom_exporter_core::oauth::TokenBundle;
    use zoom_exporter_core::test_server::{TestResponse, TestServer};

    struct NoopBrowser;

    impl BrowserOpener for NoopBrowser {
        fn open(&self, _url: &str) -> Result<()> {
            Ok(())
        }
    }

    struct CallbackBrowser {
        http: reqwest::Client,
        opened: Mutex<Vec<String>>,
    }

    impl BrowserOpener for CallbackBrowser {
        fn open(&self, url: &str) -> Result<()> {
            self.opened
                .lock()
                .expect("opened URLs poisoned")
                .push(url.to_owned());
            let parsed = url::Url::parse(url)?;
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

    fn bundle(api_url: &str) -> TokenBundle {
        TokenBundle {
            client_id: "client-1".into(),
            access_token: "access-secret-1".into(),
            refresh_token: "refresh-secret-1".into(),
            expires_at: Utc::now() + chrono::Duration::hours(1),
            scope: Some("recording:read".into()),
            token_type: Some("bearer".into()),
            api_url: api_url.trim_end_matches('/').to_owned(),
        }
    }

    fn seed_identity(db_path: &Path) {
        let db = ExporterDb::open(db_path).expect("exporter db opens");
        db.upsert_identity(
            &ZoomIdentity {
                zoom_user_id: "user-1".into(),
                account_id: "account-1".into(),
                display_name: Some("Ada Lovelace".into()),
                email: Some("ada@example.com".into()),
            },
            "zoom-cloud-exporter/zoom-oauth",
        )
        .expect("identity stores");
    }

    fn seed_job(
        db_path: &Path,
        meeting_uuid: &str,
        zoom_file_id: &str,
        phase: DownloadPhase,
        staging_path: Option<&Path>,
    ) {
        let db = ExporterDb::open(db_path).expect("exporter db opens");
        db.upsert_download_job(&DownloadJobUpdate {
            account_id: "account-1",
            meeting_uuid,
            zoom_file_id,
            destination_id: "local-primary",
            phase,
            staging_path,
            expected_size: Some(4096),
            bytes_downloaded: Some(0),
            sha256: None,
            asset_id: None,
            fingerprint: None,
            etag: None,
            last_modified: None,
            failure_reason: None,
        })
        .expect("download job stores");
    }

    fn config_with_active_drive(data_dir: PathBuf, destination_root: PathBuf) -> AppConfig {
        let mut config = local_only_config(data_dir, destination_root).expect("config builds");
        config.destinations.push(
            serde_json::from_value(serde_json::json!({
                "id": "drive-primary",
                "name": "Google Drive",
                "kind": "google_drive",
                "concurrency": 1,
                "config": {
                    "client_id": { "$secret": GOOGLE_DRIVE_CLIENT_ID_REFERENCE },
                    "client_secret": { "$secret": GOOGLE_DRIVE_CLIENT_SECRET_REFERENCE },
                    "refresh_token": { "$secret": GOOGLE_DRIVE_REFRESH_TOKEN_REFERENCE },
                    "root_folder_id": "folder-123"
                }
            }))
            .expect("Drive config deserializes"),
        );
        config.active_destination = "drive-primary".into();
        config.normalize().expect("config normalizes");
        config
    }

    #[test]
    fn status_uses_references_and_never_token_values() {
        let temp = tempfile::tempdir().expect("temp dir");
        let data_dir = temp.path().join("data");
        let config = local_only_config(data_dir.clone(), temp.path().join("exports"))
            .expect("config builds");
        let backend = Arc::new(MemorySecretBackend::new());
        backend.put(
            zoom_exporter_core::oauth::DEFAULT_KEYCHAIN_REFERENCE,
            &serde_json::to_string(&bundle("https://api.zoom.us")).expect("bundle serializes"),
        );
        backend.put(GOOGLE_DRIVE_CLIENT_ID_REFERENCE, "drive-client-id-secret");
        backend.put(
            GOOGLE_DRIVE_CLIENT_SECRET_REFERENCE,
            "drive-client-secret-secret",
        );
        backend.put(GOOGLE_DRIVE_REFRESH_TOKEN_REFERENCE, "drive-refresh-secret");
        seed_identity(&config.exporter_db_path());
        let service = ExporterService::new(
            config,
            temp.path().join("config.json"),
            backend.clone(),
            backend.clone(),
            Arc::new(SystemDiskProbe),
            Arc::new(NoopBrowser),
        )
        .expect("service builds");
        let report = service.status().expect("status succeeds");
        assert!(report.connected);
        assert_eq!(report.connection_state, "connected");
        assert_eq!(report.identity.as_ref().unwrap().zoom_user_id, "user-1");
        assert!(report
            .secret_references
            .iter()
            .any(
                |reference| reference.reference == GOOGLE_DRIVE_REFRESH_TOKEN_REFERENCE
                    && reference.present
            ));
        let text = serde_json::to_string(&report).expect("status serializes");
        assert!(text.contains(GOOGLE_DRIVE_REFRESH_TOKEN_REFERENCE));
        assert!(!text.contains("access-secret-1"));
        assert!(!text.contains("refresh-secret-1"));
        assert!(!text.contains("drive-client-id-secret"));
        assert!(!text.contains("drive-client-secret-secret"));
        assert!(!text.contains("drive-refresh-secret"));
    }

    #[test]
    fn status_reports_reauth_required_when_identity_exists_without_tokens() {
        let temp = tempfile::tempdir().expect("temp dir");
        let data_dir = temp.path().join("data");
        let config = local_only_config(data_dir.clone(), temp.path().join("exports"))
            .expect("config builds");
        seed_identity(&config.exporter_db_path());
        let backend = Arc::new(MemorySecretBackend::new());
        let service = ExporterService::new(
            config,
            temp.path().join("config.json"),
            backend.clone(),
            backend.clone(),
            Arc::new(SystemDiskProbe),
            Arc::new(NoopBrowser),
        )
        .expect("service builds");
        let report = service.status().expect("status succeeds");
        assert!(!report.connected);
        assert_eq!(report.connection_state, "reauth_required");
        assert!(report.zoom_token_expires_at.is_none());
    }

    #[test]
    fn sync_run_lock_is_exclusive_and_released_on_drop() {
        let temp = tempfile::tempdir().expect("temp dir");
        let config = local_only_config(temp.path().join("data"), temp.path().join("exports"))
            .expect("config builds");
        let backend = Arc::new(MemorySecretBackend::new());
        let service = ExporterService::new(
            config.clone(),
            temp.path().join("config.json"),
            backend.clone(),
            backend,
            Arc::new(SystemDiskProbe),
            Arc::new(NoopBrowser),
        )
        .expect("service builds");
        let first = service.acquire_sync_lock(&config).expect("first lock");
        let ledger = Ledger::open(config.core_ledger_path()).expect("core ledger opens");
        assert_ne!(
            config.data_dir.join("sync.lock"),
            ledger
                .run_lock_path(&config.active_destination)
                .expect("file ledger has a run lock path")
        );
        let core_lock = ledger
            .acquire_run_lock(&config.active_destination)
            .expect("core run lock is independent of the exporter lock");
        let error = service
            .acquire_sync_lock(&config)
            .expect_err("second lock is rejected");
        assert!(error
            .to_string()
            .contains("another sync is already running"));
        drop(first);
        drop(core_lock);
        let _second = service.acquire_sync_lock(&config).expect("lock released");
    }

    #[test]
    fn token_manager_is_shared_across_service_calls() {
        let temp = tempfile::tempdir().expect("temp dir");
        let config = local_only_config(temp.path().join("data"), temp.path().join("exports"))
            .expect("config builds");
        let backend = Arc::new(MemorySecretBackend::new());
        backend.put(
            zoom_exporter_core::oauth::DEFAULT_KEYCHAIN_REFERENCE,
            &serde_json::to_string(&bundle("https://api.zoom.us")).expect("bundle serializes"),
        );
        let service = ExporterService::new(
            config,
            temp.path().join("config.json"),
            backend.clone(),
            backend,
            Arc::new(SystemDiskProbe),
            Arc::new(NoopBrowser),
        )
        .expect("service builds");
        let first = service.token_manager().expect("first manager");
        let second = service.token_manager().expect("second manager");
        assert!(Arc::ptr_eq(&first, &second));
    }

    #[test]
    fn set_secret_requires_the_exporter_keychain_namespace() {
        let temp = tempfile::tempdir().expect("temp dir");
        let config = local_only_config(temp.path().join("data"), temp.path().join("exports"))
            .expect("config builds");
        let backend = Arc::new(MemorySecretBackend::new());
        let service = ExporterService::new(
            config,
            temp.path().join("config.json"),
            backend.clone(),
            backend,
            Arc::new(SystemDiskProbe),
            Arc::new(NoopBrowser),
        )
        .expect("service builds");
        let error = service
            .set_secret("ZoomLocalUploader/zoom-oauth", "value")
            .expect_err("foreign namespace is rejected");
        assert!(error.to_string().contains("zoom-cloud-exporter/"));
        let stored = service
            .set_secret("zoom-cloud-exporter/zoom-oauth", "value")
            .expect("exporter namespace is stored");
        assert!(stored.stored);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn connect_stores_one_bundle_and_records_the_non_secret_identity() {
        let temp = tempfile::tempdir().expect("temp dir");
        let data_dir = temp.path().join("data");
        let config =
            local_only_config(data_dir, temp.path().join("exports")).expect("config builds");
        let identity_server = TestServer::start(vec![TestResponse::json(
            200,
            &serde_json::json!({
                "id": "user-1",
                "account_id": "account-1",
                "display_name": "Ada Lovelace",
                "email": "ada@example.com"
            }),
        )])
        .await;
        let identity_api_url = identity_server.base_url();
        let server = TestServer::start(vec![TestResponse::json(
            200,
            &serde_json::json!({
                "access_token": "access-secret-1",
                "refresh_token": "refresh-secret-1",
                "expires_in": 3600,
                "scope": "user:read:user cloud_recording:read:list_user_recordings cloud_recording:read:list_recording_files",
                "token_type": "bearer",
                "api_url": identity_api_url
            }),
        )])
        .await;
        let mut config = config;
        config.zoom_authorize_url = format!("{}/oauth/authorize", server.base_url());
        config.zoom_token_endpoint = format!("{}/oauth/token", server.base_url());
        let backend = Arc::new(MemorySecretBackend::new());
        backend.put(
            zoom_exporter_core::oauth::DEFAULT_KEYCHAIN_REFERENCE,
            "placeholder",
        );
        // Remove the placeholder so the flow is the only bundle writer.
        backend
            .delete(zoom_exporter_core::oauth::DEFAULT_KEYCHAIN_REFERENCE)
            .expect("placeholder removed");
        let opener = Arc::new(CallbackBrowser {
            http: reqwest::Client::new(),
            opened: Mutex::new(Vec::new()),
        });
        let service = ExporterService::new(
            config.clone(),
            temp.path().join("config.json"),
            backend.clone(),
            backend.clone(),
            Arc::new(SystemDiskProbe),
            opener.clone(),
        )
        .expect("service builds")
        .with_connect_timeout(Duration::from_secs(3));
        let report = service
            .connect(Some("client-1"))
            .await
            .expect("connect succeeds");
        assert_eq!(report.identity.zoom_user_id, "user-1");
        assert_eq!(report.token_reference, "zoom-cloud-exporter/zoom-oauth");
        assert!(backend
            .get(zoom_exporter_core::oauth::DEFAULT_KEYCHAIN_REFERENCE)
            .is_some());
        assert_eq!(
            backend
                .writes()
                .iter()
                .filter(
                    |reference| *reference == zoom_exporter_core::oauth::DEFAULT_KEYCHAIN_REFERENCE
                )
                .count(),
            1,
            "the token bundle must be written once"
        );
        let db = ExporterDb::open(&config.exporter_db_path()).expect("exporter db opens");
        assert_eq!(
            db.load_identity()
                .expect("identity loads")
                .unwrap()
                .zoom_user_id,
            "user-1"
        );
        let text = serde_json::to_string(&report).expect("connect report serializes");
        assert!(!text.contains("access-secret-1"));
        assert!(!text.contains("refresh-secret-1"));
        assert!(text.contains("zoom-cloud-exporter/zoom-oauth"));
        assert!(!opener.opened.lock().expect("opened URLs").is_empty());
        server.shutdown().await;
        identity_server.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn partial_enumeration_keeps_staging_and_reports_item_failures() {
        let temp = tempfile::tempdir().expect("temp dir");
        let destination_root = temp.path().join("exports");
        let data_dir = temp.path().join("data");
        let config = local_only_config(data_dir.clone(), destination_root).expect("config builds");
        seed_identity(&config.exporter_db_path());
        let staging = config.staging_root();
        std::fs::create_dir_all(&staging).expect("staging exists");
        let manifested = staging.join("already-manifested.mp4");
        std::fs::write(&manifested, b"payload").expect("staging fixture");
        seed_job(
            &config.exporter_db_path(),
            "meeting-partial",
            "file-manifested",
            DownloadPhase::Manifested,
            Some(&manifested),
        );

        let server = TestServer::start(vec![
            TestResponse::json(
                200,
                &serde_json::json!({
                    "meetings": [{
                        "uuid": "meeting-partial",
                        "id": 123456789,
                        "topic": "Partial meeting",
                        "start_time": "2024-01-15T10:00:00Z",
                        "duration": 30,
                        "total_size": 1024,
                        "recording_count": 1
                    }],
                    "total_records": 1
                }),
            ),
            TestResponse::new(403, b"forbidden".to_vec()),
        ])
        .await;
        let backend = Arc::new(MemorySecretBackend::new());
        backend.put(
            zoom_exporter_core::oauth::DEFAULT_KEYCHAIN_REFERENCE,
            &serde_json::to_string(&bundle(&server.base_url())).expect("bundle serializes"),
        );
        let service = ExporterService::new(
            config,
            temp.path().join("config.json"),
            backend.clone(),
            backend,
            Arc::new(SystemDiskProbe),
            Arc::new(NoopBrowser),
        )
        .expect("service builds");
        let range = date_range_from_strings("2024-01-01", "2024-01-31").expect("range");
        let outcome = service
            .sync(range, Arc::new(zoom_exporter_core::sync::NoopSyncControl))
            .await
            .expect("partial sync completes");
        assert_eq!(outcome.failed_files.len(), 1);
        assert!(outcome.failed_files[0].reason.contains("403"));
        assert_eq!(outcome.staging_cleaned, 0);
        assert!(
            manifested.exists(),
            "partial results must not auto-clean manifested staging"
        );
        server.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cleanup_keeps_active_parts_and_removes_only_manifested_staging() {
        let temp = tempfile::tempdir().expect("temp dir");
        let data_dir = temp.path().join("data");
        let config = local_only_config(data_dir.clone(), temp.path().join("exports"))
            .expect("config builds");
        let staging = config.staging_root();
        std::fs::create_dir_all(&staging).expect("staging exists");
        seed_identity(&config.exporter_db_path());

        let active_part = staging.join("active.part");
        let failed_part = staging.join("failed.part");
        let orphan_part = staging.join("orphan.part");
        let manifested_file = staging.join("manifested.mp4");
        let pending_file = staging.join("pending.mp4");
        for path in [
            &active_part,
            &failed_part,
            &orphan_part,
            &manifested_file,
            &pending_file,
        ] {
            std::fs::write(path, b"data").expect("fixture writes");
        }
        seed_job(
            &config.exporter_db_path(),
            "meeting-1",
            "file-active",
            DownloadPhase::Downloading,
            Some(&active_part),
        );
        seed_job(
            &config.exporter_db_path(),
            "meeting-2",
            "file-failed",
            DownloadPhase::Failed,
            Some(&failed_part),
        );
        seed_job(
            &config.exporter_db_path(),
            "meeting-3",
            "file-manifested",
            DownloadPhase::Manifested,
            Some(&manifested_file),
        );
        seed_job(
            &config.exporter_db_path(),
            "meeting-4",
            "file-pending",
            DownloadPhase::CoreQueued,
            Some(&pending_file),
        );

        let backend = Arc::new(MemorySecretBackend::new());
        let service = ExporterService::new(
            config,
            temp.path().join("config.json"),
            backend.clone(),
            backend,
            Arc::new(SystemDiskProbe),
            Arc::new(NoopBrowser),
        )
        .expect("service builds");
        let report = service.cleanup().await.expect("cleanup succeeds");
        assert!(active_part.exists(), "active .part must be kept");
        assert!(failed_part.exists(), "failed retry staging must be kept");
        assert!(pending_file.exists(), "core-queued staging must be kept");
        assert!(!orphan_part.exists(), "orphan .part must be removed");
        assert!(
            !manifested_file.exists(),
            "manifested staging must be removed"
        );
        assert_eq!(report.retained_active_parts, 2);
        assert!(report.errors.is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn local_destination_test_connection_is_zero_credential() {
        let temp = tempfile::tempdir().expect("temp dir");
        let destination_root = temp.path().join("exports");
        let data_dir = temp.path().join("data");
        let config = local_only_config(data_dir, destination_root.clone()).expect("config builds");
        let backend = Arc::new(MemorySecretBackend::new());
        let service = ExporterService::new(
            config,
            temp.path().join("config.json"),
            backend.clone(),
            backend,
            Arc::new(SystemDiskProbe),
            Arc::new(NoopBrowser),
        )
        .expect("service builds");
        let report = service
            .test_destination(None)
            .await
            .expect("local destination probe succeeds");
        assert!(report.ok);
        assert_eq!(report.kind, "local");
        assert!(destination_root.exists());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn saved_destination_is_visible_to_config_status_and_test_destination() {
        let temp = tempfile::tempdir().expect("temp dir");
        let data_dir = temp.path().join("data");
        let first_root = temp.path().join("exports-first");
        let second_root = temp.path().join("exports-second");
        let config = local_only_config(data_dir, first_root).expect("config builds");
        let backend = Arc::new(MemorySecretBackend::new());
        let service = ExporterService::new(
            config,
            temp.path().join("config.json"),
            backend.clone(),
            backend,
            Arc::new(SystemDiskProbe),
            Arc::new(NoopBrowser),
        )
        .expect("service builds");

        let destination =
            crate::config::local_destination("local-second", "Second local folder", &second_root)
                .expect("destination builds");
        let saved = service
            .save_destination(destination, true)
            .expect("destination saves");
        assert_eq!(saved.active_destination, "local-second");

        let config = service.config_view();
        assert_eq!(config.active_destination, "local-second");
        assert!(config
            .destinations
            .iter()
            .any(|destination| destination.id == "local-second"));

        let status = service.status().expect("status succeeds");
        assert_eq!(
            status
                .destination
                .as_ref()
                .map(|destination| destination.id.as_str()),
            Some("local-second")
        );
        assert_eq!(status.config.active_destination, "local-second");

        let report = service
            .test_destination(None)
            .await
            .expect("local destination test succeeds");
        assert_eq!(report.id, "local-second");
        assert!(report.ok);
        assert!(second_root.exists());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn drive_missing_refresh_token_error_explains_manual_setup() {
        let temp = tempfile::tempdir().expect("temp dir");
        let data_dir = temp.path().join("data");
        let mut config =
            local_only_config(data_dir, temp.path().join("exports")).expect("config builds");
        config.destinations.push(
            serde_json::from_value(serde_json::json!({
                "id": "drive-primary",
                "name": "Google Drive",
                "kind": "google_drive",
                "concurrency": 1,
                "config": {
                    "client_id": { "$secret": GOOGLE_DRIVE_CLIENT_ID_REFERENCE },
                    "client_secret": { "$secret": GOOGLE_DRIVE_CLIENT_SECRET_REFERENCE },
                    "refresh_token": { "$secret": GOOGLE_DRIVE_REFRESH_TOKEN_REFERENCE },
                    "root_folder_id": "folder-123"
                }
            }))
            .expect("Drive config deserializes"),
        );
        config.active_destination = "drive-primary".into();
        config.normalize().expect("config normalizes");
        let backend = Arc::new(MemorySecretBackend::new());
        backend.put(GOOGLE_DRIVE_CLIENT_ID_REFERENCE, "drive-client-id");
        backend.put(GOOGLE_DRIVE_CLIENT_SECRET_REFERENCE, "drive-client-secret");
        let service = ExporterService::new(
            config,
            temp.path().join("config.json"),
            backend.clone(),
            backend,
            Arc::new(SystemDiskProbe),
            Arc::new(NoopBrowser),
        )
        .expect("service builds");
        let error = service
            .test_destination(None)
            .await
            .expect_err("missing refresh token must fail");
        let text = error.to_string();
        assert!(text.contains(GOOGLE_DRIVE_REFRESH_TOKEN_REFERENCE));
        assert!(text.contains("refresh token"));
        assert!(text.contains("out-of-band"));
        assert!(text.contains("README"));
        assert!(!text.contains("drive-client-id"));
        assert!(!text.contains("drive-client-secret"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn enumerate_succeeds_without_destination_secrets() {
        let temp = tempfile::tempdir().expect("temp dir");
        let config =
            config_with_active_drive(temp.path().join("data"), temp.path().join("exports"));
        seed_identity(&config.exporter_db_path());
        let server = TestServer::start(vec![TestResponse::json(
            200,
            &serde_json::json!({
                "page_count": 0,
                "page_size": 300,
                "total_records": 0,
                "meetings": []
            }),
        )])
        .await;
        let backend = Arc::new(MemorySecretBackend::new());
        backend.put(
            zoom_exporter_core::oauth::DEFAULT_KEYCHAIN_REFERENCE,
            &serde_json::to_string(&bundle(&server.base_url())).expect("bundle serializes"),
        );
        // Deliberately leave every Google Drive secret unset.
        let service = ExporterService::new(
            config,
            temp.path().join("config.json"),
            backend.clone(),
            backend,
            Arc::new(SystemDiskProbe),
            Arc::new(NoopBrowser),
        )
        .expect("service builds");
        let range = date_range_from_strings("2024-01-01", "2024-01-31").expect("range");
        let review = service
            .enumerate(range)
            .await
            .expect("enumeration does not require destination secrets");
        assert!(review.empty);
        assert_eq!(review.effective_windows.len(), 1);
        assert_eq!(
            server.requests().len(),
            1,
            "enumeration should have queried Zoom once"
        );
        server.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn sync_fails_fast_on_missing_destination_secret_without_zoom_requests() {
        let temp = tempfile::tempdir().expect("temp dir");
        let config =
            config_with_active_drive(temp.path().join("data"), temp.path().join("exports"));
        seed_identity(&config.exporter_db_path());
        let server = TestServer::start(vec![TestResponse::json(
            200,
            &serde_json::json!({
                "page_count": 0,
                "page_size": 300,
                "total_records": 0,
                "meetings": []
            }),
        )])
        .await;
        let backend = Arc::new(MemorySecretBackend::new());
        backend.put(
            zoom_exporter_core::oauth::DEFAULT_KEYCHAIN_REFERENCE,
            &serde_json::to_string(&bundle(&server.base_url())).expect("bundle serializes"),
        );
        backend.put(GOOGLE_DRIVE_CLIENT_ID_REFERENCE, "drive-client-id");
        backend.put(GOOGLE_DRIVE_CLIENT_SECRET_REFERENCE, "drive-client-secret");
        // The refresh token is deliberately missing.
        let service = ExporterService::new(
            config,
            temp.path().join("config.json"),
            backend.clone(),
            backend,
            Arc::new(SystemDiskProbe),
            Arc::new(NoopBrowser),
        )
        .expect("service builds");
        let range = date_range_from_strings("2024-01-01", "2024-01-31").expect("range");
        let error = service
            .sync(range, Arc::new(zoom_exporter_core::sync::NoopSyncControl))
            .await
            .expect_err("missing destination secret must fail the sync");
        let text = error.to_string();
        assert!(text.contains(GOOGLE_DRIVE_REFRESH_TOKEN_REFERENCE));
        assert!(text.contains("refresh token"));
        assert!(
            server.requests().is_empty(),
            "sync must fail before any Zoom API request"
        );
        server.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn logout_removes_only_the_zoom_bundle() {
        let temp = tempfile::tempdir().expect("temp dir");
        let data_dir = temp.path().join("data");
        let config =
            local_only_config(data_dir, temp.path().join("exports")).expect("config builds");
        let backend = Arc::new(MemorySecretBackend::new());
        backend.put(
            zoom_exporter_core::oauth::DEFAULT_KEYCHAIN_REFERENCE,
            &serde_json::to_string(&bundle("https://api.zoom.us")).expect("bundle serializes"),
        );
        backend.put(GOOGLE_DRIVE_CLIENT_ID_REFERENCE, "drive-client-id");
        backend.put(GOOGLE_DRIVE_CLIENT_SECRET_REFERENCE, "drive-client-secret");
        backend.put(GOOGLE_DRIVE_REFRESH_TOKEN_REFERENCE, "drive-refresh");
        let service = ExporterService::new(
            config,
            temp.path().join("config.json"),
            backend.clone(),
            backend.clone(),
            Arc::new(SystemDiskProbe),
            Arc::new(NoopBrowser),
        )
        .expect("service builds");
        let report = service.logout().expect("logout succeeds");
        assert_eq!(report.token_reference, "zoom-cloud-exporter/zoom-oauth");
        assert!(backend.get("zoom-cloud-exporter/zoom-oauth").is_none());
        assert_eq!(
            backend.get(GOOGLE_DRIVE_REFRESH_TOKEN_REFERENCE).as_deref(),
            Some("drive-refresh")
        );
        assert_eq!(
            backend.get(GOOGLE_DRIVE_CLIENT_ID_REFERENCE).as_deref(),
            Some("drive-client-id")
        );
    }

    #[test]
    fn date_range_parser_rejects_invalid_and_reversed_ranges() {
        let range = date_range_from_strings("2024-01-01", "2024-01-31").expect("valid range");
        assert_eq!(range.start.to_string(), "2024-01-01");
        assert!(date_range_from_strings("2024-02-01", "2024-01-31").is_err());
        assert!(date_range_from_strings("not-a-date", "2024-01-31").is_err());
    }

    #[test]
    fn default_date_range_is_twelve_months() {
        let range = default_date_range().expect("default range");
        assert!(range.start < range.end);
    }
}
