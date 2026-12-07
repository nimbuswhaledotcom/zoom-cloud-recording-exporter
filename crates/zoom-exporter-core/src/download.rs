//! Streaming download engine for Zoom recording files.
//!
//! The downloader never holds a whole recording in memory. It writes a
//! mode-0600 `.part` file in fixed chunks, hashes the bytes incrementally,
//! resumes with a validated Range request, and renames the file only after the
//! size and SHA-256 checks pass. Signed download URLs are treated as secrets:
//! transport errors and redirect failures are reported with structural text,
//! never the URL.

use std::collections::HashSet;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use futures_util::StreamExt;
use reqwest::header::{
    HeaderMap, ACCEPT_ENCODING, CONTENT_RANGE, ETAG, IF_RANGE, LAST_MODIFIED, RANGE,
};
use reqwest::{Client, Response, StatusCode};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use walkdir::WalkDir;

use crate::db::{DownloadJobUpdate, ExporterDb};
use crate::error::{ExporterError, Result};
use crate::http::{build_download_client, redacted_reqwest_error, validate_download_url};
use crate::model::DownloadPhase;
use crate::oauth::{AccessToken, TokenManager};
use crate::rate_limit::RateLimitSnapshot;
use crate::sync::SyncControl;

/// Hard cap on the bytes handed to the file writer for one chunk. The cap is
/// enforced on the exporter's own framing, not on TCP segment boundaries.
pub const MAX_CHUNK_BYTES: usize = 256 * 1024;
/// Safety margin added to every disk-space preflight.
pub const PREFLIGHT_MARGIN_BYTES: u64 = 64 * 1024 * 1024;
/// Maximum number of URL refreshes in one download operation.
const MAX_URL_REFRESHES: u32 = 2;
/// Shortest 429 wait that is handled inline; longer waits pause the run.
const MAX_INLINE_RATE_LIMIT_WAIT: Duration = Duration::from_secs(30);

/// A recording download request. `download_url` is short-lived and signed and
/// must never be logged.
#[derive(Clone)]
pub struct DownloadRequest {
    pub account_id: String,
    pub destination_id: String,
    pub meeting_uuid: String,
    pub zoom_file_id: String,
    pub download_url: String,
    pub expected_size: u64,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub part_path: PathBuf,
    pub final_path: PathBuf,
    pub access_token: Option<String>,
    /// Optional expected SHA-256 supplied by a previous completed download.
    pub expected_sha256: Option<String>,
}

impl fmt::Debug for DownloadRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DownloadRequest")
            .field("account_id", &self.account_id)
            .field("destination_id", &self.destination_id)
            .field("meeting_uuid", &self.meeting_uuid)
            .field("zoom_file_id", &self.zoom_file_id)
            .field("download_url", &debug_redacted_url(&self.download_url))
            .field("expected_size", &self.expected_size)
            .field("etag", &self.etag)
            .field("last_modified", &self.last_modified)
            .field("part_path", &self.part_path)
            .field("final_path", &self.final_path)
            .field(
                "access_token",
                &self.access_token.as_ref().map(|_| "<redacted>"),
            )
            .field("expected_sha256", &self.expected_sha256)
            .finish()
    }
}

impl DownloadRequest {
    fn apply_fresh_url(&mut self, fresh: FreshDownloadUrl) {
        self.download_url = fresh.download_url;
        self.expected_size = fresh.expected_size;
        // A refreshed signed URL often carries no validators. Keep the ones
        // already persisted for the `.part`; only replace them when the
        // provider supplied a new value.
        if fresh.etag.is_some() {
            self.etag = fresh.etag;
        }
        if fresh.last_modified.is_some() {
            self.last_modified = fresh.last_modified;
        }
    }
}

/// A fresh URL and validators obtained by re-reading the meeting's recording
/// detail after a signed URL expires or a content check fails.
#[derive(Clone)]
pub struct FreshDownloadUrl {
    pub download_url: String,
    pub expected_size: u64,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
}

impl fmt::Debug for FreshDownloadUrl {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FreshDownloadUrl")
            .field("download_url", &debug_redacted_url(&self.download_url))
            .field("expected_size", &self.expected_size)
            .field("etag", &self.etag)
            .field("last_modified", &self.last_modified)
            .finish()
    }
}

fn debug_redacted_url(value: &str) -> String {
    reqwest::Url::parse(value)
        .map(|url| crate::http::redacted_url(&url))
        .unwrap_or_else(|_| "<invalid URL>".to_owned())
}

/// The result of a completed, integrity-checked download.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadOutcome {
    pub path: PathBuf,
    pub bytes: u64,
    pub sha256: String,
    pub resumed_from: u64,
    pub restarts: u32,
    pub max_chunk_bytes: usize,
    /// Response validators observed for the completed file. Persist these so a
    /// later resume can prove that a `.part` belongs to the same content.
    pub etag: Option<String>,
    pub last_modified: Option<String>,
}

/// Disk-space probe seam. Production uses [`SystemDiskProbe`]; tests inject a
/// deterministic probe so pause behavior can be exercised without filling a
/// real disk.
pub trait DiskProbe: Send + Sync {
    fn available_bytes(&self, path: &Path) -> Result<u64>;
    fn same_volume(&self, first: &Path, second: &Path) -> Result<bool>;
}

/// Real filesystem probe backed by `fs2::available_space` and platform
/// metadata for volume identity.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemDiskProbe;

impl DiskProbe for SystemDiskProbe {
    fn available_bytes(&self, path: &Path) -> Result<u64> {
        let probe = existing_ancestor(path).ok_or_else(|| {
            ExporterError::Message(format!(
                "no existing ancestor for disk-space probe at {}",
                path.display()
            ))
        })?;
        fs2::available_space(&probe).map_err(ExporterError::Io)
    }

    fn same_volume(&self, first: &Path, second: &Path) -> Result<bool> {
        let first = existing_ancestor(first).ok_or_else(|| {
            ExporterError::Message(format!(
                "no existing ancestor for volume probe at {}",
                first.display()
            ))
        })?;
        let second = existing_ancestor(second).ok_or_else(|| {
            ExporterError::Message(format!(
                "no existing ancestor for volume probe at {}",
                second.display()
            ))
        })?;
        same_volume_paths(&first, &second)
    }
}

fn existing_ancestor(path: &Path) -> Option<PathBuf> {
    let mut current = Some(path);
    while let Some(candidate) = current {
        if candidate.exists() {
            return Some(candidate.to_path_buf());
        }
        current = candidate.parent();
    }
    None
}

#[cfg(unix)]
fn same_volume_paths(first: &Path, second: &Path) -> Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let first_meta = std::fs::metadata(first)?;
    let second_meta = std::fs::metadata(second)?;
    Ok(first_meta.dev() == second_meta.dev())
}

#[cfg(windows)]
fn same_volume_paths(first: &Path, second: &Path) -> Result<bool> {
    // `MetadataExt::volume_serial_number` is unavailable on older toolchains
    // and reports no useful identity for some network shares. Canonicalize to
    // the extended-length form and compare the stable volume prefix instead.
    let first = std::fs::canonicalize(first)?;
    let second = std::fs::canonicalize(second)?;
    let first_key = windows_volume_key(&first.to_string_lossy());
    let second_key = windows_volume_key(&second.to_string_lossy());
    Ok(first_key.is_some() && first_key == second_key)
}

#[cfg(not(any(unix, windows)))]
fn same_volume_paths(_first: &Path, _second: &Path) -> Result<bool> {
    Ok(false)
}

/// Returns a stable identity for the Windows volume named by a path prefix.
///
/// The parser accepts drive-letter paths, UNC shares, the `\\?\` and `\\.\`
/// namespaces, and volume-GUID paths. It is intentionally pure so it can be
/// unit-tested on non-Windows hosts.
#[cfg_attr(not(windows), allow(dead_code))]
fn windows_volume_key(path: &str) -> Option<String> {
    let lower = path.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix(r"\\?\unc\") {
        return unc_key(rest);
    }
    if let Some(rest) = lower.strip_prefix(r"\\.\") {
        return drive_key(rest);
    }
    if let Some(rest) = lower.strip_prefix(r"\\?\") {
        if let Some(volume) = rest.strip_prefix("volume{") {
            let end = volume.find('}')?;
            return Some(format!(r"\\?\volume{{{}}}", &volume[..end]));
        }
        return drive_key(rest);
    }
    if let Some(rest) = lower.strip_prefix(r"\\") {
        return unc_key(rest);
    }
    drive_key(&lower)
}

fn drive_key(path: &str) -> Option<String> {
    let mut chars = path.chars();
    let drive = chars.next()?;
    if !drive.is_ascii_alphabetic() || chars.next() != Some(':') {
        return None;
    }
    Some(format!("{}:", drive.to_ascii_lowercase()))
}

fn unc_key(path: &str) -> Option<String> {
    let mut parts = path.split('\\').filter(|part| !part.is_empty());
    let server = parts.next()?;
    let share = parts.next()?;
    Some(format!(r"\\{server}\{share}"))
}

/// The space required for a download. A local-folder destination on the same
/// volume as staging needs room for both the staged copy and the destination
/// copy. Every case includes the 64 MiB safety margin.
pub fn required_space(file_size: u64, same_volume: bool) -> u64 {
    let copies = if same_volume { 2 } else { 1 };
    file_size
        .saturating_mul(copies)
        .saturating_add(PREFLIGHT_MARGIN_BYTES)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskReservation {
    pub required: u64,
    pub available: u64,
    pub same_volume: bool,
}

/// Checks free space before a download starts. Insufficient space is a pause
/// reason, not a file failure.
pub fn preflight_download(
    probe: &dyn DiskProbe,
    staging_path: &Path,
    destination_root: Option<&Path>,
    file_size: u64,
) -> Result<DiskReservation> {
    let same_volume = match destination_root {
        Some(root) => probe.same_volume(staging_path, root)?,
        None => false,
    };
    let required = required_space(file_size, same_volume);
    let available = probe.available_bytes(staging_path)?;
    if available < required {
        return Err(ExporterError::DiskSpacePaused {
            required,
            available,
        });
    }
    // A destination on another volume needs its own copy, so its free space
    // must be checked independently of staging.
    if let Some(root) = destination_root {
        if !same_volume {
            let destination_required = required_space(file_size, false);
            let destination_available = probe.available_bytes(root)?;
            if destination_available < destination_required {
                return Err(ExporterError::DiskSpacePaused {
                    required: destination_required,
                    available: destination_available,
                });
            }
        }
    }
    Ok(DiskReservation {
        required,
        available,
        same_volume,
    })
}

/// Runs the preflight and persists the resulting phase. Insufficient space is
/// recorded as `insufficient_disk` with a redacted reason; it never becomes a
/// failed item.
pub fn prepare_download(
    db: &ExporterDb,
    probe: &dyn DiskProbe,
    request: &DownloadRequest,
    destination_root: Option<&Path>,
) -> Result<DiskReservation> {
    match preflight_download(
        probe,
        &request.part_path,
        destination_root,
        request.expected_size,
    ) {
        Ok(reservation) => {
            db.upsert_download_job(&DownloadJobUpdate {
                account_id: &request.account_id,
                meeting_uuid: &request.meeting_uuid,
                zoom_file_id: &request.zoom_file_id,
                destination_id: &request.destination_id,
                phase: DownloadPhase::Downloading,
                staging_path: Some(&request.part_path),
                expected_size: Some(request.expected_size),
                bytes_downloaded: Some(file_len_sync(&request.part_path).unwrap_or(0)),
                sha256: None,
                asset_id: None,
                fingerprint: None,
                etag: request.etag.as_deref(),
                last_modified: request.last_modified.as_deref(),
                failure_reason: None,
            })?;
            Ok(reservation)
        }
        Err(ExporterError::DiskSpacePaused {
            required,
            available,
        }) => {
            let reason =
                format!("insufficient disk space: need {required} bytes, have {available}");
            db.upsert_download_job(&DownloadJobUpdate {
                account_id: &request.account_id,
                meeting_uuid: &request.meeting_uuid,
                zoom_file_id: &request.zoom_file_id,
                destination_id: &request.destination_id,
                phase: DownloadPhase::InsufficientDisk,
                staging_path: Some(&request.part_path),
                expected_size: Some(request.expected_size),
                bytes_downloaded: Some(file_len_sync(&request.part_path).unwrap_or(0)),
                sha256: None,
                asset_id: None,
                fingerprint: None,
                etag: request.etag.as_deref(),
                last_modified: request.last_modified.as_deref(),
                failure_reason: Some(&reason),
            })?;
            Err(ExporterError::DiskSpacePaused {
                required,
                available,
            })
        }
        Err(error) => Err(error),
    }
}

fn file_len_sync(path: &Path) -> std::io::Result<u64> {
    std::fs::metadata(path).map(|metadata| metadata.len())
}

/// Removes `.part` files that are not referenced by an active download job.
/// Final staging files are left alone; the orchestrator removes those only
/// after a fully manifested run.
pub async fn cleanup_orphaned_parts(
    staging_root: &Path,
    active_parts: &HashSet<PathBuf>,
) -> Result<Vec<PathBuf>> {
    let root = staging_root.to_path_buf();
    let active = active_parts.clone();
    tokio::task::spawn_blocking(move || {
        let mut removed = Vec::new();
        if !root.exists() {
            return Ok(removed);
        }
        for entry in WalkDir::new(&root)
            .into_iter()
            .filter_map(|entry| entry.ok())
        {
            if !entry.file_type().is_file() {
                continue;
            }
            let path = entry.path();
            if path.extension().and_then(|value| value.to_str()) != Some("part") {
                continue;
            }
            if active.contains(&path.to_path_buf()) {
                continue;
            }
            std::fs::remove_file(path)?;
            removed.push(path.to_path_buf());
        }
        Ok::<_, std::io::Error>(removed)
    })
    .await
    .map_err(|error| ExporterError::Message(format!("staging cleanup task failed: {error}")))?
    .map_err(ExporterError::Io)
}

/// A completed download reconstructed from persisted exporter state. `reused`
/// means the restart path found a valid final staging file and did not touch
/// the network.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletedDownload {
    pub path: PathBuf,
    pub bytes: u64,
    pub sha256: String,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub reused: bool,
}

fn persist_download_progress(
    db: &ExporterDb,
    request: &DownloadRequest,
    phase: DownloadPhase,
    reason: Option<&str>,
) -> Result<()> {
    db.upsert_download_job(&DownloadJobUpdate {
        account_id: &request.account_id,
        meeting_uuid: &request.meeting_uuid,
        zoom_file_id: &request.zoom_file_id,
        destination_id: &request.destination_id,
        phase,
        staging_path: Some(&request.part_path),
        expected_size: Some(request.expected_size),
        bytes_downloaded: Some(file_len_sync(&request.part_path).unwrap_or(0)),
        sha256: None,
        asset_id: None,
        fingerprint: None,
        etag: request.etag.as_deref(),
        last_modified: request.last_modified.as_deref(),
        failure_reason: reason,
    })
}

/// Downloads one recording and persists every exporter-owned phase transition:
/// downloading, downloaded, failed/rate-limited/reauth-required, and the
/// staging path/hash/validators needed for a restart. A completed, verified
/// final staging file is reused without a network request.
///
/// The `refresh` callback re-reads the meeting recording detail for a fresh
/// signed URL. Its errors are redacted before they reach the exporter database.
pub async fn download_with_state<F, Fut>(
    db: &ExporterDb,
    downloader: &Downloader,
    probe: &dyn DiskProbe,
    request: &DownloadRequest,
    destination_root: Option<&Path>,
    refresh: F,
) -> Result<CompletedDownload>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<FreshDownloadUrl>>,
{
    if let Some(job) = db.load_download_job(
        &request.account_id,
        &request.meeting_uuid,
        &request.zoom_file_id,
        &request.destination_id,
    )? {
        if matches!(
            job.phase,
            DownloadPhase::Downloaded | DownloadPhase::CoreQueued | DownloadPhase::Manifested
        ) {
            if let Some(path) = job
                .staging_path
                .as_deref()
                .filter(|path| !is_part_path(path))
            {
                if let Ok((size, hash)) = zoom_recording_core::integrity::hash_file(path).await {
                    let hash_matches = job
                        .sha256
                        .as_deref()
                        .map(|expected| expected.eq_ignore_ascii_case(&hash))
                        .unwrap_or(false);
                    let expected_matches = request
                        .expected_sha256
                        .as_deref()
                        .map(|expected| expected.eq_ignore_ascii_case(&hash))
                        .unwrap_or(true);
                    if size == request.expected_size && hash_matches && expected_matches {
                        let _ = db.record_event(
                            &request.account_id,
                            "info",
                            "download_reused",
                            Some(&format!(
                                "meeting {} file {} ({} bytes)",
                                request.meeting_uuid, request.zoom_file_id, size
                            )),
                        );
                        return Ok(CompletedDownload {
                            path: path.to_path_buf(),
                            bytes: size,
                            sha256: hash,
                            etag: job.etag,
                            last_modified: job.last_modified,
                            reused: true,
                        });
                    }
                }
            }
        }
    }

    match prepare_download(db, probe, request, destination_root) {
        Ok(_) => {}
        Err(error @ ExporterError::DiskSpacePaused { .. }) => {
            let _ = db.record_event(
                &request.account_id,
                "warn",
                "download_paused_disk",
                Some(&error.to_string()),
            );
            return Err(error);
        }
        Err(error) => return Err(error),
    }
    let _ = db.record_event(
        &request.account_id,
        "info",
        "download_started",
        Some(&format!(
            "meeting {} file {}",
            request.meeting_uuid, request.zoom_file_id
        )),
    );

    let mut current = request.clone();
    match downloader
        .download_with_refresh_mut(&mut current, refresh)
        .await
    {
        Ok(outcome) => {
            let identity = crate::assets::asset_identity(
                &request.account_id,
                &request.meeting_uuid,
                &request.zoom_file_id,
                &outcome.sha256,
            );
            db.upsert_download_job(&DownloadJobUpdate {
                account_id: &request.account_id,
                meeting_uuid: &request.meeting_uuid,
                zoom_file_id: &request.zoom_file_id,
                destination_id: &request.destination_id,
                phase: DownloadPhase::Downloaded,
                staging_path: Some(&outcome.path),
                expected_size: Some(outcome.bytes),
                bytes_downloaded: Some(outcome.bytes),
                sha256: Some(&outcome.sha256),
                asset_id: Some(&identity.asset_id),
                fingerprint: Some(&identity.fingerprint),
                etag: outcome.etag.as_deref(),
                last_modified: outcome.last_modified.as_deref(),
                failure_reason: None,
            })?;
            let _ = db.record_event(
                &request.account_id,
                "info",
                "download_completed",
                Some(&format!("{} bytes", outcome.bytes)),
            );
            Ok(CompletedDownload {
                path: outcome.path,
                bytes: outcome.bytes,
                sha256: outcome.sha256,
                etag: outcome.etag,
                last_modified: outcome.last_modified,
                reused: false,
            })
        }
        Err(error @ ExporterError::DiskSpacePaused { .. }) => {
            let reason = redacted_error_text(&error);
            let _ = persist_download_progress(
                db,
                &current,
                DownloadPhase::InsufficientDisk,
                Some(&reason),
            );
            let _ = db.record_event(
                &request.account_id,
                "warn",
                "download_paused_disk",
                Some(&reason),
            );
            Err(error)
        }
        Err(error @ ExporterError::RateLimitedUntil { until, .. }) => {
            let reason = format!("rate limited until {}", until.to_rfc3339());
            let _ =
                persist_download_progress(db, &current, DownloadPhase::RateLimited, Some(&reason));
            let _ = db.set_download_phase(
                &request.account_id,
                &request.meeting_uuid,
                &request.zoom_file_id,
                &request.destination_id,
                DownloadPhase::RateLimited,
                Some(&reason),
                Some(until),
            );
            let _ = db.record_event(
                &request.account_id,
                "warn",
                "download_paused_rate_limit",
                Some(&reason),
            );
            Err(error)
        }
        Err(error @ ExporterError::ReauthRequired(_)) => {
            let reason = redacted_error_text(&error);
            let _ = persist_download_progress(
                db,
                &current,
                DownloadPhase::ReauthRequired,
                Some(&reason),
            );
            let _ = db.set_download_phase(
                &request.account_id,
                &request.meeting_uuid,
                &request.zoom_file_id,
                &request.destination_id,
                DownloadPhase::ReauthRequired,
                Some(&reason),
                None,
            );
            let _ = db.record_event(
                &request.account_id,
                "warn",
                "reauth_required",
                Some(&reason),
            );
            Err(error)
        }
        Err(error @ ExporterError::ControlPaused(_)) => {
            let reason = error.to_string();
            let _ = persist_download_progress(db, &current, DownloadPhase::Queued, Some(&reason));
            let _ = db.record_event(
                &request.account_id,
                "warn",
                "download_paused_control",
                Some(&reason),
            );
            Err(error)
        }
        Err(error) => {
            let attempts = db
                .load_download_job(
                    &request.account_id,
                    &request.meeting_uuid,
                    &request.zoom_file_id,
                    &request.destination_id,
                )?
                .map(|job| job.attempts)
                .unwrap_or(0);
            let retry_at = Utc::now() + download_retry_delay(attempts);
            let reason = redacted_error_text(&error);
            let _ = persist_download_progress(db, &current, DownloadPhase::Failed, Some(&reason));
            let _ = db.mark_download_failed(
                &request.account_id,
                &request.meeting_uuid,
                &request.zoom_file_id,
                &request.destination_id,
                &reason,
                Some(retry_at),
            );
            let _ = db.record_event(
                &request.account_id,
                "warn",
                "download_failed",
                Some(&reason),
            );
            Err(error)
        }
    }
}

fn is_part_path(path: &Path) -> bool {
    path.extension().and_then(|value| value.to_str()) == Some("part")
}

fn download_retry_delay(attempts: u32) -> chrono::Duration {
    let seconds = 30_u64
        .saturating_mul(2_u64.saturating_pow(attempts.min(6)))
        .min(3600);
    chrono::Duration::seconds(seconds as i64)
}

/// Structural, redacted error text for persisted reasons. Signed download URLs
/// and bearer tokens never reach the exporter database through this path.
pub fn redacted_error_text(error: &ExporterError) -> String {
    match error {
        ExporterError::DownloadUrlExpired { status } => {
            format!("download URL expired or was rejected (HTTP {status})")
        }
        ExporterError::ApiEndpoint { status, .. } => {
            format!("Zoom API returned HTTP {status}")
        }
        ExporterError::DownloadHttp { status } => {
            format!("download returned HTTP {status}")
        }
        ExporterError::RateLimitedUntil { until, .. } => {
            format!("Zoom rate limit exhausted until {}", until.to_rfc3339())
        }
        ExporterError::ReauthRequired(message) => {
            format!("authorization is required: {message}")
        }
        other => other.to_string(),
    }
}

/// The streaming downloader. One instance can be reused for multiple files;
/// requests are processed sequentially by the exporter.
pub struct Downloader {
    http: Client,
    chunk_bytes: usize,
    idle_timeout: Duration,
    tokens: Option<Arc<TokenManager>>,
    control: Option<Arc<dyn SyncControl>>,
}

impl Downloader {
    /// Production constructor using the shared download client policy and the
    /// exporter's token manager. The caller-supplied `access_token` on
    /// [`DownloadRequest`] is ignored on this path so a long download or a URL
    /// refresh cannot resend a stale token.
    pub fn new(tokens: Arc<TokenManager>) -> Result<Self> {
        Ok(Self {
            http: build_download_client()?,
            chunk_bytes: MAX_CHUNK_BYTES,
            idle_timeout: crate::http::DOWNLOAD_IDLE_TIMEOUT,
            tokens: Some(tokens),
            control: None,
        })
    }

    /// Test/injection constructor without a token manager. The request's
    /// `access_token` field is used as the bearer token.
    pub fn with_client(http: Client) -> Self {
        Self {
            http,
            chunk_bytes: MAX_CHUNK_BYTES,
            idle_timeout: crate::http::DOWNLOAD_IDLE_TIMEOUT,
            tokens: None,
            control: None,
        }
    }

    /// Test/injection constructor with a token manager.
    pub fn with_client_and_tokens(http: Client, tokens: Arc<TokenManager>) -> Self {
        Self {
            http,
            chunk_bytes: MAX_CHUNK_BYTES,
            idle_timeout: crate::http::DOWNLOAD_IDLE_TIMEOUT,
            tokens: Some(tokens),
            control: None,
        }
    }

    /// Attaches cooperative pause/cancel control for long streamed writes.
    pub fn with_control(mut self, control: Arc<dyn SyncControl>) -> Self {
        self.control = Some(control);
        self
    }

    /// Downloads one file to a `.part` file and renames it to the final path
    /// after size and hash checks. Does not refresh the URL; use
    /// [`Self::download_with_refresh`] when a refresher is available.
    pub async fn download(&self, request: &DownloadRequest) -> Result<DownloadOutcome> {
        let mut current = request.clone();
        match self.download_mut(&mut current).await {
            Err(ExporterError::DownloadUrlExpired { status: 401 }) => {
                // No URL refresher is available on this path, so fall back to
                // renewing the OAuth token before retrying.
                self.refresh_token_after_unauthorized(&current).await?;
                self.download_mut(&mut current).await
            }
            other => other,
        }
    }

    async fn download_mut(&self, request: &mut DownloadRequest) -> Result<DownloadOutcome> {
        if request.expected_size == 0 {
            return Err(ExporterError::DownloadIntegrity(
                "expected size is zero".into(),
            ));
        }
        let _ = validate_download_url(&request.download_url)?;
        if let Some(parent) = request.part_path.parent() {
            crate::fs_security::create_private_dir_async(parent).await?;
        }
        if let Some(parent) = request.final_path.parent() {
            crate::fs_security::create_private_dir_async(parent).await?;
        }

        let mut restarts = 0u32;
        let resume = self.resume_attempt(request).await?;
        match resume {
            ResumeAttempt::Completed(outcome) => Ok(outcome),
            ResumeAttempt::Fresh => {
                if file_len(&request.part_path).await? > 0 {
                    restarts += 1;
                }
                self.fresh_attempt(request, restarts).await
            }
        }
    }

    /// Downloads with URL refresh on a restart, an expired/rejected signed URL,
    /// or a size/hash mismatch. The refresh callback re-reads the meeting's
    /// recording detail and returns a fresh signed URL. The URL itself is never
    /// included in an error message.
    pub async fn download_with_refresh<F, Fut>(
        &self,
        request: &DownloadRequest,
        refresh: F,
    ) -> Result<DownloadOutcome>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = Result<FreshDownloadUrl>>,
    {
        let mut current = request.clone();
        self.download_with_refresh_mut(&mut current, refresh).await
    }

    /// Mutable variant used by [`download_with_state`] so observed validators
    /// and partial byte progress survive a failed attempt and can be persisted.
    async fn download_with_refresh_mut<F, Fut>(
        &self,
        current: &mut DownloadRequest,
        mut refresh: F,
    ) -> Result<DownloadOutcome>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = Result<FreshDownloadUrl>>,
    {
        let mut refreshes = 0u32;
        if file_len(&current.part_path).await? > 0 {
            match refresh().await {
                Ok(fresh) => {
                    if !fresh_validators_preserve_part(current, &fresh) {
                        truncate_part(&current.part_path).await?;
                    }
                    current.apply_fresh_url(fresh);
                    refreshes += 1;
                }
                // A fatal refresh failure must not be hidden behind a stale URL.
                Err(error) if error.is_fatal() => return Err(error),
                Err(_) => {}
            }
        }

        loop {
            match self.download_mut(current).await {
                Ok(outcome) => return Ok(outcome),
                Err(ExporterError::DownloadUrlExpired { status }) => {
                    if refreshes >= MAX_URL_REFRESHES {
                        return Err(ExporterError::DownloadUrlExpired { status });
                    }
                    match refresh().await {
                        Ok(fresh) => {
                            if file_len(&current.part_path).await? > 0
                                && !fresh_validators_preserve_part(current, &fresh)
                            {
                                truncate_part(&current.part_path).await?;
                            }
                            current.apply_fresh_url(fresh);
                            refreshes += 1;
                        }
                        Err(error) if error.is_fatal() => return Err(error),
                        Err(_) if status == 401 => {
                            // The URL refresh failed; a 401 may still be a stale
                            // token, so renew it before the next attempt.
                            self.refresh_token_after_unauthorized(current).await?;
                            refreshes += 1;
                        }
                        Err(_) => return Err(ExporterError::DownloadUrlExpired { status }),
                    }
                }
                Err(error @ ExporterError::DownloadIntegrity(_)) => {
                    if refreshes >= MAX_URL_REFRESHES {
                        return Err(error);
                    }
                    truncate_part(&current.part_path).await?;
                    let fresh = refresh().await?;
                    current.apply_fresh_url(fresh);
                    refreshes += 1;
                }
                Err(error) => return Err(error),
            }
        }
    }

    async fn resume_attempt(&self, request: &mut DownloadRequest) -> Result<ResumeAttempt> {
        let existing = file_len(&request.part_path).await?;
        if existing == 0 || existing >= request.expected_size {
            return Ok(ResumeAttempt::Fresh);
        }
        let (prefix_bytes, mut hasher) =
            hash_existing(&request.part_path, self.chunk_bytes).await?;
        if prefix_bytes != existing {
            return Ok(ResumeAttempt::Fresh);
        }
        let response = self.send_request(request, existing).await?;
        let status = response.status();
        if status == StatusCode::PARTIAL_CONTENT {
            if !content_range_matches(response.headers(), existing, request.expected_size) {
                return Ok(ResumeAttempt::Fresh);
            }
            if !validators_match(request, response.headers()) {
                return Ok(ResumeAttempt::Fresh);
            }
            if let Some(length) = response.content_length() {
                if length != request.expected_size - existing {
                    return Ok(ResumeAttempt::Fresh);
                }
            }
            let outcome = self
                .write_stream(response, request, existing, &mut hasher, 0)
                .await?;
            return Ok(ResumeAttempt::Completed(outcome));
        }
        if status == StatusCode::OK || status == StatusCode::RANGE_NOT_SATISFIABLE {
            return Ok(ResumeAttempt::Fresh);
        }
        if is_expired_status(status) {
            return Err(ExporterError::DownloadUrlExpired {
                status: status.as_u16(),
            });
        }
        Err(status_error(status))
    }

    async fn fresh_attempt(
        &self,
        request: &mut DownloadRequest,
        restarts: u32,
    ) -> Result<DownloadOutcome> {
        truncate_part(&request.part_path).await?;
        let response = self.send_request(request, 0).await?;
        let status = response.status();
        match status {
            StatusCode::OK => {
                if let Some(length) = response.content_length() {
                    if length != request.expected_size {
                        return Err(ExporterError::DownloadIntegrity(format!(
                            "content-length {length} does not match expected {}",
                            request.expected_size
                        )));
                    }
                }
                let mut hasher = Sha256::new();
                self.write_stream(response, request, 0, &mut hasher, restarts)
                    .await
            }
            StatusCode::PARTIAL_CONTENT => {
                if !content_range_matches(response.headers(), 0, request.expected_size) {
                    return Err(ExporterError::DownloadIntegrity(
                        "content-range did not describe the full requested file".into(),
                    ));
                }
                if let Some(length) = response.content_length() {
                    if length != request.expected_size {
                        return Err(ExporterError::DownloadIntegrity(format!(
                            "content-length {length} does not match expected {}",
                            request.expected_size
                        )));
                    }
                }
                let mut hasher = Sha256::new();
                self.write_stream(response, request, 0, &mut hasher, restarts)
                    .await
            }
            status if is_expired_status(status) => Err(ExporterError::DownloadUrlExpired {
                status: status.as_u16(),
            }),
            status => Err(status_error(status)),
        }
    }

    async fn send_request(&self, request: &DownloadRequest, offset: u64) -> Result<Response> {
        let token = self.current_token(request).await?;
        let mut last_rate_limit: Option<RateLimitSnapshot> = None;
        for attempt in 0..3u32 {
            let mut builder = self
                .http
                .get(&request.download_url)
                .header(ACCEPT_ENCODING, "identity");
            if let Some(token) = &token {
                builder = builder.bearer_auth(&token.value);
            }
            if offset > 0 {
                builder = builder.header(RANGE, format!("bytes={offset}-"));
                if let Some(validator) =
                    request.etag.as_deref().or(request.last_modified.as_deref())
                {
                    builder = builder.header(IF_RANGE, validator);
                }
            }
            let response = builder
                .send()
                .await
                .map_err(|error| ExporterError::Http(redacted_reqwest_error(&error)))?;
            // A 401 is surfaced as an expired URL so the caller can fetch a
            // fresh signed URL first; that refresh also renews OAuth if needed.
            if response.status() != StatusCode::TOO_MANY_REQUESTS {
                return Ok(response);
            }
            let snapshot = RateLimitSnapshot::from_headers(response.headers());
            last_rate_limit = Some(snapshot.clone());
            let now = Utc::now();
            if let Some(until) = snapshot.wait_until(now) {
                let max_inline = chrono::Duration::from_std(MAX_INLINE_RATE_LIMIT_WAIT)
                    .unwrap_or_else(|_| chrono::Duration::seconds(30));
                if until > now + max_inline {
                    return Err(ExporterError::RateLimitedUntil {
                        until,
                        snapshot: Box::new(snapshot),
                    });
                }
                sleep_until(until).await;
            } else if attempt < 2 {
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        }
        Err(ExporterError::RateLimitedUntil {
            until: Utc::now() + chrono::Duration::seconds(1),
            snapshot: Box::new(last_rate_limit.unwrap_or_default()),
        })
    }

    async fn current_token(&self, request: &DownloadRequest) -> Result<Option<AccessToken>> {
        match &self.tokens {
            Some(tokens) => Ok(Some(tokens.access_token().await?)),
            None => Ok(request.access_token.clone().map(|value| AccessToken {
                value,
                generation: 0,
            })),
        }
    }

    async fn refresh_token_after_unauthorized(&self, request: &DownloadRequest) -> Result<()> {
        if let (Some(manager), Some(observed)) =
            (self.tokens.as_ref(), self.current_token(request).await?)
        {
            let _ = manager.refresh_after_unauthorized(&observed).await?;
        }
        Ok(())
    }

    async fn write_stream(
        &self,
        response: Response,
        request: &mut DownloadRequest,
        start: u64,
        hasher: &mut Sha256,
        restarts: u32,
    ) -> Result<DownloadOutcome> {
        request.etag = header_string(response.headers(), ETAG);
        request.last_modified = header_string(response.headers(), LAST_MODIFIED);
        let file = open_part_file(&request.part_path, false)?;
        let mut file = tokio::fs::File::from_std(file);
        let mut stream = response.bytes_stream();
        let mut written = start;
        let mut max_chunk = 0usize;
        loop {
            let next = tokio::time::timeout(self.idle_timeout, stream.next()).await;
            let item = match next {
                Err(_) => {
                    return Err(ExporterError::Http(
                        "download stalled waiting for data".into(),
                    ))
                }
                Ok(None) => break,
                Ok(Some(Err(error))) => {
                    return Err(ExporterError::Http(redacted_reqwest_error(&error)))
                }
                Ok(Some(Ok(bytes))) => bytes,
            };
            for piece in item.chunks(self.chunk_bytes) {
                if let Some(control) = self.control.as_ref() {
                    while control.paused() && !control.cancelled() {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                    if control.cancelled() {
                        return Err(ExporterError::ControlPaused(
                            "sync cancelled by user".into(),
                        ));
                    }
                }
                max_chunk = max_chunk.max(piece.len());
                file.write_all(piece).await?;
                hasher.update(piece);
                written += piece.len() as u64;
                if written > request.expected_size {
                    return Err(ExporterError::DownloadIntegrity(format!(
                        "received more than the expected {} bytes",
                        request.expected_size
                    )));
                }
            }
        }
        file.flush().await?;
        file.sync_all().await?;
        drop(file);
        if written != request.expected_size {
            return Err(ExporterError::DownloadIntegrity(format!(
                "received {written} bytes, expected {}",
                request.expected_size
            )));
        }
        // The incremental hash covers every byte written in this stream; a
        // second full-file read would only repeat that work.
        let hash = hex::encode(hasher.clone().finalize());
        if let Some(expected) = &request.expected_sha256 {
            if !expected.eq_ignore_ascii_case(&hash) {
                return Err(ExporterError::DownloadIntegrity(
                    "downloaded SHA-256 does not match the expected hash".into(),
                ));
            }
        }
        set_mode_0600(&request.part_path).await?;
        // Windows refuses to rename onto an existing file; replace the final
        // staging path only after the `.part` has passed every check.
        #[cfg(windows)]
        match tokio::fs::remove_file(&request.final_path).await {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        tokio::fs::rename(&request.part_path, &request.final_path).await?;
        Ok(DownloadOutcome {
            path: request.final_path.clone(),
            bytes: written,
            sha256: hash,
            resumed_from: start,
            restarts,
            max_chunk_bytes: max_chunk,
            etag: request.etag.clone(),
            last_modified: request.last_modified.clone(),
        })
    }
}

enum ResumeAttempt {
    Completed(DownloadOutcome),
    Fresh,
}

fn is_expired_status(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN | StatusCode::GONE
    )
}

fn status_error(status: StatusCode) -> ExporterError {
    ExporterError::DownloadHttp {
        status: status.as_u16(),
    }
}

fn content_range_matches(headers: &HeaderMap, start: u64, expected_size: u64) -> bool {
    let Some(value) = headers
        .get(CONTENT_RANGE)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    parse_content_range(value)
        .map(|(range_start, range_end, total)| {
            range_start == start && range_end + 1 == expected_size && total == expected_size
        })
        .unwrap_or(false)
}

fn parse_content_range(value: &str) -> Option<(u64, u64, u64)> {
    let value = value.trim();
    let rest = value.strip_prefix("bytes ")?;
    let (range, total) = rest.split_once('/')?;
    let (start, end) = range.split_once('-')?;
    let start = start.parse().ok()?;
    let end = end.parse().ok()?;
    let total = total.parse().ok()?;
    if start > end || end >= total {
        return None;
    }
    Some((start, end, total))
}

fn validators_match(request: &DownloadRequest, headers: &HeaderMap) -> bool {
    // Appending to a `.part` is only safe when at least one stored validator
    // is echoed by the server and matches. If the server omits a validator we
    // stored, or if we have no validator at all, restart from zero.
    let mut checked = false;
    if let Some(expected) = &request.etag {
        let Some(actual) = headers.get(ETAG).and_then(|value| value.to_str().ok()) else {
            return false;
        };
        if actual != expected {
            return false;
        }
        checked = true;
    }
    if let Some(expected) = &request.last_modified {
        let Some(actual) = headers
            .get(LAST_MODIFIED)
            .and_then(|value| value.to_str().ok())
        else {
            return false;
        };
        if actual != expected {
            return false;
        }
        checked = true;
    }
    checked
}

/// A refreshed URL keeps the existing `.part` only when at least one stored
/// validator is present in the fresh metadata and agrees with it. Unknown or
/// changed validators restart from zero.
fn fresh_validators_preserve_part(current: &DownloadRequest, fresh: &FreshDownloadUrl) -> bool {
    // A fresh URL without validators is not evidence that the content changed.
    // Keep the stored validators and the `.part`; only a conflicting validator
    // forces a restart from zero.
    if let (Some(old), Some(new)) = (&current.etag, &fresh.etag) {
        if old != new {
            return false;
        }
    }
    if let (Some(old), Some(new)) = (&current.last_modified, &fresh.last_modified) {
        if old != new {
            return false;
        }
    }
    true
}

fn header_string(headers: &HeaderMap, name: reqwest::header::HeaderName) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

async fn file_len(path: &Path) -> Result<u64> {
    match tokio::fs::metadata(path).await {
        Ok(metadata) => Ok(metadata.len()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(error) => Err(error.into()),
    }
}

async fn hash_existing(path: &Path, chunk_bytes: usize) -> Result<(u64, Sha256)> {
    let mut file = tokio::fs::File::open(path).await?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; chunk_bytes];
    let mut count = 0u64;
    loop {
        let read = file.read(&mut buffer).await?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        count += read as u64;
    }
    Ok((count, hasher))
}

fn open_part_file(path: &Path, truncate: bool) -> Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true);
    if truncate {
        options.truncate(true);
    } else {
        options.append(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path).map_err(ExporterError::Io)
}

async fn truncate_part(path: &Path) -> Result<()> {
    let file = open_part_file(path, true)?;
    file.sync_all()?;
    Ok(())
}

#[cfg(unix)]
async fn set_mode_0600(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).await?;
    Ok(())
}

#[cfg(not(unix))]
async fn set_mode_0600(_path: &Path) -> Result<()> {
    Ok(())
}

async fn sleep_until(until: DateTime<Utc>) {
    let duration = (until - Utc::now()).to_std().unwrap_or(Duration::ZERO);
    tokio::time::sleep(duration).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_server::{TestResponse, TestServer};
    use sha2::{Digest, Sha256};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    fn digest(bytes: &[u8]) -> String {
        let mut hasher = Sha256::new();
        hasher.update(bytes);
        hex::encode(hasher.finalize())
    }

    fn request(server: &TestServer, bytes: usize, temp: &tempfile::TempDir) -> DownloadRequest {
        DownloadRequest {
            account_id: "account-1".into(),
            destination_id: "dest-1".into(),
            meeting_uuid: "meeting-1".into(),
            zoom_file_id: "file-1".into(),
            download_url: format!("{}/file?sig=secret-token", server.base_url()),
            expected_size: bytes as u64,
            etag: None,
            last_modified: None,
            part_path: temp.path().join("file.mp4.part"),
            final_path: temp.path().join("file.mp4"),
            access_token: Some("access-1".into()),
            expected_sha256: None,
        }
    }

    #[tokio::test]
    async fn streams_with_chunk_cap_regardless_of_server_framing() {
        let payload: Vec<u8> = (0..3 * 1024 * 1024)
            .map(|index| (index % 251) as u8)
            .collect();
        let server = TestServer::start(vec![TestResponse::new(200, payload.clone())]).await;
        let temp = tempfile::tempdir().unwrap();
        let request = request(&server, payload.len(), &temp);
        let downloader = Downloader::with_client(Client::new());
        let outcome = downloader.download(&request).await.unwrap();

        assert_eq!(outcome.bytes, payload.len() as u64);
        assert_eq!(outcome.sha256, digest(&payload));
        assert_eq!(outcome.max_chunk_bytes, MAX_CHUNK_BYTES);
        assert_eq!(std::fs::read(&request.final_path).unwrap(), payload);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&request.final_path)
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let recorded = server.requests();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].header("accept-encoding"), Some("identity"));
        assert_eq!(recorded[0].header("authorization"), Some("Bearer access-1"));
        server.shutdown().await;
    }

    #[tokio::test]
    async fn completed_download_reports_response_validators_for_persistence() {
        let payload = vec![5u8; 2048];
        let server = TestServer::start(vec![TestResponse::new(200, payload.clone())
            .with_header("etag", "\"etag-final\"")
            .with_header("last-modified", "Wed, 10 Jan 2024 10:00:00 GMT")])
        .await;
        let temp = tempfile::tempdir().unwrap();
        let request = request(&server, payload.len(), &temp);
        let downloader = Downloader::with_client(Client::new());
        let outcome = downloader.download(&request).await.unwrap();

        assert_eq!(outcome.etag.as_deref(), Some("\"etag-final\""));
        assert_eq!(
            outcome.last_modified.as_deref(),
            Some("Wed, 10 Jan 2024 10:00:00 GMT")
        );
        server.shutdown().await;
    }

    #[tokio::test]
    async fn existing_final_file_is_replaced_after_verified_download() {
        let payload = vec![8u8; 4096];
        let server = TestServer::start(vec![TestResponse::new(200, payload.clone())]).await;
        let temp = tempfile::tempdir().unwrap();
        let request = request(&server, payload.len(), &temp);
        std::fs::write(&request.final_path, b"stale final file").unwrap();
        let downloader = Downloader::with_client(Client::new());
        let outcome = downloader.download(&request).await.unwrap();

        assert_eq!(outcome.bytes, payload.len() as u64);
        assert_eq!(std::fs::read(&request.final_path).unwrap(), payload);
        server.shutdown().await;
    }

    #[tokio::test]
    async fn resume_uses_range_and_if_range_and_appends() {
        let payload: Vec<u8> = (0..600 * 1024).map(|index| (index % 251) as u8).collect();
        let split = 200 * 1024;
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("file.mp4.part"), &payload[..split]).unwrap();
        let server = TestServer::start(vec![TestResponse::new(206, payload[split..].to_vec())
            .with_header(
                "content-range",
                format!(
                    "bytes {split}-{}/{total}",
                    payload.len() - 1,
                    total = payload.len()
                ),
            )
            .with_header("etag", "\"etag-1\"")])
        .await;
        let mut request = request(&server, payload.len(), &temp);
        request.etag = Some("\"etag-1\"".into());
        let downloader = Downloader::with_client(Client::new());
        let outcome = downloader.download(&request).await.unwrap();

        assert_eq!(outcome.resumed_from, split as u64);
        assert_eq!(outcome.sha256, digest(&payload));
        assert_eq!(std::fs::read(&request.final_path).unwrap(), payload);
        let recorded = server.requests();
        assert_eq!(recorded.len(), 1);
        assert_eq!(
            recorded[0].header("range"),
            Some(format!("bytes={split}-").as_str())
        );
        assert_eq!(recorded[0].header("if-range"), Some("\"etag-1\""));
        server.shutdown().await;
    }

    #[tokio::test]
    async fn server_ignored_range_restarts_from_zero() {
        let payload: Vec<u8> = (0..400 * 1024).map(|index| (index % 251) as u8).collect();
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("file.mp4.part"), vec![0xFF; 50 * 1024]).unwrap();
        let server = TestServer::start(vec![
            TestResponse::new(200, payload.clone()).with_header("etag", "\"etag-2\""),
            TestResponse::new(200, payload.clone()).with_header("etag", "\"etag-2\""),
        ])
        .await;
        let mut request = request(&server, payload.len(), &temp);
        request.etag = Some("\"etag-1\"".into());
        let downloader = Downloader::with_client(Client::new());
        let outcome = downloader.download(&request).await.unwrap();

        assert_eq!(outcome.restarts, 1);
        assert_eq!(outcome.resumed_from, 0);
        assert_eq!(std::fs::read(&request.final_path).unwrap(), payload);
        let recorded = server.requests();
        assert_eq!(recorded.len(), 2);
        assert_eq!(
            recorded[0].header("range"),
            Some(format!("bytes={}-", 50 * 1024).as_str())
        );
        server.shutdown().await;
    }

    #[tokio::test]
    async fn missing_stored_validator_on_resume_restarts_from_zero() {
        let payload: Vec<u8> = (0..250 * 1024).map(|index| (index % 251) as u8).collect();
        let split = 60 * 1024;
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("file.mp4.part"), &payload[..split]).unwrap();
        let server = TestServer::start(vec![
            TestResponse::new(206, payload[split..].to_vec()).with_header(
                "content-range",
                format!(
                    "bytes {split}-{}/{total}",
                    payload.len() - 1,
                    total = payload.len()
                ),
            ),
            TestResponse::new(200, payload.clone()),
        ])
        .await;
        let mut request = request(&server, payload.len(), &temp);
        request.etag = Some("\"etag-1\"".into());
        let downloader = Downloader::with_client(Client::new());
        let outcome = downloader.download(&request).await.unwrap();

        assert_eq!(outcome.restarts, 1);
        assert_eq!(outcome.resumed_from, 0);
        assert_eq!(std::fs::read(&request.final_path).unwrap(), payload);
        assert_eq!(server.requests().len(), 2);
        server.shutdown().await;
    }

    #[tokio::test]
    async fn mismatched_content_range_restarts_from_zero() {
        let payload: Vec<u8> = (0..300 * 1024).map(|index| (index % 251) as u8).collect();
        let split = 100 * 1024;
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("file.mp4.part"), &payload[..split]).unwrap();
        let server = TestServer::start(vec![
            TestResponse::new(206, payload[split..].to_vec()).with_header(
                "content-range",
                format!(
                    "bytes {}-{}/{total}",
                    split + 1,
                    payload.len() - 1,
                    total = payload.len()
                ),
            ),
            TestResponse::new(200, payload.clone()),
        ])
        .await;
        let request = request(&server, payload.len(), &temp);
        let downloader = Downloader::with_client(Client::new());
        let outcome = downloader.download(&request).await.unwrap();

        assert_eq!(outcome.restarts, 1);
        assert_eq!(std::fs::read(&request.final_path).unwrap(), payload);
        assert_eq!(server.requests().len(), 2);
        server.shutdown().await;
    }

    #[tokio::test]
    async fn mismatched_etag_restarts_from_zero() {
        let payload: Vec<u8> = (0..200 * 1024).map(|index| (index % 251) as u8).collect();
        let split = 50 * 1024;
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("file.mp4.part"), &payload[..split]).unwrap();
        let server = TestServer::start(vec![
            TestResponse::new(206, payload[split..].to_vec())
                .with_header(
                    "content-range",
                    format!(
                        "bytes {split}-{}/{total}",
                        payload.len() - 1,
                        total = payload.len()
                    ),
                )
                .with_header("etag", "\"etag-2\""),
            TestResponse::new(200, payload.clone()).with_header("etag", "\"etag-2\""),
        ])
        .await;
        let mut request = request(&server, payload.len(), &temp);
        request.etag = Some("\"etag-1\"".into());
        let downloader = Downloader::with_client(Client::new());
        let outcome = downloader.download(&request).await.unwrap();

        assert_eq!(outcome.restarts, 1);
        assert_eq!(std::fs::read(&request.final_path).unwrap(), payload);
        assert_eq!(server.requests().len(), 2);
        server.shutdown().await;
    }

    #[tokio::test]
    async fn size_mismatch_fails_and_keeps_partial_file() {
        let payload = vec![7u8; 1000];
        let server = TestServer::start(vec![TestResponse::new(200, payload.clone())]).await;
        let temp = tempfile::tempdir().unwrap();
        let mut request = request(&server, payload.len(), &temp);
        request.expected_size = 2000;
        let downloader = Downloader::with_client(Client::new());
        let error = downloader.download(&request).await.unwrap_err();
        assert!(matches!(error, ExporterError::DownloadIntegrity(_)));
        assert!(request.part_path.exists());
        assert!(!request.final_path.exists());
        server.shutdown().await;
    }

    #[tokio::test]
    async fn expired_url_is_reported_without_the_url() {
        let server = TestServer::start(vec![TestResponse::new(403, b"forbidden".to_vec())]).await;
        let temp = tempfile::tempdir().unwrap();
        let request = request(&server, 10, &temp);
        let downloader = Downloader::with_client(Client::new());
        let error = downloader.download(&request).await.unwrap_err();
        assert!(matches!(
            error,
            ExporterError::DownloadUrlExpired { status: 403 }
        ));
        let text = error.to_string();
        assert!(!text.contains("sig=secret-token"));
        server.shutdown().await;
    }

    #[tokio::test]
    async fn refresh_retries_after_expired_url() {
        let payload = vec![9u8; 4096];
        let server = TestServer::start(vec![
            TestResponse::new(410, b"gone".to_vec()),
            TestResponse::new(200, payload.clone()),
        ])
        .await;
        let temp = tempfile::tempdir().unwrap();
        let request = request(&server, payload.len(), &temp);
        let downloader = Downloader::with_client(Client::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let refresh_calls = calls.clone();
        let refresh_url = format!("{}/fresh?sig=new-token", server.base_url());
        let expected_size = payload.len() as u64;
        let outcome = downloader
            .download_with_refresh(&request, move || {
                let calls = refresh_calls.clone();
                let url = refresh_url.clone();
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Ok(FreshDownloadUrl {
                        download_url: url,
                        expected_size,
                        etag: None,
                        last_modified: None,
                    })
                }
            })
            .await
            .unwrap();
        assert_eq!(outcome.bytes, payload.len() as u64);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        server.shutdown().await;
    }

    #[tokio::test]
    async fn unauthorized_download_refreshes_url_and_retries() {
        let payload = vec![4u8; 2048];
        let server = TestServer::start(vec![
            TestResponse::new(401, b"unauthorized".to_vec()),
            TestResponse::new(200, payload.clone()),
        ])
        .await;
        let temp = tempfile::tempdir().unwrap();
        let request = request(&server, payload.len(), &temp);
        let downloader = Downloader::with_client(Client::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let refresh_calls = calls.clone();
        let refresh_url = format!("{}/fresh?sig=new-token", server.base_url());
        let expected_size = payload.len() as u64;
        let outcome = downloader
            .download_with_refresh(&request, move || {
                let calls = refresh_calls.clone();
                let url = refresh_url.clone();
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Ok(FreshDownloadUrl {
                        download_url: url,
                        expected_size,
                        etag: None,
                        last_modified: None,
                    })
                }
            })
            .await
            .unwrap();

        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(outcome.bytes, payload.len() as u64);
        assert_eq!(std::fs::read(&request.final_path).unwrap(), payload);
        server.shutdown().await;
    }

    #[tokio::test]
    async fn restart_with_existing_part_refreshes_url_before_download() {
        let payload: Vec<u8> = (0..320 * 1024).map(|index| (index % 251) as u8).collect();
        let split = 90 * 1024;
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("file.mp4.part"), &payload[..split]).unwrap();
        let server = TestServer::start(vec![TestResponse::new(206, payload[split..].to_vec())
            .with_header(
                "content-range",
                format!(
                    "bytes {split}-{}/{total}",
                    payload.len() - 1,
                    total = payload.len()
                ),
            )
            .with_header("etag", "\"etag-1\"")])
        .await;
        let mut request = request(&server, payload.len(), &temp);
        request.download_url = format!("{}/old?sig=stale-token", server.base_url());
        request.etag = Some("\"etag-1\"".into());
        let downloader = Downloader::with_client(Client::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let refresh_calls = calls.clone();
        let refresh_url = format!("{}/fresh?sig=new-token", server.base_url());
        let expected_size = payload.len() as u64;
        let outcome = downloader
            .download_with_refresh(&request, move || {
                let calls = refresh_calls.clone();
                let url = refresh_url.clone();
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Ok(FreshDownloadUrl {
                        download_url: url,
                        expected_size,
                        etag: Some("\"etag-1\"".into()),
                        last_modified: None,
                    })
                }
            })
            .await
            .unwrap();

        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(outcome.resumed_from, split as u64);
        assert_eq!(std::fs::read(&request.final_path).unwrap(), payload);
        let recorded = server.requests();
        assert_eq!(recorded.len(), 1);
        assert!(recorded[0].target.starts_with("/fresh"));
        server.shutdown().await;
    }

    #[tokio::test]
    async fn changed_validator_on_restart_refresh_discards_part() {
        let old_prefix = vec![1u8; 70 * 1024];
        let new_payload: Vec<u8> = (0..210 * 1024).map(|index| (index % 251) as u8).collect();
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("file.mp4.part"), &old_prefix).unwrap();
        let server = TestServer::start(vec![
            TestResponse::new(200, new_payload.clone()).with_header("etag", "\"etag-new\"")
        ])
        .await;
        let mut request = request(&server, new_payload.len(), &temp);
        request.etag = Some("\"etag-old\"".into());
        let downloader = Downloader::with_client(Client::new());
        let refresh_url = format!("{}/fresh?sig=new-token", server.base_url());
        let expected_size = new_payload.len() as u64;
        let outcome = downloader
            .download_with_refresh(&request, move || {
                let url = refresh_url.clone();
                async move {
                    Ok(FreshDownloadUrl {
                        download_url: url,
                        expected_size,
                        etag: Some("\"etag-new\"".into()),
                        last_modified: None,
                    })
                }
            })
            .await
            .unwrap();

        assert_eq!(outcome.resumed_from, 0);
        assert_eq!(outcome.etag.as_deref(), Some("\"etag-new\""));
        assert_eq!(std::fs::read(&request.final_path).unwrap(), new_payload);
        assert_eq!(server.requests().len(), 1);
        server.shutdown().await;
    }

    #[tokio::test]
    async fn missing_fresh_validator_keeps_part_and_resumes() {
        let new_payload: Vec<u8> = (0..150 * 1024).map(|index| (index % 251) as u8).collect();
        let split = 50 * 1024;
        let old_prefix = new_payload[..split].to_vec();
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("file.mp4.part"), &old_prefix).unwrap();
        let server = TestServer::start(vec![TestResponse::new(206, new_payload[split..].to_vec())
            .with_header(
                "content-range",
                format!(
                    "bytes {split}-{}/{total}",
                    new_payload.len() - 1,
                    total = new_payload.len()
                ),
            )
            .with_header("etag", "\"etag-old\"")])
        .await;
        let mut request = request(&server, new_payload.len(), &temp);
        request.etag = Some("\"etag-old\"".into());
        let downloader = Downloader::with_client(Client::new());
        let refresh_url = format!("{}/fresh?sig=new-token", server.base_url());
        let expected_size = new_payload.len() as u64;
        let outcome = downloader
            .download_with_refresh(&request, move || {
                let url = refresh_url.clone();
                async move {
                    Ok(FreshDownloadUrl {
                        download_url: url,
                        expected_size,
                        etag: None,
                        last_modified: None,
                    })
                }
            })
            .await
            .unwrap();

        assert_eq!(outcome.resumed_from, split as u64);
        assert_eq!(outcome.etag.as_deref(), Some("\"etag-old\""));
        assert_eq!(std::fs::read(&request.final_path).unwrap(), new_payload);
        let recorded = server.requests();
        assert_eq!(recorded.len(), 1);
        assert_eq!(
            recorded[0].header("range"),
            Some(format!("bytes={split}-").as_str())
        );
        assert_eq!(recorded[0].header("if-range"), Some("\"etag-old\""));
        server.shutdown().await;
    }

    #[tokio::test]
    async fn integrity_mismatch_refreshes_and_redownloads() {
        let payload = vec![3u8; 8192];
        let server = TestServer::start(vec![
            TestResponse::new(200, vec![1u8; 100]),
            TestResponse::new(200, payload.clone()),
        ])
        .await;
        let temp = tempfile::tempdir().unwrap();
        let request = request(&server, payload.len(), &temp);
        let downloader = Downloader::with_client(Client::new());
        let refresh_url = format!("{}/fresh?sig=new-token", server.base_url());
        let expected_size = payload.len() as u64;
        let outcome = downloader
            .download_with_refresh(&request, move || {
                let url = refresh_url.clone();
                async move {
                    Ok(FreshDownloadUrl {
                        download_url: url,
                        expected_size,
                        etag: None,
                        last_modified: None,
                    })
                }
            })
            .await
            .unwrap();
        assert_eq!(outcome.sha256, digest(&payload));
        assert_eq!(std::fs::read(&request.final_path).unwrap(), payload);
        server.shutdown().await;
    }

    #[test]
    fn disk_preflight_requires_two_copies_on_the_same_volume() {
        struct Probe {
            available: u64,
            same: bool,
        }
        impl DiskProbe for Probe {
            fn available_bytes(&self, _path: &Path) -> Result<u64> {
                Ok(self.available)
            }
            fn same_volume(&self, _first: &Path, _second: &Path) -> Result<bool> {
                Ok(self.same)
            }
        }
        let size = 10 * 1024 * 1024;
        let staging = Path::new("/tmp/staging");
        let destination = Path::new("/tmp/destination");
        let staging_only = preflight_download(
            &Probe {
                available: required_space(size, false),
                same: false,
            },
            staging,
            None,
            size,
        )
        .unwrap();
        assert_eq!(staging_only.required, size + PREFLIGHT_MARGIN_BYTES);
        assert!(!staging_only.same_volume);

        let shared = preflight_download(
            &Probe {
                available: required_space(size, true),
                same: true,
            },
            staging,
            Some(destination),
            size,
        )
        .unwrap();
        assert_eq!(shared.required, 2 * size + PREFLIGHT_MARGIN_BYTES);
        assert!(shared.same_volume);

        let paused = preflight_download(
            &Probe {
                available: required_space(size, true) - 1,
                same: true,
            },
            staging,
            Some(destination),
            size,
        )
        .unwrap_err();
        assert!(matches!(paused, ExporterError::DiskSpacePaused { .. }));
    }

    #[test]
    fn different_volume_destination_requires_space_on_the_destination() {
        struct Probe {
            staging: u64,
            destination: u64,
        }
        impl DiskProbe for Probe {
            fn available_bytes(&self, path: &Path) -> Result<u64> {
                if path == Path::new("/tmp/staging") {
                    Ok(self.staging)
                } else {
                    Ok(self.destination)
                }
            }
            fn same_volume(&self, _first: &Path, _second: &Path) -> Result<bool> {
                Ok(false)
            }
        }
        let size = 10 * 1024 * 1024;
        let staging = Path::new("/tmp/staging");
        let destination = Path::new("/tmp/destination");
        let error = preflight_download(
            &Probe {
                staging: required_space(size, false),
                destination: required_space(size, false) - 1,
            },
            staging,
            Some(destination),
            size,
        )
        .unwrap_err();
        match error {
            ExporterError::DiskSpacePaused {
                required,
                available,
            } => {
                assert_eq!(required, required_space(size, false));
                assert_eq!(available, required_space(size, false) - 1);
            }
            other => panic!("expected destination disk pause, got {other:?}"),
        }
        let ok = preflight_download(
            &Probe {
                staging: required_space(size, false),
                destination: required_space(size, false),
            },
            staging,
            Some(destination),
            size,
        )
        .unwrap();
        assert!(!ok.same_volume);
    }

    #[test]
    fn windows_volume_identity_uses_stable_path_prefixes() {
        assert_eq!(windows_volume_key(r"C:\Users\Ada"), Some("c:".into()));
        assert_eq!(windows_volume_key(r"\\?\C:\Users\Ada"), Some("c:".into()));
        assert_eq!(windows_volume_key(r"\\.\C:\Users\Ada"), Some("c:".into()));
        assert_eq!(windows_volume_key(r"c:/Users/Ada"), Some("c:".into()));
        assert_eq!(
            windows_volume_key(r"\\Server\Share\folder"),
            Some(r"\\server\share".into())
        );
        assert_eq!(
            windows_volume_key(r"\\?\UNC\Server\Share\folder"),
            Some(r"\\server\share".into())
        );
        assert_eq!(
            windows_volume_key(r"\\?\Volume{ABC-123}\folder"),
            Some(r"\\?\volume{abc-123}".into())
        );
        assert_eq!(windows_volume_key(r"relative\path"), None);
        assert_eq!(windows_volume_key(r"\\server-only"), None);
    }

    #[test]
    fn windows_volume_comparison_distinguishes_drives_and_shares() {
        assert_eq!(
            windows_volume_key(r"C:\one"),
            windows_volume_key(r"\\?\C:\two")
        );
        assert_ne!(windows_volume_key(r"C:\one"), windows_volume_key(r"D:\two"));
        assert_eq!(
            windows_volume_key(r"\\srv\share\one"),
            windows_volume_key(r"\\?\UNC\SRV\SHARE\two")
        );
        assert_ne!(
            windows_volume_key(r"\\srv\share\one"),
            windows_volume_key(r"\\srv\other\two")
        );
    }

    #[test]
    fn insufficient_space_is_persisted_as_paused_not_failed() {
        struct Probe {
            available: u64,
        }
        impl DiskProbe for Probe {
            fn available_bytes(&self, _path: &Path) -> Result<u64> {
                Ok(self.available)
            }
            fn same_volume(&self, _first: &Path, _second: &Path) -> Result<bool> {
                Ok(true)
            }
        }
        let db = ExporterDb::open_in_memory().unwrap();
        let temp = tempfile::tempdir().unwrap();
        let request = DownloadRequest {
            account_id: "account-1".into(),
            destination_id: "dest-1".into(),
            meeting_uuid: "meeting-1".into(),
            zoom_file_id: "file-1".into(),
            download_url: "https://zoom.us/file?sig=secret".into(),
            expected_size: 10 * 1024 * 1024,
            etag: None,
            last_modified: None,
            part_path: temp.path().join("file.mp4.part"),
            final_path: temp.path().join("file.mp4"),
            access_token: None,
            expected_sha256: None,
        };
        let error = prepare_download(&db, &Probe { available: 1024 }, &request, Some(temp.path()))
            .unwrap_err();
        assert!(matches!(error, ExporterError::DiskSpacePaused { .. }));
        let job = db
            .load_download_job("account-1", "meeting-1", "file-1", "dest-1")
            .unwrap()
            .unwrap();
        assert_eq!(job.phase, DownloadPhase::InsufficientDisk);
        assert!(job.failure_reason.unwrap().contains("need"));
    }

    #[tokio::test]
    async fn orphaned_part_cleanup_keeps_active_parts() {
        let temp = tempfile::tempdir().unwrap();
        let active = temp.path().join("active.mp4.part");
        let orphan = temp.path().join("orphan.mp4.part");
        let final_file = temp.path().join("done.mp4");
        std::fs::write(&active, b"active").unwrap();
        std::fs::write(&orphan, b"orphan").unwrap();
        std::fs::write(&final_file, b"done").unwrap();
        let mut active_set = HashSet::new();
        active_set.insert(active.clone());
        let removed = cleanup_orphaned_parts(temp.path(), &active_set)
            .await
            .unwrap();
        assert_eq!(removed, vec![orphan.clone()]);
        assert!(active.exists());
        assert!(!orphan.exists());
        assert!(final_file.exists());
    }

    #[tokio::test]
    async fn transport_error_is_redacted() {
        let server = TestServer::start(vec![TestResponse::new(200, b"ok".to_vec())]).await;
        let temp = tempfile::tempdir().unwrap();
        let request = request(&server, 2, &temp);
        server.shutdown().await;
        let downloader = Downloader::with_client(Client::new());
        let error = downloader.download(&request).await.unwrap_err();
        let text = error.to_string();
        assert!(text.contains("connection failed") || text.contains("request failed"));
        assert!(!text.contains("sig=secret-token"));
    }

    #[tokio::test]
    async fn redirect_chain_is_bounded_and_redacted() {
        let mut responses = Vec::new();
        for index in 0..6 {
            responses.push(
                TestResponse::new(302, Vec::new())
                    .with_header("location", format!("/redirect-{}", index + 1)),
            );
        }
        let server = TestServer::start(responses).await;
        let temp = tempfile::tempdir().unwrap();
        let request = request(&server, 16, &temp);
        let downloader = Downloader::with_client(
            crate::http::build_download_client().expect("production download client builds"),
        );
        let error = downloader.download(&request).await.unwrap_err();
        let text = error.to_string();
        assert!(text.contains("redirect"), "unexpected error: {text}");
        assert!(!text.contains("sig=secret-token"));
        assert_eq!(server.requests().len(), 6);
        server.shutdown().await;
    }

    #[test]
    fn download_request_debug_redacts_signed_url_and_token() {
        let temp = tempfile::tempdir().unwrap();
        let request = DownloadRequest {
            account_id: "account-1".into(),
            destination_id: "dest-1".into(),
            meeting_uuid: "meeting-1".into(),
            zoom_file_id: "file-1".into(),
            download_url: "https://zoom.us/rec/download?token=signed-secret".into(),
            expected_size: 1024,
            etag: None,
            last_modified: None,
            part_path: temp.path().join("file.mp4.part"),
            final_path: temp.path().join("file.mp4"),
            access_token: Some("access-secret".into()),
            expected_sha256: None,
        };
        let text = format!("{request:?}");
        assert!(text.contains("https://zoom.us/rec/download"));
        assert!(!text.contains("signed-secret"));
        assert!(!text.contains("access-secret"));
        assert!(text.contains("<redacted>"));
    }

    #[tokio::test]
    async fn download_401_uses_token_manager_generation_refresh() {
        use crate::oauth::{MemoryTokenStore, TokenBundle, TokenManager};
        use chrono::Duration as ChronoDuration;

        let payload = vec![6u8; 4096];
        let download_server = TestServer::start(vec![
            TestResponse::new(401, b"unauthorized".to_vec()),
            TestResponse::new(200, payload.clone()),
        ])
        .await;
        let token_server = TestServer::start(vec![TestResponse::json(
            200,
            &serde_json::json!({
                "access_token": "access-2",
                "refresh_token": "refresh-2",
                "expires_in": 3600,
                "scope": "recording:read",
                "token_type": "bearer"
            }),
        )])
        .await;

        let bundle = TokenBundle {
            client_id: "client-123".into(),
            access_token: "access-1".into(),
            refresh_token: "refresh-1".into(),
            expires_at: Utc::now() + ChronoDuration::hours(1),
            scope: Some("recording:read".into()),
            token_type: Some("bearer".into()),
            api_url: download_server.base_url(),
        };
        let store = Arc::new(MemoryTokenStore::with_value(
            serde_json::to_string(&bundle).unwrap(),
        ));
        let tokens = Arc::new(
            TokenManager::new(
                store.clone(),
                Client::new(),
                format!("{}/oauth/token", token_server.base_url()),
            )
            .unwrap(),
        );

        let temp = tempfile::tempdir().unwrap();
        let mut request = request(&download_server, payload.len(), &temp);
        // A stale caller snapshot must be ignored in favour of the token
        // manager, and the 401 must go through the generation-aware refresh.
        request.access_token = Some("stale-snapshot".into());
        let downloader = Downloader::with_client_and_tokens(Client::new(), tokens);
        let outcome = downloader.download(&request).await.unwrap();

        assert_eq!(outcome.bytes, payload.len() as u64);
        assert_eq!(std::fs::read(&request.final_path).unwrap(), payload);

        let download_requests = download_server.requests();
        assert_eq!(download_requests.len(), 2);
        assert_eq!(
            download_requests[0].header("authorization"),
            Some("Bearer access-1")
        );
        assert_eq!(
            download_requests[1].header("authorization"),
            Some("Bearer access-2")
        );

        let token_requests = token_server.requests();
        assert_eq!(token_requests.len(), 1);
        assert_eq!(
            token_requests[0].form_value("refresh_token").as_deref(),
            Some("refresh-1")
        );
        assert_eq!(store.write_count(), 1);
        let persisted: TokenBundle = serde_json::from_str(&store.value().unwrap()).unwrap();
        assert_eq!(persisted.access_token, "access-2");
        assert_eq!(persisted.refresh_token, "refresh-2");

        download_server.shutdown().await;
        token_server.shutdown().await;
    }

    #[tokio::test]
    async fn restart_reuses_persisted_downloaded_phase_without_network() {
        struct PanicProbe;
        impl DiskProbe for PanicProbe {
            fn available_bytes(&self, _path: &Path) -> Result<u64> {
                panic!("disk preflight must not run when a completed download is reused");
            }
            fn same_volume(&self, _first: &Path, _second: &Path) -> Result<bool> {
                panic!("disk preflight must not run when a completed download is reused");
            }
        }

        let payload = vec![9u8; 8192];
        let temp = tempfile::tempdir().unwrap();
        let final_path = temp.path().join("file.mp4");
        std::fs::write(&final_path, &payload).unwrap();
        let sha256 = digest(&payload);
        let identity = crate::assets::asset_identity("account-1", "meeting-1", "file-1", &sha256);

        let db = ExporterDb::open_in_memory().unwrap();
        db.upsert_download_job(&DownloadJobUpdate {
            account_id: "account-1",
            meeting_uuid: "meeting-1",
            zoom_file_id: "file-1",
            destination_id: "dest-1",
            phase: DownloadPhase::Downloaded,
            staging_path: Some(&final_path),
            expected_size: Some(payload.len() as u64),
            bytes_downloaded: Some(payload.len() as u64),
            sha256: Some(&sha256),
            asset_id: Some(&identity.asset_id),
            fingerprint: Some(&identity.fingerprint),
            etag: Some("\"etag-1\""),
            last_modified: None,
            failure_reason: None,
        })
        .unwrap();

        let server = TestServer::start(Vec::new()).await;
        let mut request = request(&server, payload.len(), &temp);
        request.access_token = Some("snapshot-token".into());
        request.expected_sha256 = Some(sha256.clone());
        let downloader = Downloader::with_client(Client::new());
        let refresh_calls = Arc::new(AtomicUsize::new(0));
        let counter = refresh_calls.clone();
        let outcome =
            download_with_state(&db, &downloader, &PanicProbe, &request, None, move || {
                let counter = counter.clone();
                async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    Ok(FreshDownloadUrl {
                        download_url: "https://zoom.invalid/should-not-be-used".into(),
                        expected_size: 1,
                        etag: None,
                        last_modified: None,
                    })
                }
            })
            .await
            .unwrap();

        assert!(outcome.reused);
        assert_eq!(outcome.path, final_path);
        assert_eq!(outcome.bytes, payload.len() as u64);
        assert_eq!(outcome.sha256, sha256);
        assert_eq!(refresh_calls.load(Ordering::SeqCst), 0);
        assert!(server.requests().is_empty());

        let job = db
            .load_download_job("account-1", "meeting-1", "file-1", "dest-1")
            .unwrap()
            .unwrap();
        assert_eq!(job.phase, DownloadPhase::Downloaded);
        let events = db.recent_events("account-1", 10).unwrap();
        assert!(events.iter().any(|event| event.event == "download_reused"));
        server.shutdown().await;
    }
}
