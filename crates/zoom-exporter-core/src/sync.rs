//! Sync orchestration: Zoom enumeration review -> streaming downloads ->
//! shared-core discovery/enqueue/upload -> manifest verification.
//!
//! The shared core ledger and the destination manifest/index remain the
//! authority for upload and manifest state. The exporter database is a
//! rebuildable cache of Zoom-specific download state; a deleted exporter
//! database must not cause an already-manifested file to be uploaded again.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::Value;
use tokio::sync::Mutex as AsyncMutex;
use zoom_recording_core::destinations::DestinationProvider;
use zoom_recording_core::integrity::hash_file;
use zoom_recording_core::ledger::{DestinationConfig, Ledger};
use zoom_recording_core::manifest::{metadata_paths, MeetingManifest, MonthlyIndex};
use zoom_recording_core::model::{AssetKind, MeetingRecord, RecordingAsset};
use zoom_recording_core::queue::{QueueLimits, RunReport, UploadQueue, INDEX_INLINE_LIMIT};
use zoom_recording_core::UploadJobStatus;

use crate::api::ZoomApi;
use crate::assets::{
    asset_identity, core_asset_kind, meeting_folder, meeting_identity, staging_file_name,
    staging_paths, MeetingIdentity,
};
use crate::db::{DownloadJobUpdate, ExporterDb};
use crate::download::{
    download_with_state, redacted_error_text, DiskProbe, DownloadRequest, Downloader,
    FreshDownloadUrl,
};
use crate::error::{ExporterError, Result};
use crate::model::{
    DownloadPhase, EnumerationReview, FileAvailability, ItemFailure, MeetingReview,
};

/// The core ledger requires a limit for `verified_jobs`. This bound is far
/// above any realistic history, so a verified asset is never missed because of
/// an arbitrary row cap.
const VERIFIED_JOBS_SCAN_LIMIT: usize = i64::MAX as usize;

/// Per-meeting manifests are small JSON documents; a broken provider response
/// must not grow memory without limit. The monthly index follows the shared
/// core's inline limit instead, so the exporter can read an index it is allowed
/// to create.
const MAX_MANIFEST_BYTES: u64 = 8 * 1024 * 1024;

type ManifestCacheKey = (String, Option<DateTime<Utc>>);
type ManifestCache = HashMap<ManifestCacheKey, Option<MeetingManifest>>;

/// Cooperative run control supplied by the CLI or desktop shell. The exporter
/// checks it between meetings and files, and mirrors it into the shared core
/// queue while an upload batch is running.
pub trait SyncControl: Send + Sync {
    fn paused(&self) -> bool;
    fn cancelled(&self) -> bool;
}

/// Default control for tests and callers that do not need pause/cancel.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopSyncControl;

impl SyncControl for NoopSyncControl {
    fn paused(&self) -> bool {
        false
    }

    fn cancelled(&self) -> bool {
        false
    }
}

/// The result of one exporter sync pass. Download counters are exporter-owned;
/// `core` is the shared upload queue's own report.
#[derive(Debug, Clone, Default)]
pub struct SyncReport {
    pub meetings: usize,
    pub files_ready: usize,
    pub downloads_completed: usize,
    pub downloads_reused: usize,
    pub already_manifested: usize,
    pub assets_enqueued: usize,
    pub manifested: usize,
    pub paused: Option<String>,
    pub failed_files: Vec<ItemFailure>,
    pub core: RunReport,
    /// Staging files manifested by this sync pass, pending cleanup before the
    /// next batch.
    pub(crate) manifested_paths: Vec<PathBuf>,
}

/// Orchestrates exporter downloads and the shared core queue. The caller owns
/// the core ledger, provider, and Zoom clients so the same engine can be used
/// by the CLI, tests, and the desktop shell.
pub struct SyncEngine<'a> {
    db: &'a ExporterDb,
    ledger: Arc<Ledger>,
    provider: Arc<dyn DestinationProvider>,
    destination: DestinationConfig,
    api: &'a ZoomApi,
    downloader: &'a Downloader,
    probe: &'a dyn DiskProbe,
    staging_root: PathBuf,
    destination_root: Option<PathBuf>,
    control: Arc<dyn SyncControl>,
    index_cache: AsyncMutex<Option<Option<MonthlyIndex>>>,
    manifest_cache: AsyncMutex<ManifestCache>,
}

impl<'a> SyncEngine<'a> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        db: &'a ExporterDb,
        ledger: Arc<Ledger>,
        provider: Arc<dyn DestinationProvider>,
        destination: DestinationConfig,
        api: &'a ZoomApi,
        downloader: &'a Downloader,
        probe: &'a dyn DiskProbe,
        staging_root: PathBuf,
        destination_root: Option<PathBuf>,
    ) -> Self {
        Self {
            db,
            ledger,
            provider,
            destination,
            api,
            downloader,
            probe,
            staging_root,
            destination_root,
            control: Arc::new(NoopSyncControl),
            index_cache: AsyncMutex::new(None),
            manifest_cache: AsyncMutex::new(HashMap::new()),
        }
    }

    /// Adds cooperative pause/cancel control. The engine checks the control
    /// between files and mirrors it into the shared core queue.
    pub fn with_control(mut self, control: Arc<dyn SyncControl>) -> Self {
        self.control = control;
        self
    }

    /// Stages every ready recording in the review, records new assets in the
    /// shared core ledger, runs the core upload queue, and reconciles exporter
    /// phases from the destination manifest. A disk/rate-limit/reauthentication
    /// condition pauses the pass without turning the affected item into a
    /// failure.
    pub async fn sync_review(
        &self,
        account_id: &str,
        review: &EnumerationReview,
    ) -> Result<SyncReport> {
        if let Some(reason) = self.control_pause_reason() {
            return Ok(SyncReport {
                paused: Some(reason.to_owned()),
                ..SyncReport::default()
            });
        }
        // Upserting is idempotent and makes the engine self-contained: the core
        // queue's foreign key needs the destination row even when the caller has
        // not recorded it yet.
        self.ledger.upsert_destination(&self.destination)?;
        self.provider.ensure_root().await.map_err(|error| {
            ExporterError::Core(zoom_recording_core::CoreError::Destination(
                error.to_string(),
            ))
        })?;

        let mut report = SyncReport::default();
        let mut pause_reason: Option<String> = None;
        let mut ran_batch = false;

        for meeting in &review.meetings {
            self.wait_while_control_paused().await;
            if let Some(reason) = self.control_pause_reason() {
                pause_reason = Some(reason.to_owned());
                break;
            }
            // Remove staging copies from earlier batches whose manifests were
            // published, keeping disk use bounded to roughly one meeting.
            self.cleanup_manifested_staging(&mut report).await?;
            report.meetings += 1;
            let enqueued_before = report.assets_enqueued;
            match self.stage_meeting(account_id, meeting, &mut report).await {
                Ok(Some(reason)) => {
                    pause_reason = Some(reason);
                    break;
                }
                Ok(None) => {}
                Err(error) => return Err(error),
            }
            // Upload this meeting's staged assets before downloading the next
            // meeting, bounding staging disk use and making progress durable.
            if report.assets_enqueued > enqueued_before {
                self.run_batch(account_id, &mut report).await?;
                ran_batch = true;
            }
        }

        // If no meeting enqueued new assets, still process jobs waiting in the
        // shared ledger from earlier runs. When a batch ran, the queue already
        // drained them; running again would reset failed jobs' retry budgets.
        if !ran_batch {
            self.run_batch(account_id, &mut report).await?;
        }
        if pause_reason.is_none() && self.control.cancelled() {
            pause_reason = Some("sync cancelled by user".to_owned());
        }

        if let Some(reason) = pause_reason {
            report.paused = Some(reason.clone());
            let _ = self
                .db
                .record_event(account_id, "warn", "sync_paused", Some(&reason));
        }
        Ok(report)
    }

    async fn run_batch(&self, account_id: &str, report: &mut SyncReport) -> Result<()> {
        let batch = self.run_core_queue(account_id).await?;
        merge_run_report(&mut report.core, batch);
        self.invalidate_destination_caches().await;
        self.reconcile_manifested(account_id, report).await?;
        self.reconcile_core_failures(account_id, report).await?;
        Ok(())
    }

    /// Surfaces jobs that exhausted the shared queue's retry budget as failed
    /// exporter items, instead of leaving them stuck in `CoreQueued` forever.
    async fn reconcile_core_failures(
        &self,
        account_id: &str,
        report: &mut SyncReport,
    ) -> Result<()> {
        let core_jobs = self.ledger.jobs(&self.destination.id)?;
        if !core_jobs
            .iter()
            .any(|job| job.status == UploadJobStatus::Failed)
        {
            return Ok(());
        }
        let records = self.db.download_jobs(account_id)?;
        for core_job in core_jobs
            .into_iter()
            .filter(|job| job.status == UploadJobStatus::Failed)
        {
            let reason = core_job
                .last_error
                .clone()
                .unwrap_or_else(|| "shared upload failed".into());
            for record in &records {
                if record.destination_id != self.destination.id
                    || record.asset_id.as_deref() != Some(core_job.asset_id.as_str())
                    || record.phase != DownloadPhase::CoreQueued
                {
                    continue;
                }
                self.db.set_download_phase(
                    account_id,
                    &record.meeting_uuid,
                    &record.zoom_file_id,
                    &self.destination.id,
                    DownloadPhase::Failed,
                    Some(&reason),
                    None,
                )?;
                report.failed_files.push(ItemFailure {
                    meeting_uuid: record.meeting_uuid.clone(),
                    zoom_file_id: Some(record.zoom_file_id.clone()),
                    reason: reason.clone(),
                });
            }
        }
        Ok(())
    }

    /// Removes staging copies manifested earlier in this sync pass. Interrupted
    /// and queued jobs, and manifests from earlier runs, keep their staging
    /// files for resume or for the caller's final cleanup.
    async fn cleanup_manifested_staging(&self, report: &mut SyncReport) -> Result<usize> {
        let mut removed = 0usize;
        for path in std::mem::take(&mut report.manifested_paths) {
            if path.extension().and_then(|value| value.to_str()) == Some("part") {
                continue;
            }
            if tokio::fs::try_exists(&path).await.unwrap_or(false) {
                tokio::fs::remove_file(&path).await?;
                removed += 1;
            }
        }
        Ok(removed)
    }

    async fn stage_meeting(
        &self,
        account_id: &str,
        meeting: &MeetingReview,
        report: &mut SyncReport,
    ) -> Result<Option<String>> {
        let meeting_uuid = meeting.meeting.meeting_uuid.clone();
        let started_at = effective_meeting_start(meeting);
        // Persist the effective start time so manifest-path reconciliation is
        // stable even when Zoom omits the meeting start time.
        let mut summary = meeting.meeting.clone();
        if summary.start_time.is_none() {
            summary.start_time = started_at;
        }
        // Rebuild the exporter meeting row on every pass. The exporter database
        // is a cache and may have been deleted between runs; reconciliation
        // needs the effective start time to find the destination manifest.
        self.db.upsert_meeting(account_id, &summary)?;

        let topic = summary.topic.as_deref().unwrap_or("Zoom recording");
        let folder = meeting_folder(&self.staging_root, account_id, &meeting_uuid, Some(topic));
        let identity = meeting_identity(account_id, &meeting_uuid);
        let mut assets: Vec<(String, RecordingAsset)> = Vec::new();

        for file in &meeting.files {
            // A user pause is cooperative: wait here (matching UploadQueue)
            // instead of ending the pass, so Resume continues the same run.
            self.wait_while_control_paused().await;
            if let Some(reason) = self.control_pause_reason() {
                return Ok(Some(reason.to_owned()));
            }
            if file.availability != FileAvailability::Ready {
                continue;
            }
            // A terminal skipped job stays skipped across runs; retrying a
            // vanished recording forever would keep the CLI exit code nonzero.
            let saved_job = self.db.load_download_job(
                account_id,
                &meeting_uuid,
                &file.file.zoom_file_id,
                &self.destination.id,
            )?;
            if saved_job
                .as_ref()
                .map(|job| job.phase == DownloadPhase::Skipped)
                .unwrap_or(false)
            {
                continue;
            }
            report.files_ready += 1;
            let Some(download_url) = file.file.download_url.clone() else {
                continue;
            };
            let expected_size = file.file.file_size.unwrap_or(0).max(0) as u64;
            if expected_size == 0 {
                continue;
            }
            let paths = staging_paths(
                &self.staging_root,
                account_id,
                &meeting_uuid,
                Some(topic),
                &file.file.zoom_file_id,
                file.file.file_type.as_deref(),
                file.file.file_extension.as_deref(),
            );

            // Evidence check before touching the network. The destination
            // manifest/index is authoritative and can prove that this exact
            // Zoom file is already present even when the exporter database or
            // staging file was deleted.
            if let Some(evidence) = self
                .destination_asset_evidence(
                    account_id,
                    &meeting_uuid,
                    &file.file.zoom_file_id,
                    expected_size,
                    started_at,
                )
                .await
            {
                let staging_path = self
                    .matching_staging_path(&paths.final_path, &evidence)
                    .await;
                self.persist_manifested_from_destination(
                    account_id,
                    &meeting_uuid,
                    &file.file.zoom_file_id,
                    staging_path.as_deref(),
                    &evidence,
                )?;
                report.already_manifested += 1;
                let _ = self.db.record_event(
                    account_id,
                    "info",
                    "already_manifested",
                    Some(&format!(
                        "meeting {} file {} matched the destination manifest",
                        meeting_uuid, file.file.zoom_file_id
                    )),
                );
                continue;
            }

            // If staging still exists, a matching destination manifest also
            // proves the item is complete. This fallback covers manifests whose
            // source_file_id was written before the current identity version.
            if let Some(existing) = self
                .existing_staging_asset(
                    account_id,
                    &meeting_uuid,
                    &file.file.zoom_file_id,
                    &paths.final_path,
                    expected_size,
                )
                .await?
            {
                if self
                    .manifest_contains(
                        &meeting_uuid,
                        started_at,
                        &existing.asset_id,
                        &existing.sha256,
                    )
                    .await
                {
                    self.persist_manifested(
                        account_id,
                        &meeting_uuid,
                        &file.file.zoom_file_id,
                        &paths.final_path,
                        &existing,
                    )?;
                    report.already_manifested += 1;
                    let _ = self.db.record_event(
                        account_id,
                        "info",
                        "already_manifested",
                        Some(&format!(
                            "meeting {} file {} matched the destination manifest",
                            meeting_uuid, file.file.zoom_file_id
                        )),
                    );
                    continue;
                }

                // A core job in the verified state is authoritative evidence
                // that the upload completed but manifest publication was
                // interrupted. Reuse staging and let the core queue publish,
                // without downloading or uploading again.
                if self.core_has_verified_asset(&existing.asset_id)? {
                    self.persist_core_queued(
                        account_id,
                        &meeting_uuid,
                        &file.file.zoom_file_id,
                        &paths.final_path,
                        &existing,
                    )?;
                    report.downloads_reused += 1;
                    let _ = self.db.record_event(
                        account_id,
                        "info",
                        "core_verified_reused",
                        Some(&format!(
                            "meeting {} file {} is verified in the core ledger",
                            meeting_uuid, file.file.zoom_file_id
                        )),
                    );
                    continue;
                }
            }

            // A previous attempt may have persisted validators for an
            // interrupted `.part`. Reuse them so a restart can send a
            // conditional Range request instead of truncating the partial file.
            let request = DownloadRequest {
                account_id: account_id.to_owned(),
                destination_id: self.destination.id.clone(),
                meeting_uuid: meeting_uuid.clone(),
                zoom_file_id: file.file.zoom_file_id.clone(),
                download_url,
                expected_size,
                etag: saved_job.as_ref().and_then(|job| job.etag.clone()),
                last_modified: saved_job.as_ref().and_then(|job| job.last_modified.clone()),
                part_path: paths.part_path.clone(),
                final_path: paths.final_path.clone(),
                access_token: None,
                expected_sha256: None,
            };
            let refresh = self.refresh_callback(&meeting_uuid, &file.file.zoom_file_id);

            match download_with_state(
                self.db,
                self.downloader,
                self.probe,
                &request,
                self.destination_root.as_deref(),
                refresh,
            )
            .await
            {
                Ok(outcome) => {
                    if outcome.reused {
                        report.downloads_reused += 1;
                    } else {
                        report.downloads_completed += 1;
                    }
                    let asset_identity = asset_identity(
                        account_id,
                        &meeting_uuid,
                        &file.file.zoom_file_id,
                        &outcome.sha256,
                    );
                    if self
                        .manifest_contains(
                            &meeting_uuid,
                            started_at,
                            &asset_identity.asset_id,
                            &outcome.sha256,
                        )
                        .await
                    {
                        let _ = self.db.set_download_phase(
                            account_id,
                            &meeting_uuid,
                            &file.file.zoom_file_id,
                            &self.destination.id,
                            DownloadPhase::Manifested,
                            None,
                            None,
                        );
                        report.already_manifested += 1;
                        let _ = self.db.record_event(
                            account_id,
                            "info",
                            "already_manifested",
                            Some(&format!(
                                "meeting {} file {} matched the destination manifest after download",
                                meeting_uuid, file.file.zoom_file_id
                            )),
                        );
                        continue;
                    }

                    let kind = core_asset_kind(&file.file);
                    let modified_at = std::fs::metadata(&outcome.path)
                        .and_then(|metadata| metadata.modified())
                        .ok()
                        .map(DateTime::<Utc>::from);
                    assets.push((
                        file.file.zoom_file_id.clone(),
                        RecordingAsset {
                            id: asset_identity.asset_id,
                            meeting_id: identity.core_meeting_id.clone(),
                            path: outcome.path.clone(),
                            file_name: staging_file_name(&file.file),
                            kind: asset_kind(kind),
                            size: outcome.bytes,
                            modified_at,
                            fingerprint: asset_identity.fingerprint,
                            ready: true,
                        },
                    ));
                }
                Err(error @ ExporterError::DiskSpacePaused { .. }) => {
                    return Ok(Some(redacted_error_text(&error)));
                }
                Err(error @ ExporterError::RateLimitedUntil { .. }) => {
                    return Ok(Some(redacted_error_text(&error)));
                }
                Err(error @ ExporterError::ReauthRequired(_)) => {
                    return Ok(Some(redacted_error_text(&error)));
                }
                Err(error @ ExporterError::ControlPaused(_)) => {
                    return Ok(Some(error.to_string()));
                }
                Err(error) if error.is_permanently_unavailable() => {
                    let reason = redacted_error_text(&error);
                    let _ = self.db.set_download_phase(
                        account_id,
                        &meeting_uuid,
                        &file.file.zoom_file_id,
                        &self.destination.id,
                        DownloadPhase::Skipped,
                        Some(&reason),
                        None,
                    );
                    let _ = std::fs::remove_file(&paths.part_path);
                    let _ = self.db.record_event(
                        account_id,
                        "info",
                        "download_skipped",
                        Some(&format!(
                            "meeting {} file {} is no longer available: {}",
                            meeting_uuid, file.file.zoom_file_id, reason
                        )),
                    );
                }
                Err(error) => {
                    let reason = redacted_error_text(&error);
                    let _ =
                        self.db
                            .record_event(account_id, "warn", "download_failed", Some(&reason));
                    report.failed_files.push(ItemFailure {
                        meeting_uuid: meeting_uuid.clone(),
                        zoom_file_id: Some(file.file.zoom_file_id.clone()),
                        reason,
                    });
                }
            }
        }

        if assets.is_empty() {
            return Ok(None);
        }

        let record = build_meeting_record(
            identity,
            &meeting_uuid,
            topic,
            started_at,
            folder,
            assets.iter().map(|(_, asset)| asset.clone()).collect(),
        );
        self.ledger
            .record_discovery(std::slice::from_ref(&record))?;
        let enqueued = self.ledger.enqueue_ready(&self.destination.id)?;
        report.assets_enqueued += enqueued;
        for (zoom_file_id, _) in &assets {
            self.db.set_download_phase(
                account_id,
                &meeting_uuid,
                zoom_file_id,
                &self.destination.id,
                DownloadPhase::CoreQueued,
                None,
                None,
            )?;
        }
        let _ = self.db.record_event(
            account_id,
            "info",
            "core_enqueued",
            Some(&format!(
                "meeting {} assets={} newly_enqueued={}",
                meeting_uuid,
                record.assets.len(),
                enqueued
            )),
        );
        Ok(None)
    }

    async fn run_core_queue(&self, account_id: &str) -> Result<RunReport> {
        let queue = Arc::new(UploadQueue::new(
            self.ledger.clone(),
            self.provider.clone(),
            self.destination.id.clone(),
            QueueLimits::default(),
            self.destination.concurrency,
        ));
        let monitor = tokio::spawn({
            let queue = queue.clone();
            let control = self.control.clone();
            async move {
                loop {
                    if control.cancelled() {
                        queue.stop();
                        return;
                    }
                    if control.paused() {
                        queue.pause();
                    } else {
                        queue.resume();
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        });
        let result = queue.run_until_idle().await;
        monitor.abort();
        let report = result?;
        let _ = self.db.record_event(
            account_id,
            "info",
            "core_queue_finished",
            Some(&format!(
                "processed={} verified={} manifested={} failed={} stopped={}",
                report.processed, report.verified, report.manifested, report.failed, report.stopped
            )),
        );
        if report.failed > 0 {
            let _ = self.db.record_event(
                account_id,
                "warn",
                "core_upload_failed",
                Some(&format!(
                    "{} item(s) failed in the shared upload queue",
                    report.failed
                )),
            );
        }
        Ok(report)
    }

    /// Waits while the user has paused the run, polling at the same short
    /// interval as the shared upload queue. Cancellation exits immediately.
    async fn wait_while_control_paused(&self) {
        while self.control.paused() && !self.control.cancelled() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    fn control_pause_reason(&self) -> Option<&'static str> {
        if self.control.cancelled() {
            Some("sync cancelled by user")
        } else if self.control.paused() {
            Some("sync paused by user")
        } else {
            None
        }
    }

    async fn reconcile_manifested(&self, account_id: &str, report: &mut SyncReport) -> Result<()> {
        for job in self.db.download_jobs(account_id)? {
            if job.destination_id != self.destination.id || job.phase != DownloadPhase::CoreQueued {
                continue;
            }
            let (Some(asset_id), Some(sha256)) = (job.asset_id.as_deref(), job.sha256.as_deref())
            else {
                continue;
            };
            let started_at = self
                .db
                .load_meeting(account_id, &job.meeting_uuid)?
                .and_then(|meeting| meeting.start_time)
                .unwrap_or_else(epoch);
            if self
                .manifest_contains(&job.meeting_uuid, Some(started_at), asset_id, sha256)
                .await
            {
                self.db.set_download_phase(
                    account_id,
                    &job.meeting_uuid,
                    &job.zoom_file_id,
                    &self.destination.id,
                    DownloadPhase::Manifested,
                    None,
                    None,
                )?;
                report.manifested += 1;
                if let Some(path) = &job.staging_path {
                    report.manifested_paths.push(path.clone());
                }
                let _ = self.db.record_event(
                    account_id,
                    "info",
                    "manifested",
                    Some(&format!(
                        "meeting {} file {} verified in the destination manifest",
                        job.meeting_uuid, job.zoom_file_id
                    )),
                );
            }
        }
        Ok(())
    }

    #[allow(clippy::needless_lifetimes)]
    fn refresh_callback<'b>(
        &'b self,
        meeting_uuid: &str,
        zoom_file_id: &str,
    ) -> impl FnMut() -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<FreshDownloadUrl>> + 'b>,
    > {
        let api = self.api;
        let meeting_uuid = meeting_uuid.to_owned();
        let zoom_file_id = zoom_file_id.to_owned();
        move || {
            let api = api;
            let meeting_uuid = meeting_uuid.clone();
            let zoom_file_id = zoom_file_id.clone();
            Box::pin(async move {
                let recordings = api.get_meeting_recordings(&meeting_uuid).await?;
                let file = recordings
                    .files
                    .into_iter()
                    .find(|file| file.zoom_file_id == zoom_file_id)
                    .ok_or_else(|| {
                        ExporterError::Message(format!(
                            "Zoom recording file {zoom_file_id} is no longer available"
                        ))
                    })?;
                let download_url = file.download_url.ok_or_else(|| {
                    ExporterError::Message(format!(
                        "Zoom recording file {zoom_file_id} has no download URL"
                    ))
                })?;
                let expected_size = file.file_size.unwrap_or(0).max(0) as u64;
                if expected_size == 0 {
                    return Err(ExporterError::Message(format!(
                        "Zoom recording file {zoom_file_id} has size zero"
                    )));
                }
                Ok(FreshDownloadUrl {
                    download_url,
                    expected_size,
                    etag: None,
                    last_modified: None,
                })
            })
        }
    }

    async fn existing_staging_asset(
        &self,
        account_id: &str,
        meeting_uuid: &str,
        zoom_file_id: &str,
        final_path: &Path,
        expected_size: u64,
    ) -> Result<Option<StagingEvidence>> {
        if !tokio::fs::try_exists(final_path).await.unwrap_or(false) {
            return Ok(None);
        }
        let Ok((size, sha256)) = hash_file(final_path).await else {
            return Ok(None);
        };
        if size != expected_size {
            return Ok(None);
        }
        let identity = asset_identity(account_id, meeting_uuid, zoom_file_id, &sha256);
        Ok(Some(StagingEvidence {
            asset_id: identity.asset_id,
            fingerprint: identity.fingerprint,
            sha256,
            size,
        }))
    }

    async fn manifest_contains(
        &self,
        meeting_uuid: &str,
        started_at: Option<DateTime<Utc>>,
        asset_id: &str,
        sha256: &str,
    ) -> bool {
        if let Some(manifest) = self.read_manifest(meeting_uuid, started_at).await {
            if manifest.schema_version == 1
                && manifest.meeting_uuid == meeting_uuid
                && manifest.files.iter().any(|file| {
                    file.source_file_id == asset_id
                        && file.sha256.eq_ignore_ascii_case(sha256)
                        && file.status == "completed"
                })
            {
                return true;
            }
        }
        // The monthly index is the second destination-owned evidence source. It
        // can exist when the per-meeting manifest was written by an older run or
        // when the manifest file was removed but the index survived.
        if let Some(index) = self.read_index().await {
            if index.schema_version == 1 {
                return index.meetings.iter().any(|meeting| {
                    meeting.meeting_uuid == meeting_uuid
                        && meeting.files.iter().any(|file| {
                            file.source_file_id == asset_id
                                && file.sha256.eq_ignore_ascii_case(sha256)
                                && file.status == "completed"
                        })
                });
            }
        }
        false
    }

    async fn read_manifest(
        &self,
        meeting_uuid: &str,
        started_at: Option<DateTime<Utc>>,
    ) -> Option<MeetingManifest> {
        let key = (meeting_uuid.to_owned(), started_at);
        {
            let cache = self.manifest_cache.lock().await;
            if let Some(cached) = cache.get(&key) {
                return cached.clone();
            }
        }
        let paths = metadata_paths(meeting_uuid, started_at, epoch());
        let parsed = read_object(
            self.provider.as_ref(),
            &paths.manifest_path,
            MAX_MANIFEST_BYTES,
        )
        .await
        .and_then(|bytes| serde_json::from_slice(&bytes).ok());
        self.manifest_cache.lock().await.insert(key, parsed.clone());
        parsed
    }

    async fn read_index(&self) -> Option<MonthlyIndex> {
        {
            let cache = self.index_cache.lock().await;
            if let Some(cached) = cache.as_ref() {
                return cached.clone();
            }
        }
        let parsed = read_object(
            self.provider.as_ref(),
            "index.json",
            INDEX_INLINE_LIMIT as u64,
        )
        .await
        .and_then(|bytes| serde_json::from_slice(&bytes).ok());
        *self.index_cache.lock().await = Some(parsed.clone());
        parsed
    }

    /// Clears destination metadata caches after the shared queue publishes new
    /// manifests or index entries. A later read must observe those writes.
    async fn invalidate_destination_caches(&self) {
        *self.index_cache.lock().await = None;
        self.manifest_cache.lock().await.clear();
    }

    fn persist_manifested(
        &self,
        account_id: &str,
        meeting_uuid: &str,
        zoom_file_id: &str,
        final_path: &Path,
        evidence: &StagingEvidence,
    ) -> Result<()> {
        self.db.upsert_download_job(&DownloadJobUpdate {
            account_id,
            meeting_uuid,
            zoom_file_id,
            destination_id: &self.destination.id,
            phase: DownloadPhase::Manifested,
            staging_path: Some(final_path),
            expected_size: Some(evidence.size),
            bytes_downloaded: Some(evidence.size),
            sha256: Some(&evidence.sha256),
            asset_id: Some(&evidence.asset_id),
            fingerprint: Some(&evidence.fingerprint),
            etag: None,
            last_modified: None,
            failure_reason: None,
        })?;
        Ok(())
    }

    /// Finds this Zoom file in the destination manifest or monthly index by
    /// recomputing the account-aware asset ID from the recorded SHA-256. The
    /// destination is authoritative: a matching record means the file is
    /// already present even if staging or the exporter database was deleted.
    async fn destination_asset_evidence(
        &self,
        account_id: &str,
        meeting_uuid: &str,
        zoom_file_id: &str,
        expected_size: u64,
        started_at: Option<DateTime<Utc>>,
    ) -> Option<DestinationEvidence> {
        let mut files = Vec::new();
        if let Some(manifest) = self.read_manifest(meeting_uuid, started_at).await {
            if manifest.schema_version == 1 && manifest.meeting_uuid == meeting_uuid {
                files.extend(manifest.files);
            }
        }
        if let Some(index) = self.read_index().await {
            if index.schema_version == 1 {
                for meeting in index.meetings {
                    if meeting.meeting_uuid == meeting_uuid {
                        files.extend(meeting.files);
                    }
                }
            }
        }
        for file in files {
            if file.status != "completed" || file.size_bytes != expected_size {
                continue;
            }
            let identity = asset_identity(account_id, meeting_uuid, zoom_file_id, &file.sha256);
            if identity.asset_id == file.source_file_id {
                return Some(DestinationEvidence {
                    asset_id: identity.asset_id,
                    fingerprint: identity.fingerprint,
                    sha256: file.sha256,
                    size: file.size_bytes,
                });
            }
        }
        None
    }

    /// Returns the staging path only when the file is present and its hash and
    /// size still match the destination evidence. A stale staging file must not
    /// be recorded as the source of an already-manifested item.
    async fn matching_staging_path(
        &self,
        final_path: &Path,
        evidence: &DestinationEvidence,
    ) -> Option<PathBuf> {
        if !tokio::fs::try_exists(final_path).await.unwrap_or(false) {
            return None;
        }
        let Ok((size, sha256)) = hash_file(final_path).await else {
            return None;
        };
        if size == evidence.size && sha256.eq_ignore_ascii_case(&evidence.sha256) {
            Some(final_path.to_path_buf())
        } else {
            None
        }
    }

    fn persist_manifested_from_destination(
        &self,
        account_id: &str,
        meeting_uuid: &str,
        zoom_file_id: &str,
        staging_path: Option<&Path>,
        evidence: &DestinationEvidence,
    ) -> Result<()> {
        self.db.upsert_download_job(&DownloadJobUpdate {
            account_id,
            meeting_uuid,
            zoom_file_id,
            destination_id: &self.destination.id,
            phase: DownloadPhase::Manifested,
            staging_path,
            expected_size: Some(evidence.size),
            bytes_downloaded: Some(evidence.size),
            sha256: Some(&evidence.sha256),
            asset_id: Some(&evidence.asset_id),
            fingerprint: Some(&evidence.fingerprint),
            etag: None,
            last_modified: None,
            failure_reason: None,
        })?;
        Ok(())
    }

    fn persist_core_queued(
        &self,
        account_id: &str,
        meeting_uuid: &str,
        zoom_file_id: &str,
        final_path: &Path,
        evidence: &StagingEvidence,
    ) -> Result<()> {
        self.db.upsert_download_job(&DownloadJobUpdate {
            account_id,
            meeting_uuid,
            zoom_file_id,
            destination_id: &self.destination.id,
            phase: DownloadPhase::CoreQueued,
            staging_path: Some(final_path),
            expected_size: Some(evidence.size),
            bytes_downloaded: Some(evidence.size),
            sha256: Some(&evidence.sha256),
            asset_id: Some(&evidence.asset_id),
            fingerprint: Some(&evidence.fingerprint),
            etag: None,
            last_modified: None,
            failure_reason: None,
        })?;
        Ok(())
    }

    fn core_has_verified_asset(&self, asset_id: &str) -> Result<bool> {
        let verified = self
            .ledger
            .verified_jobs(&self.destination.id, VERIFIED_JOBS_SCAN_LIMIT)?;
        Ok(verified.iter().any(|record| record.asset.id == asset_id))
    }
}

fn merge_run_report(total: &mut RunReport, batch: RunReport) {
    total.processed += batch.processed;
    total.verified += batch.verified;
    total.manifested += batch.manifested;
    total.failed += batch.failed;
    total.stopped += batch.stopped;
    total.failed_jobs += batch.failed_jobs;
}

#[derive(Debug, Clone)]
struct StagingEvidence {
    asset_id: String,
    fingerprint: String,
    sha256: String,
    size: u64,
}

#[derive(Debug, Clone)]
struct DestinationEvidence {
    asset_id: String,
    fingerprint: String,
    sha256: String,
    size: u64,
}

fn asset_kind(kind: &str) -> AssetKind {
    match kind {
        "video" => AssetKind::Video,
        "audio" => AssetKind::Audio,
        "transcript" => AssetKind::Transcript,
        "chat" => AssetKind::Chat,
        "caption" => AssetKind::Caption,
        _ => AssetKind::Other,
    }
}

/// Builds the core meeting record. The raw Zoom meeting UUID is carried in
/// `meeting_id` so the core manifest `meeting_uuid` is the Zoom UUID rather than
/// a folder-derived fallback.
fn build_meeting_record(
    identity: MeetingIdentity,
    meeting_uuid: &str,
    topic: &str,
    started_at: Option<DateTime<Utc>>,
    folder: PathBuf,
    assets: Vec<RecordingAsset>,
) -> MeetingRecord {
    MeetingRecord {
        id: identity.core_meeting_id,
        meeting_id: Some(meeting_uuid.to_owned()),
        topic: topic.to_owned(),
        started_at,
        folder,
        assets,
    }
}

fn effective_meeting_start(meeting: &MeetingReview) -> Option<DateTime<Utc>> {
    meeting
        .meeting
        .start_time
        .or_else(|| {
            meeting
                .files
                .iter()
                .filter_map(|file| file.file.recording_start)
                .min()
        })
        .or_else(|| Some(epoch()))
}

fn epoch() -> DateTime<Utc> {
    DateTime::<Utc>::from_timestamp(0, 0).unwrap_or_else(Utc::now)
}

async fn read_object(
    provider: &dyn DestinationProvider,
    key: &str,
    max_bytes: u64,
) -> Option<Vec<u8>> {
    if !provider.object_exists(key).await.ok()? {
        return None;
    }
    let mut bytes = Vec::new();
    let mut offset = 0u64;
    loop {
        let chunk = provider.read_range(key, offset, 64 * 1024).await.ok()?;
        if chunk.is_empty() {
            break;
        }
        if offset + chunk.len() as u64 > max_bytes {
            return None;
        }
        offset += chunk.len() as u64;
        let chunk_len = chunk.len();
        bytes.extend(chunk);
        if chunk_len < 64 * 1024 {
            break;
        }
    }
    Some(bytes)
}

/// Reads the destination root from a local-folder destination configuration.
/// Cloud destinations return `None`; the caller may still supply an explicit
/// staging-volume hint.
pub fn local_destination_root(config: &DestinationConfig) -> Option<PathBuf> {
    if config.kind != "local" {
        return None;
    }
    serde_json::from_value::<String>(config.config.clone())
        .ok()
        .map(PathBuf::from)
        .or_else(|| {
            config
                .config
                .get("root")
                .and_then(Value::as_str)
                .map(PathBuf::from)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::ExporterDb;
    use crate::download::PREFLIGHT_MARGIN_BYTES;
    use crate::enumeration::EnumerationEngine;
    use crate::model::{
        DateRange, DownloadPhase, EnumerationReview, FileAvailability, MeetingReview,
        MeetingSummary, RecordingFileInfo, ReviewFile,
    };
    use crate::oauth::{MemoryTokenStore, TokenBundle, TokenManager};
    use crate::rate_limit::RetryPolicy;
    use crate::test_server::{TestResponse, TestServer};
    use async_trait::async_trait;
    use bytes::Bytes;
    use chrono::{DateTime, Duration as ChronoDuration, NaiveDate, TimeZone, Utc};
    use reqwest::Client;
    use serde_json::json;
    use sha2::{Digest, Sha256};
    use std::collections::{BTreeMap, HashSet};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::time::Duration;
    use zoom_recording_core::destinations::{
        DestinationFailure, DestinationResult, PutResult, TestConnectionReport, UploadSession,
        UploadedPart,
    };
    use zoom_recording_core::ledger::{DestinationConfig, Ledger};
    use zoom_recording_core::manifest::{metadata_paths, MeetingManifest, MonthlyIndex};
    use zoom_recording_core::model::{MeetingRecord, RecordingAsset};
    use zoom_uploader_agent::provider::destination_provider;

    struct PlentyOfSpace;

    impl DiskProbe for PlentyOfSpace {
        fn available_bytes(&self, _path: &Path) -> Result<u64> {
            Ok(1 << 40)
        }

        fn same_volume(&self, _first: &Path, _second: &Path) -> Result<bool> {
            Ok(true)
        }
    }

    struct TightDisk;

    impl DiskProbe for TightDisk {
        fn available_bytes(&self, _path: &Path) -> Result<u64> {
            Ok(1)
        }

        fn same_volume(&self, _first: &Path, _second: &Path) -> Result<bool> {
            Ok(false)
        }
    }

    struct PanicProbe;

    impl DiskProbe for PanicProbe {
        fn available_bytes(&self, _path: &Path) -> Result<u64> {
            panic!("disk preflight must not run for an already-present destination item")
        }

        fn same_volume(&self, _first: &Path, _second: &Path) -> Result<bool> {
            panic!("disk preflight must not run for an already-present destination item")
        }
    }

    /// Cloud destinations are not on the staging volume. This probe gives
    /// exactly the staging-only requirement (file size + 64 MiB) and fails if
    /// the preflight consults the destination volume.
    struct ExactStagingOnlySpace {
        file_size: u64,
    }

    impl DiskProbe for ExactStagingOnlySpace {
        fn available_bytes(&self, _path: &Path) -> Result<u64> {
            Ok(self.file_size + PREFLIGHT_MARGIN_BYTES)
        }

        fn same_volume(&self, _first: &Path, _second: &Path) -> Result<bool> {
            panic!("cloud destination must not consult the destination volume")
        }
    }

    /// In-memory cloud destination used to exercise the queue, manifest, and
    /// evidence paths without Google credentials or network access. It models
    /// the same object keys and streaming upload contract the core Drive
    /// provider implements.
    struct FakeCloudDestination {
        objects: Mutex<BTreeMap<String, Vec<u8>>>,
        partials: Mutex<BTreeMap<String, Vec<u8>>>,
        uploads: AtomicUsize,
        small_writes: AtomicUsize,
        reads: Mutex<BTreeMap<String, usize>>,
        fail_uploads: AtomicBool,
    }

    impl FakeCloudDestination {
        fn new() -> Self {
            Self {
                objects: Mutex::new(BTreeMap::new()),
                partials: Mutex::new(BTreeMap::new()),
                uploads: AtomicUsize::new(0),
                small_writes: AtomicUsize::new(0),
                reads: Mutex::new(BTreeMap::new()),
                fail_uploads: AtomicBool::new(false),
            }
        }

        fn put_object(&self, key: &str, bytes: Vec<u8>) {
            self.objects
                .lock()
                .expect("fake cloud objects poisoned")
                .insert(key.to_owned(), bytes);
        }

        fn object(&self, key: &str) -> Option<Vec<u8>> {
            self.objects
                .lock()
                .expect("fake cloud objects poisoned")
                .get(key)
                .cloned()
        }

        fn uploads(&self) -> usize {
            self.uploads.load(Ordering::SeqCst)
        }

        fn small_writes(&self) -> usize {
            self.small_writes.load(Ordering::SeqCst)
        }

        fn reads(&self, key: &str) -> usize {
            self.reads
                .lock()
                .expect("fake cloud reads poisoned")
                .get(key)
                .copied()
                .unwrap_or(0)
        }

        fn fail_uploads(&self) {
            self.fail_uploads.store(true, Ordering::SeqCst);
        }
    }

    #[async_trait]
    impl DestinationProvider for FakeCloudDestination {
        fn name(&self) -> &'static str {
            "fake_google_drive"
        }

        async fn test_connection(&self) -> DestinationResult<TestConnectionReport> {
            Ok(TestConnectionReport {
                ok: true,
                message: "fake cloud ready".into(),
            })
        }

        async fn ensure_root(&self) -> DestinationResult<()> {
            Ok(())
        }

        async fn object_exists(&self, key: &str) -> DestinationResult<bool> {
            Ok(self
                .objects
                .lock()
                .expect("fake cloud objects poisoned")
                .contains_key(key))
        }

        async fn read_range(
            &self,
            key: &str,
            offset: u64,
            length: usize,
        ) -> DestinationResult<Vec<u8>> {
            *self
                .reads
                .lock()
                .expect("fake cloud reads poisoned")
                .entry(key.to_owned())
                .or_insert(0) += 1;
            let objects = self.objects.lock().expect("fake cloud objects poisoned");
            let Some(bytes) = objects.get(key) else {
                return Ok(Vec::new());
            };
            let start = offset.min(bytes.len() as u64) as usize;
            let end = start.saturating_add(length).min(bytes.len());
            Ok(bytes[start..end].to_vec())
        }

        async fn write_small_unchecked(
            &self,
            key: &str,
            bytes: Vec<u8>,
        ) -> DestinationResult<PutResult> {
            self.small_writes.fetch_add(1, Ordering::SeqCst);
            self.put_object(key, bytes);
            Ok(PutResult::default())
        }

        async fn begin_upload(
            &self,
            key: &str,
            _size: u64,
            resume_from: Option<u64>,
        ) -> DestinationResult<UploadSession> {
            if self.fail_uploads.load(Ordering::SeqCst) {
                return Err(DestinationFailure::permanent(
                    "destination rejected the upload",
                ));
            }
            let mut partials = self.partials.lock().expect("fake cloud partials poisoned");
            if resume_from == Some(0) {
                partials.remove(key);
            }
            let existing = if resume_from.is_some() {
                partials
                    .get(key)
                    .map(|bytes| bytes.len() as u64)
                    .unwrap_or(0)
            } else {
                0
            };
            Ok(UploadSession {
                key: key.to_owned(),
                next_offset: existing,
                parts: Vec::new(),
                state: serde_json::json!({}),
            })
        }

        async fn put_part(
            &self,
            session: &mut UploadSession,
            chunk: Bytes,
        ) -> DestinationResult<UploadedPart> {
            let size = chunk.len() as u64;
            self.partials
                .lock()
                .expect("fake cloud partials poisoned")
                .entry(session.key.clone())
                .or_default()
                .extend_from_slice(&chunk);
            let part = UploadedPart {
                number: session.parts.len() + 1,
                size,
                identifier: None,
            };
            session.next_offset += size;
            session.parts.push(part.clone());
            Ok(part)
        }

        async fn complete_upload(&self, session: UploadSession) -> DestinationResult<PutResult> {
            let bytes = self
                .partials
                .lock()
                .expect("fake cloud partials poisoned")
                .remove(&session.key)
                .unwrap_or_default();
            self.uploads.fetch_add(1, Ordering::SeqCst);
            self.put_object(&session.key, bytes);
            Ok(PutResult {
                provider_file_id: Some(format!("fake-file-{}", self.uploads())),
                etag: None,
            })
        }

        async fn delete(&self, key: &str) -> DestinationResult<()> {
            self.objects
                .lock()
                .expect("fake cloud objects poisoned")
                .remove(key);
            Ok(())
        }
    }

    fn date(year: i32, month: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(year, month, day).expect("valid test date")
    }

    fn start_time() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2024, 1, 10, 10, 0, 0)
            .single()
            .expect("valid test time")
    }

    fn epoch_for_test() -> DateTime<Utc> {
        DateTime::<Utc>::from_timestamp(0, 0).expect("valid epoch")
    }

    fn payload() -> Vec<u8> {
        (0..64 * 1024).map(|index| (index % 251) as u8).collect()
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        hex::encode(Sha256::digest(bytes))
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

    fn token_bundle(api_url: &str) -> TokenBundle {
        TokenBundle {
            client_id: "client-123".into(),
            access_token: "access-1".into(),
            refresh_token: "refresh-1".into(),
            expires_at: Utc::now() + ChronoDuration::hours(1),
            scope: Some("recording:read".into()),
            token_type: Some("bearer".into()),
            api_url: api_url.trim_end_matches('/').to_owned(),
        }
    }

    fn test_tokens(api_url: &str) -> Arc<TokenManager> {
        test_tokens_with_endpoint(
            api_url,
            &format!("{}/oauth/token", api_url.trim_end_matches('/')),
        )
    }

    fn test_tokens_with_endpoint(api_url: &str, token_endpoint: &str) -> Arc<TokenManager> {
        let bundle = token_bundle(api_url);
        let store = Arc::new(MemoryTokenStore::with_value(
            serde_json::to_string(&bundle).expect("token bundle serializes"),
        ));
        Arc::new(
            TokenManager::new(store, Client::new(), token_endpoint)
                .expect("test token manager builds"),
        )
    }

    fn destination_config(root: &Path) -> DestinationConfig {
        serde_json::from_value(json!({
            "id": "local-test",
            "name": "Local test destination",
            "kind": "local",
            "concurrency": 1,
            "config": { "root": root.to_string_lossy() }
        }))
        .expect("local destination config deserializes")
    }

    fn cloud_destination_config() -> DestinationConfig {
        serde_json::from_value(json!({
            "id": "drive-test",
            "name": "Google Drive test destination",
            "kind": "google_drive",
            "concurrency": 1,
            "config": {
                "client_id": { "$secret": "zoom-cloud-exporter/google-drive/client-id" },
                "client_secret": { "$secret": "zoom-cloud-exporter/google-drive/client-secret" },
                "refresh_token": { "$secret": "zoom-cloud-exporter/google-drive/refresh-token" },
                "root_folder_id": "drive-folder-123"
            }
        }))
        .expect("cloud destination config deserializes")
    }

    fn recording_file_json(file_id: &str, download_url: &str, size: usize) -> serde_json::Value {
        json!({
            "id": file_id,
            "file_type": "MP4",
            "file_extension": "MP4",
            "file_size": size,
            "recording_start": "2024-01-10T10:00:00Z",
            "recording_end": "2024-01-10T10:30:00Z",
            "recording_type": "shared_screen",
            "status": "completed",
            "download_url": download_url
        })
    }

    fn meeting_entry_json(
        meeting_uuid: &str,
        file_id: &str,
        download_url: &str,
        size: usize,
    ) -> serde_json::Value {
        json!({
            "uuid": meeting_uuid,
            "id": 123456789,
            "topic": "Synthetic meeting",
            "start_time": "2024-01-10T10:00:00Z",
            "duration": 30,
            "total_size": size,
            "recording_count": 1,
            "recording_files": [recording_file_json(file_id, download_url, size)]
        })
    }

    fn meeting_detail_json(
        meeting_uuid: &str,
        file_id: &str,
        download_url: &str,
        size: usize,
    ) -> serde_json::Value {
        meeting_entry_json(meeting_uuid, file_id, download_url, size)
    }

    fn review(
        meeting_uuid: &str,
        file_id: &str,
        download_url: String,
        size: usize,
        start: DateTime<Utc>,
    ) -> EnumerationReview {
        let requested = DateRange::new(date(2024, 1, 1), date(2024, 1, 31)).expect("valid range");
        EnumerationReview {
            requested: requested.clone(),
            effective_windows: vec![requested],
            meetings: vec![MeetingReview {
                meeting: MeetingSummary {
                    meeting_uuid: meeting_uuid.into(),
                    numeric_id: Some(123456789),
                    topic: Some("Synthetic meeting".into()),
                    start_time: Some(start),
                    duration_minutes: Some(30),
                    total_size: Some(size as i64),
                    recording_count: Some(1),
                },
                files: vec![ReviewFile {
                    file: RecordingFileInfo {
                        zoom_file_id: file_id.into(),
                        meeting_uuid: meeting_uuid.into(),
                        file_type: Some("MP4".into()),
                        file_extension: Some("MP4".into()),
                        file_size: Some(size as i64),
                        recording_start: Some(start),
                        recording_end: Some(start + ChronoDuration::minutes(30)),
                        recording_type: Some("shared_screen".into()),
                        status: Some("completed".into()),
                        download_url: Some(download_url),
                    },
                    availability: FileAvailability::Ready,
                    reason: None,
                }],
                detail_error: None,
            }],
            empty: false,
            empty_message: None,
            item_failures: Vec::new(),
            rate_limited_until: None,
            paused: None,
        }
    }

    fn file_record_json(
        asset_id: &str,
        sha256: &str,
        size: usize,
        relative_path: &str,
    ) -> serde_json::Value {
        json!({
            "source_file_id": asset_id,
            "file_type": "video",
            "extension": "mp4",
            "relative_path": relative_path,
            "destination_key": relative_path,
            "provider_file_id": null,
            "size_bytes": size,
            "sha256": sha256,
            "status": "completed",
            "exported_at": "2024-01-10T10:30:00Z"
        })
    }

    fn write_destination_manifest(
        destination_root: &Path,
        meeting_uuid: &str,
        start: DateTime<Utc>,
        file: serde_json::Value,
    ) -> PathBuf {
        let paths = metadata_paths(meeting_uuid, Some(start), epoch_for_test());
        let path = destination_root.join(&paths.manifest_path);
        std::fs::create_dir_all(path.parent().expect("manifest parent"))
            .expect("create manifest folder");
        let manifest = json!({
            "schema_version": 1,
            "meeting_uuid": meeting_uuid,
            "topic": "Synthetic meeting",
            "start_time": start.to_rfc3339(),
            "updated_at": "2024-01-10T10:30:00Z",
            "files": [file]
        });
        std::fs::write(
            &path,
            serde_json::to_vec(&manifest).expect("manifest serializes"),
        )
        .expect("write destination manifest");
        path
    }

    fn write_destination_index(
        destination_root: &Path,
        meeting_uuid: &str,
        manifest_path: &str,
        file: serde_json::Value,
    ) -> PathBuf {
        std::fs::create_dir_all(destination_root).expect("create destination root");
        let path = destination_root.join("index.json");
        let index = json!({
            "schema_version": 1,
            "month": "2024-01",
            "updated_at": "2024-01-10T10:30:00Z",
            "meetings": [{
                "meeting_uuid": meeting_uuid,
                "topic": "Synthetic meeting",
                "start_time": "2024-01-10T10:00:00Z",
                "manifest_path": manifest_path,
                "files": [file]
            }]
        });
        std::fs::write(&path, serde_json::to_vec(&index).expect("index serializes"))
            .expect("write destination index");
        path
    }

    #[tokio::test]
    async fn local_folder_end_to_end_is_idempotent_and_manifest_uses_raw_zoom_uuid() {
        let temp = tempfile::tempdir().expect("temp dir");
        let destination_root = temp.path().join("destination");
        let staging_root = temp.path().join("staging");
        let db_path = temp.path().join("exporter.sqlite3");
        let fixture = payload();
        let raw_uuid = "meeting/uuid//one";
        let file_id = "rec-file-1";

        let download_server = TestServer::start(vec![
            TestResponse::new(200, fixture.clone()).with_header("etag", "\"etag-1\"")
        ])
        .await;
        let download_url = format!(
            "{}/download?token=signed-secret",
            download_server.base_url()
        );
        let api_server = TestServer::start(vec![
            TestResponse::json(
                200,
                &json!({
                    "page_count": 1,
                    "page_size": 300,
                    "total_records": 1,
                    "meetings": [meeting_entry_json(raw_uuid, file_id, &download_url, fixture.len())]
                }),
            ),
            TestResponse::json(
                200,
                &meeting_detail_json(raw_uuid, file_id, &download_url, fixture.len()),
            ),
        ])
        .await;
        let tokens = test_tokens(&api_server.base_url());
        let api = ZoomApi::new(tokens.clone(), Client::new(), test_retry());
        let downloader = Downloader::new(tokens.clone()).expect("downloader builds");
        let db = ExporterDb::open(&db_path).expect("exporter db opens");

        let review = {
            let enumeration = EnumerationEngine::new(&api, &db);
            enumeration
                .run(
                    "account-1",
                    DateRange::new(date(2024, 1, 1), date(2024, 1, 31)).expect("valid range"),
                )
                .await
                .expect("enumeration succeeds")
        };
        assert_eq!(review.meetings.len(), 1);
        assert_eq!(
            review.meetings[0].files[0].availability,
            FileAvailability::Ready
        );
        let api_requests = api_server.requests();
        assert_eq!(api_requests.len(), 2);
        assert_eq!(
            api_requests[1].target,
            "/v2/meetings/meeting%252Fuuid%252F%252Fone/recordings"
        );

        let destination = destination_config(&destination_root);
        let provider = destination_provider(&destination).expect("local provider builds");
        let ledger = Arc::new(Ledger::in_memory().expect("in-memory ledger"));
        let probe = PlentyOfSpace;
        let report = {
            let engine = SyncEngine::new(
                &db,
                ledger.clone(),
                provider.clone(),
                destination.clone(),
                &api,
                &downloader,
                &probe,
                staging_root.clone(),
                Some(destination_root.clone()),
            );
            engine
                .sync_review("account-1", &review)
                .await
                .expect("first local export succeeds")
        };
        assert!(report.failed_files.is_empty());
        assert!(report.paused.is_none());
        assert_eq!(report.downloads_completed, 1);
        assert_eq!(report.assets_enqueued, 1);
        assert_eq!(report.core.verified, 1);
        assert_eq!(report.core.manifested, 1);
        assert_eq!(report.manifested, 1);

        let start = start_time();
        let manifest_path = metadata_paths(raw_uuid, Some(start), epoch_for_test());
        let destination_manifest_path = destination_root.join(&manifest_path.manifest_path);
        let manifest_bytes =
            std::fs::read(&destination_manifest_path).expect("read destination manifest");
        let manifest: MeetingManifest =
            serde_json::from_slice(&manifest_bytes).expect("parse destination manifest");
        assert_eq!(manifest.schema_version, 1);
        assert_eq!(manifest.meeting_uuid, raw_uuid);
        assert_eq!(manifest.files.len(), 1);
        let expected_identity =
            asset_identity("account-1", raw_uuid, file_id, &sha256_hex(&fixture));
        assert_eq!(manifest.files[0].source_file_id, expected_identity.asset_id);
        assert_eq!(manifest.files[0].sha256, sha256_hex(&fixture));
        assert_eq!(manifest.files[0].status, "completed");
        assert_eq!(manifest.files[0].size_bytes, fixture.len() as u64);
        let destination_media =
            std::fs::read(destination_root.join(&manifest.files[0].relative_path))
                .expect("read exported media");
        assert_eq!(destination_media, fixture);

        let index: MonthlyIndex = serde_json::from_slice(
            &std::fs::read(destination_root.join("index.json")).expect("read destination index"),
        )
        .expect("parse destination index");
        assert_eq!(index.schema_version, 1);
        assert!(index
            .meetings
            .iter()
            .any(|meeting| meeting.meeting_uuid == raw_uuid));

        let job = db
            .load_download_job("account-1", raw_uuid, file_id, &destination.id)
            .expect("load download job")
            .expect("download job exists");
        assert_eq!(job.phase, DownloadPhase::Manifested);
        assert_eq!(
            job.asset_id.as_deref(),
            Some(expected_identity.asset_id.as_str())
        );

        // Delete the exporter database and rerun the same review. The
        // destination manifest must be enough to skip both download and upload.
        let manifest_before = manifest_bytes.clone();
        drop(db);
        std::fs::remove_file(&db_path).expect("delete exporter database");
        let db = ExporterDb::open(&db_path).expect("reopen exporter database");
        let report = {
            let engine = SyncEngine::new(
                &db,
                ledger.clone(),
                provider.clone(),
                destination.clone(),
                &api,
                &downloader,
                &probe,
                staging_root.clone(),
                Some(destination_root.clone()),
            );
            engine
                .sync_review("account-1", &review)
                .await
                .expect("rerun succeeds")
        };
        assert_eq!(report.downloads_completed, 0);
        assert_eq!(report.downloads_reused, 0);
        assert_eq!(report.already_manifested, 1);
        assert_eq!(report.assets_enqueued, 0);
        assert_eq!(report.core.processed, 0);
        assert_eq!(report.core.manifested, 0);
        assert_eq!(report.manifested, 0);
        assert_eq!(
            std::fs::read(&destination_manifest_path).expect("read manifest after rerun"),
            manifest_before
        );
        assert_eq!(download_server.requests().len(), 1);
        assert_eq!(api_server.requests().len(), 2);
        let job = db
            .load_download_job("account-1", raw_uuid, file_id, &destination.id)
            .expect("load download job after rerun")
            .expect("download job exists after rerun");
        assert_eq!(job.phase, DownloadPhase::Manifested);

        download_server.shutdown().await;
        api_server.shutdown().await;
    }

    #[tokio::test]
    async fn deleted_exporter_database_reuses_destination_manifest() {
        let temp = tempfile::tempdir().expect("temp dir");
        let destination_root = temp.path().join("destination");
        let staging_root = temp.path().join("staging");
        let db_path = temp.path().join("exporter.sqlite3");
        let fixture = payload();
        let raw_uuid = "meeting-existing";
        let file_id = "file-existing";
        let start = start_time();
        let identity = asset_identity("account-1", raw_uuid, file_id, &sha256_hex(&fixture));
        let manifest_path = write_destination_manifest(
            &destination_root,
            raw_uuid,
            start,
            file_record_json(
                &identity.asset_id,
                &sha256_hex(&fixture),
                fixture.len(),
                "2024/01/10/existing.mp4",
            ),
        );

        let api_server = TestServer::start(Vec::new()).await;
        let tokens = test_tokens(&api_server.base_url());
        let api = ZoomApi::new(tokens.clone(), Client::new(), test_retry());
        let downloader = Downloader::new(tokens).expect("downloader builds");
        let db = ExporterDb::open(&db_path).expect("fresh exporter database");
        let destination = destination_config(&destination_root);
        let provider = destination_provider(&destination).expect("local provider builds");
        let ledger = Arc::new(Ledger::in_memory().expect("in-memory ledger"));
        let review = review(
            raw_uuid,
            file_id,
            "https://zoom.invalid/download?token=signed-secret".into(),
            fixture.len(),
            start,
        );
        let report = {
            let engine = SyncEngine::new(
                &db,
                ledger,
                provider,
                destination.clone(),
                &api,
                &downloader,
                &PanicProbe,
                staging_root,
                Some(destination_root.clone()),
            );
            engine
                .sync_review("account-1", &review)
                .await
                .expect("fresh database reconciles the destination manifest")
        };
        assert_eq!(report.already_manifested, 1);
        assert_eq!(report.downloads_completed, 0);
        assert_eq!(report.assets_enqueued, 0);
        assert_eq!(report.core.processed, 0);
        assert_eq!(report.core.manifested, 0);
        assert_eq!(api_server.requests().len(), 0);
        assert!(manifest_path.exists());
        let job = db
            .load_download_job("account-1", raw_uuid, file_id, &destination.id)
            .expect("load download job")
            .expect("download job exists");
        assert_eq!(job.phase, DownloadPhase::Manifested);
        assert_eq!(job.staging_path, None);
        assert_eq!(job.asset_id.as_deref(), Some(identity.asset_id.as_str()));
        api_server.shutdown().await;
    }

    #[tokio::test]
    async fn preexisting_destination_index_skips_upload() {
        let temp = tempfile::tempdir().expect("temp dir");
        let destination_root = temp.path().join("destination");
        let staging_root = temp.path().join("staging");
        let db_path = temp.path().join("exporter.sqlite3");
        let fixture = payload();
        let raw_uuid = "meeting-indexed";
        let file_id = "file-indexed";
        let start = start_time();
        let identity = asset_identity("account-1", raw_uuid, file_id, &sha256_hex(&fixture));
        let index_path = write_destination_index(
            &destination_root,
            raw_uuid,
            "2024/01/10/indexed.json",
            file_record_json(
                &identity.asset_id,
                &sha256_hex(&fixture),
                fixture.len(),
                "2024/01/10/indexed.mp4",
            ),
        );
        let index_before = std::fs::read(&index_path).expect("read index before sync");

        let api_server = TestServer::start(Vec::new()).await;
        let tokens = test_tokens(&api_server.base_url());
        let api = ZoomApi::new(tokens.clone(), Client::new(), test_retry());
        let downloader = Downloader::new(tokens).expect("downloader builds");
        let db = ExporterDb::open(&db_path).expect("fresh exporter database");
        let destination = destination_config(&destination_root);
        let provider = destination_provider(&destination).expect("local provider builds");
        let ledger = Arc::new(Ledger::in_memory().expect("in-memory ledger"));
        let review = review(
            raw_uuid,
            file_id,
            "https://zoom.invalid/download?token=signed-secret".into(),
            fixture.len(),
            start,
        );
        let report = {
            let engine = SyncEngine::new(
                &db,
                ledger,
                provider,
                destination.clone(),
                &api,
                &downloader,
                &PanicProbe,
                staging_root,
                Some(destination_root.clone()),
            );
            engine
                .sync_review("account-1", &review)
                .await
                .expect("fresh database reconciles the destination index")
        };
        assert_eq!(report.already_manifested, 1);
        assert_eq!(report.downloads_completed, 0);
        assert_eq!(report.assets_enqueued, 0);
        assert_eq!(report.core.processed, 0);
        assert_eq!(report.core.manifested, 0);
        assert_eq!(api_server.requests().len(), 0);
        assert_eq!(
            std::fs::read(&index_path).expect("read index after sync"),
            index_before
        );
        let job = db
            .load_download_job("account-1", raw_uuid, file_id, &destination.id)
            .expect("load download job")
            .expect("download job exists");
        assert_eq!(job.phase, DownloadPhase::Manifested);
        assert_eq!(job.staging_path, None);
        api_server.shutdown().await;
    }

    #[tokio::test]
    async fn google_drive_style_cloud_first_export_is_staging_only_and_rerun_is_idempotent() {
        let temp = tempfile::tempdir().expect("temp dir");
        let staging_root = temp.path().join("staging");
        let db_path = temp.path().join("exporter.sqlite3");
        let fixture = payload();
        let raw_uuid = "meeting-drive";
        let file_id = "file-drive";
        let start = start_time();

        let download_server = TestServer::start(vec![
            TestResponse::new(200, fixture.clone()).with_header("etag", "\"etag-drive\"")
        ])
        .await;
        let download_url = format!(
            "{}/download?token=signed-drive-secret",
            download_server.base_url()
        );
        let api_server = TestServer::start(Vec::new()).await;
        let tokens = test_tokens(&api_server.base_url());
        let api = ZoomApi::new(tokens.clone(), Client::new(), test_retry());
        let downloader = Downloader::new(tokens).expect("downloader builds");
        let db = ExporterDb::open(&db_path).expect("exporter database");
        let destination = cloud_destination_config();
        let cloud = Arc::new(FakeCloudDestination::new());
        let ledger = Arc::new(Ledger::in_memory().expect("in-memory ledger"));
        let review = review(raw_uuid, file_id, download_url, fixture.len(), start);
        let probe = ExactStagingOnlySpace {
            file_size: fixture.len() as u64,
        };

        let report = {
            let engine = SyncEngine::new(
                &db,
                ledger.clone(),
                cloud.clone(),
                destination.clone(),
                &api,
                &downloader,
                &probe,
                staging_root.clone(),
                None,
            );
            engine
                .sync_review("account-1", &review)
                .await
                .expect("first cloud export succeeds")
        };
        assert!(report.failed_files.is_empty());
        assert!(report.paused.is_none());
        assert_eq!(report.downloads_completed, 1);
        assert_eq!(report.assets_enqueued, 1);
        assert_eq!(report.core.verified, 1);
        assert_eq!(report.core.manifested, 1);
        assert_eq!(report.manifested, 1);
        assert_eq!(cloud.uploads(), 1);
        let writes_after_first = cloud.small_writes();
        assert!(
            writes_after_first >= 3,
            "expected manifest, index, and README writes"
        );
        assert_eq!(download_server.requests().len(), 1);
        assert_eq!(api_server.requests().len(), 0);

        let identity = asset_identity("account-1", raw_uuid, file_id, &sha256_hex(&fixture));
        let paths = metadata_paths(raw_uuid, Some(start), epoch_for_test());
        let manifest_bytes = cloud
            .object(&paths.manifest_path)
            .expect("cloud manifest exists");
        let manifest: MeetingManifest =
            serde_json::from_slice(&manifest_bytes).expect("parse cloud manifest");
        assert_eq!(manifest.schema_version, 1);
        assert_eq!(manifest.meeting_uuid, raw_uuid);
        assert_eq!(manifest.files.len(), 1);
        assert_eq!(manifest.files[0].source_file_id, identity.asset_id);
        assert_eq!(manifest.files[0].sha256, sha256_hex(&fixture));
        assert_eq!(manifest.files[0].size_bytes, fixture.len() as u64);
        assert_eq!(manifest.files[0].status, "completed");
        let index_bytes = cloud.object("index.json").expect("cloud index exists");
        let index: MonthlyIndex = serde_json::from_slice(&index_bytes).expect("parse cloud index");
        assert_eq!(index.schema_version, 1);
        assert!(index
            .meetings
            .iter()
            .any(|meeting| meeting.meeting_uuid == raw_uuid));

        let job = db
            .load_download_job("account-1", raw_uuid, file_id, &destination.id)
            .expect("load download job")
            .expect("download job exists");
        assert_eq!(job.phase, DownloadPhase::Manifested);

        // The core ledger persists destination config with placeholders only.
        let stored = ledger.destinations().expect("read destinations");
        let stored_config = stored
            .iter()
            .find(|(id, _, _, _)| id == &destination.id)
            .map(|(_, _, _, config)| config)
            .expect("destination stored in core ledger");
        assert_eq!(
            stored_config["client_secret"],
            json!({ "$secret": "zoom-cloud-exporter/google-drive/client-secret" })
        );
        assert_eq!(
            stored_config["refresh_token"],
            json!({ "$secret": "zoom-cloud-exporter/google-drive/refresh-token" })
        );
        let stored_json = stored_config.to_string();
        assert!(!stored_json.contains("drive-client-secret-value"));
        assert!(!stored_json.contains("drive-refresh-value"));

        // No signed URL, Zoom token, or Drive secret appears in run events.
        for event in db.recent_events("account-1", 200).expect("read run events") {
            if let Some(detail) = event.detail.as_deref() {
                assert!(
                    !detail.contains("signed-drive-secret"),
                    "leaked signed URL: {detail}"
                );
                assert!(
                    !detail.contains("access-1"),
                    "leaked access token: {detail}"
                );
                assert!(
                    !detail.contains("refresh-1"),
                    "leaked refresh token: {detail}"
                );
            }
        }

        // Delete the exporter database and rerun against the same cloud folder.
        // The destination manifest/index must be enough to skip download and
        // upload entirely.
        let manifest_before = manifest_bytes.clone();
        let index_before = index_bytes.clone();
        drop(db);
        std::fs::remove_file(&db_path).expect("delete exporter database");
        let db = ExporterDb::open(&db_path).expect("reopen exporter database");
        let report = {
            let engine = SyncEngine::new(
                &db,
                ledger.clone(),
                cloud.clone(),
                destination.clone(),
                &api,
                &downloader,
                &PanicProbe,
                staging_root,
                None,
            );
            engine
                .sync_review("account-1", &review)
                .await
                .expect("cloud rerun succeeds")
        };
        assert_eq!(report.downloads_completed, 0);
        assert_eq!(report.downloads_reused, 0);
        assert_eq!(report.already_manifested, 1);
        assert_eq!(report.assets_enqueued, 0);
        assert_eq!(report.core.processed, 0);
        assert_eq!(report.core.manifested, 0);
        assert_eq!(report.manifested, 0);
        assert_eq!(cloud.uploads(), 1);
        assert_eq!(cloud.small_writes(), writes_after_first);
        assert_eq!(cloud.object(&paths.manifest_path), Some(manifest_before));
        assert_eq!(cloud.object("index.json"), Some(index_before));
        assert_eq!(download_server.requests().len(), 1);
        assert_eq!(api_server.requests().len(), 0);
        let job = db
            .load_download_job("account-1", raw_uuid, file_id, &destination.id)
            .expect("load download job after rerun")
            .expect("download job exists after rerun");
        assert_eq!(job.phase, DownloadPhase::Manifested);

        download_server.shutdown().await;
        api_server.shutdown().await;
    }

    #[tokio::test]
    async fn google_drive_style_cloud_preexisting_index_skips_network_and_upload() {
        let temp = tempfile::tempdir().expect("temp dir");
        let staging_root = temp.path().join("staging");
        let db_path = temp.path().join("exporter.sqlite3");
        let fixture = payload();
        let raw_uuid = "meeting-cloud-indexed";
        let file_id = "file-cloud-indexed";
        let start = start_time();
        let identity = asset_identity("account-1", raw_uuid, file_id, &sha256_hex(&fixture));
        let manifest_path = metadata_paths(raw_uuid, Some(start), epoch_for_test()).manifest_path;

        let cloud = Arc::new(FakeCloudDestination::new());
        cloud.put_object(
            "index.json",
            serde_json::to_vec(&json!({
                "schema_version": 1,
                "month": "2024-01",
                "updated_at": "2024-01-10T10:30:00Z",
                "meetings": [{
                    "meeting_uuid": raw_uuid,
                    "topic": "Synthetic meeting",
                    "start_time": "2024-01-10T10:00:00Z",
                    "manifest_path": manifest_path,
                    "files": [file_record_json(
                        &identity.asset_id,
                        &sha256_hex(&fixture),
                        fixture.len(),
                        "2024/01/10/cloud-indexed.mp4",
                    )]
                }]
            }))
            .expect("index serializes"),
        );

        let api_server = TestServer::start(Vec::new()).await;
        let tokens = test_tokens(&api_server.base_url());
        let api = ZoomApi::new(tokens.clone(), Client::new(), test_retry());
        let downloader = Downloader::new(tokens).expect("downloader builds");
        let db = ExporterDb::open(&db_path).expect("fresh exporter database");
        let destination = cloud_destination_config();
        let ledger = Arc::new(Ledger::in_memory().expect("in-memory ledger"));
        let review = review(
            raw_uuid,
            file_id,
            "https://zoom.invalid/download?token=signed-secret".into(),
            fixture.len(),
            start,
        );
        let report = {
            let engine = SyncEngine::new(
                &db,
                ledger,
                cloud.clone(),
                destination.clone(),
                &api,
                &downloader,
                &PanicProbe,
                staging_root,
                None,
            );
            engine
                .sync_review("account-1", &review)
                .await
                .expect("cloud destination evidence is reconciled")
        };
        assert_eq!(report.already_manifested, 1);
        assert_eq!(report.downloads_completed, 0);
        assert_eq!(report.assets_enqueued, 0);
        assert_eq!(report.core.processed, 0);
        assert_eq!(report.core.manifested, 0);
        assert_eq!(cloud.uploads(), 0);
        assert_eq!(cloud.small_writes(), 0);
        assert_eq!(api_server.requests().len(), 0);
        let job = db
            .load_download_job("account-1", raw_uuid, file_id, &destination.id)
            .expect("load download job")
            .expect("download job exists");
        assert_eq!(job.phase, DownloadPhase::Manifested);
        assert_eq!(job.staging_path, None);
        assert_eq!(job.asset_id.as_deref(), Some(identity.asset_id.as_str()));
        api_server.shutdown().await;
    }

    #[tokio::test]
    async fn verified_core_job_is_recovered_without_redownload() {
        let temp = tempfile::tempdir().expect("temp dir");
        let destination_root = temp.path().join("destination");
        let staging_root = temp.path().join("staging");
        let db_path = temp.path().join("exporter.sqlite3");
        let fixture = payload();
        let raw_uuid = "meeting-verified";
        let file_id = "file-verified";
        let start = start_time();
        let paths = staging_paths(
            &staging_root,
            "account-1",
            raw_uuid,
            Some("Synthetic meeting"),
            file_id,
            Some("MP4"),
            Some("MP4"),
        );
        std::fs::create_dir_all(paths.final_path.parent().expect("staging parent"))
            .expect("create staging folder");
        std::fs::write(&paths.final_path, &fixture).expect("write staging fixture");
        let sha256 = sha256_hex(&fixture);
        let identity = asset_identity("account-1", raw_uuid, file_id, &sha256);
        let meeting_identity = meeting_identity("account-1", raw_uuid);
        let folder = meeting_folder(
            &staging_root,
            "account-1",
            raw_uuid,
            Some("Synthetic meeting"),
        );

        let destination = destination_config(&destination_root);
        let provider = destination_provider(&destination).expect("local provider builds");
        let ledger = Arc::new(Ledger::in_memory().expect("in-memory ledger"));
        ledger
            .upsert_destination(&destination)
            .expect("upsert destination");
        let asset: RecordingAsset = serde_json::from_value(json!({
            "id": identity.asset_id,
            "meeting_id": meeting_identity.core_meeting_id,
            "path": paths.final_path.to_string_lossy(),
            "file_name": format!("{file_id}.mp4"),
            "kind": "video",
            "size": fixture.len(),
            "modified_at": start.to_rfc3339(),
            "fingerprint": identity.fingerprint,
            "ready": true
        }))
        .expect("core asset deserializes");
        let record: MeetingRecord = serde_json::from_value(json!({
            "id": meeting_identity.core_meeting_id,
            "meeting_id": raw_uuid,
            "topic": "Synthetic meeting",
            "started_at": start.to_rfc3339(),
            "folder": folder.to_string_lossy(),
            "assets": [asset]
        }))
        .expect("core meeting record deserializes");
        ledger
            .record_discovery(&[record])
            .expect("record core discovery");
        assert_eq!(
            ledger
                .enqueue_ready(&destination.id)
                .expect("enqueue ready"),
            1
        );
        let claimed = ledger
            .claim_due_jobs(&destination.id, 10, 8)
            .expect("claim due jobs");
        assert_eq!(claimed.len(), 1);
        ledger
            .mark_verified(&claimed[0].job.id, &sha256)
            .expect("mark core job verified");
        assert_eq!(
            ledger
                .verified_jobs(&destination.id, 10)
                .expect("read verified jobs")
                .len(),
            1
        );

        let api_server = TestServer::start(Vec::new()).await;
        let tokens = test_tokens(&api_server.base_url());
        let api = ZoomApi::new(tokens.clone(), Client::new(), test_retry());
        let downloader = Downloader::new(tokens).expect("downloader builds");
        let db = ExporterDb::open(&db_path).expect("exporter database");
        let review = review(
            raw_uuid,
            file_id,
            "https://zoom.invalid/download?token=signed-secret".into(),
            fixture.len(),
            start,
        );
        let report = {
            let engine = SyncEngine::new(
                &db,
                ledger.clone(),
                provider,
                destination.clone(),
                &api,
                &downloader,
                &PanicProbe,
                staging_root.clone(),
                Some(destination_root.clone()),
            );
            engine
                .sync_review("account-1", &review)
                .await
                .expect("verified core job is recovered")
        };
        assert_eq!(report.downloads_completed, 0);
        assert_eq!(report.downloads_reused, 1);
        assert_eq!(report.assets_enqueued, 0);
        assert_eq!(report.core.manifested, 1);
        assert_eq!(report.manifested, 1);
        assert_eq!(api_server.requests().len(), 0);

        let manifest_path = metadata_paths(raw_uuid, Some(start), epoch_for_test());
        let manifest: MeetingManifest = serde_json::from_slice(
            &std::fs::read(destination_root.join(&manifest_path.manifest_path))
                .expect("read recovered manifest"),
        )
        .expect("parse recovered manifest");
        assert_eq!(manifest.meeting_uuid, raw_uuid);
        assert_eq!(manifest.files[0].source_file_id, identity.asset_id);
        assert_eq!(manifest.files[0].sha256, sha256);
        let job = db
            .load_download_job("account-1", raw_uuid, file_id, &destination.id)
            .expect("load download job")
            .expect("download job exists");
        assert_eq!(job.phase, DownloadPhase::Manifested);
        api_server.shutdown().await;
    }

    #[tokio::test]
    async fn verified_job_lookup_is_not_capped_at_one_thousand() {
        let temp = tempfile::tempdir().expect("temp dir");
        let destination = destination_config(&temp.path().join("destination"));
        let provider = destination_provider(&destination).expect("local provider builds");
        let ledger = Arc::new(Ledger::in_memory().expect("in-memory ledger"));
        ledger
            .upsert_destination(&destination)
            .expect("upsert destination");

        let folder = temp.path().join("staging").join("bulk");
        let mut assets: Vec<serde_json::Value> = Vec::new();
        let mut asset_ids = Vec::new();
        for index in 0..1001u32 {
            let id = format!("asset-{index}");
            asset_ids.push(id.clone());
            assets.push(
                serde_json::from_value(json!({
                    "id": id,
                    "meeting_id": "zoom-meeting-bulk",
                    "path": folder.join(format!("{index}.mp4")).to_string_lossy(),
                    "file_name": format!("{index}.mp4"),
                    "kind": "video",
                    "size": 1,
                    "modified_at": start_time().to_rfc3339(),
                    "fingerprint": format!("{index:064x}"),
                    "ready": true
                }))
                .expect("core asset deserializes"),
            );
        }
        let record: MeetingRecord = serde_json::from_value(json!({
            "id": "zoom-meeting-bulk",
            "meeting_id": "zoom-meeting-bulk",
            "topic": "Bulk",
            "started_at": start_time().to_rfc3339(),
            "folder": folder.to_string_lossy(),
            "assets": assets
        }))
        .expect("core meeting record deserializes");
        ledger
            .record_discovery(&[record])
            .expect("record core discovery");
        assert_eq!(
            ledger
                .enqueue_ready(&destination.id)
                .expect("enqueue ready"),
            1001
        );
        let claimed = ledger
            .claim_due_jobs(&destination.id, 2000, 8)
            .expect("claim due jobs");
        assert_eq!(claimed.len(), 1001);
        for job in &claimed {
            ledger
                .mark_verified(&job.job.id, &format!("{:064x}", 0))
                .expect("mark core job verified");
        }

        let api_server = TestServer::start(Vec::new()).await;
        let tokens = test_tokens(&api_server.base_url());
        let api = ZoomApi::new(tokens.clone(), Client::new(), test_retry());
        let downloader = Downloader::new(tokens).expect("downloader builds");
        let db = ExporterDb::open_in_memory().expect("exporter database");
        let engine = SyncEngine::new(
            &db,
            ledger.clone(),
            provider,
            destination.clone(),
            &api,
            &downloader,
            &PlentyOfSpace,
            temp.path().join("staging"),
            Some(temp.path().join("destination")),
        );
        assert!(engine
            .core_has_verified_asset(&asset_ids[1000])
            .expect("verified lookup"));
        assert!(engine
            .core_has_verified_asset(&asset_ids[0])
            .expect("verified lookup"));
        api_server.shutdown().await;
    }

    #[tokio::test]
    async fn destination_metadata_is_cached_within_one_sync_pass() {
        let temp = tempfile::tempdir().expect("temp dir");
        let cloud = Arc::new(FakeCloudDestination::new());
        let start = start_time();
        let manifest_path =
            metadata_paths("meeting-1", Some(start), epoch_for_test()).manifest_path;
        cloud.put_object(
            "index.json",
            serde_json::to_vec(&json!({
                "schema_version": 1,
                "updated_at": "2024-01-01T00:00:00Z",
                "meetings": []
            }))
            .expect("index serializes"),
        );
        cloud.put_object(
            &manifest_path,
            serde_json::to_vec(&json!({
                "schema_version": 1,
                "meeting_uuid": "meeting-1",
                "updated_at": "2024-01-01T00:00:00Z",
                "files": []
            }))
            .expect("manifest serializes"),
        );
        let destination = destination_config(&temp.path().join("destination"));
        let ledger = Arc::new(Ledger::in_memory().expect("in-memory ledger"));
        let api_server = TestServer::start(Vec::new()).await;
        let tokens = test_tokens(&api_server.base_url());
        let api = ZoomApi::new(tokens.clone(), Client::new(), test_retry());
        let downloader = Downloader::new(tokens).expect("downloader builds");
        let db = ExporterDb::open_in_memory().expect("exporter database");
        let engine = SyncEngine::new(
            &db,
            ledger,
            cloud.clone(),
            destination,
            &api,
            &downloader,
            &PlentyOfSpace,
            temp.path().join("staging"),
            None,
        );
        let _ = engine
            .destination_asset_evidence("account-1", "meeting-1", "file-1", 1024, Some(start))
            .await;
        let _ = engine
            .destination_asset_evidence("account-1", "meeting-1", "file-1", 1024, Some(start))
            .await;
        let _ = engine
            .destination_asset_evidence("account-1", "meeting-2", "file-1", 1024, Some(start))
            .await;
        assert_eq!(cloud.reads("index.json"), 1);
        assert_eq!(cloud.reads(&manifest_path), 1);

        engine.invalidate_destination_caches().await;
        let _ = engine
            .destination_asset_evidence("account-1", "meeting-1", "file-1", 1024, Some(start))
            .await;
        assert_eq!(cloud.reads("index.json"), 2);
        assert_eq!(cloud.reads(&manifest_path), 2);
        api_server.shutdown().await;
    }

    #[tokio::test]
    async fn oversized_metadata_object_is_ignored() {
        let cloud = Arc::new(FakeCloudDestination::new());
        let small = serde_json::to_vec(&"small".repeat(1024)).expect("small JSON serializes");
        cloud.put_object("small.json", small.clone());
        assert_eq!(
            read_object(cloud.as_ref(), "small.json", MAX_MANIFEST_BYTES).await,
            Some(small)
        );
        let oversized =
            serde_json::to_vec(&"x".repeat(MAX_MANIFEST_BYTES as usize)).expect("large JSON");
        cloud.put_object("big.json", oversized);
        assert_eq!(
            read_object(cloud.as_ref(), "big.json", MAX_MANIFEST_BYTES).await,
            None
        );
    }

    #[tokio::test]
    async fn reads_an_index_larger_than_the_manifest_limit() {
        let temp = tempfile::tempdir().expect("temp dir");
        let cloud = Arc::new(FakeCloudDestination::new());
        let topic = "x".repeat(9 * 1024 * 1024);
        let index = serde_json::json!({
            "schema_version": 1,
            "updated_at": "2024-01-01T00:00:00Z",
            "meetings": [{
                "meeting_uuid": "meeting-big",
                "topic": topic,
                "manifest_path": "meetings/2024/01/01/meeting-big/manifest.json",
                "files": []
            }]
        });
        let bytes = serde_json::to_vec(&index).expect("index serializes");
        assert!(bytes.len() as u64 > MAX_MANIFEST_BYTES);
        assert!(bytes.len() as u64 <= INDEX_INLINE_LIMIT as u64);
        cloud.put_object("index.json", bytes);

        let destination = destination_config(&temp.path().join("destination"));
        let ledger = Arc::new(Ledger::in_memory().expect("in-memory ledger"));
        let api_server = TestServer::start(Vec::new()).await;
        let tokens = test_tokens(&api_server.base_url());
        let api = ZoomApi::new(tokens.clone(), Client::new(), test_retry());
        let downloader = Downloader::new(tokens).expect("downloader builds");
        let db = ExporterDb::open_in_memory().expect("exporter database");
        let engine = SyncEngine::new(
            &db,
            ledger,
            cloud.clone(),
            destination,
            &api,
            &downloader,
            &PlentyOfSpace,
            temp.path().join("staging"),
            None,
        );
        let parsed = engine.read_index().await.expect("large index is read");
        assert_eq!(parsed.schema_version, 1);
        assert_eq!(parsed.meetings.len(), 1);
        assert_eq!(parsed.meetings[0].topic.as_deref(), Some(topic.as_str()));
        // The same object exceeds the manifest cap; only the index path may
        // read it.
        assert_eq!(
            read_object(cloud.as_ref(), "index.json", MAX_MANIFEST_BYTES).await,
            None
        );
        api_server.shutdown().await;
    }

    #[tokio::test]
    async fn failed_download_is_retryable_and_keeps_staging() {
        let temp = tempfile::tempdir().expect("temp dir");
        let destination_root = temp.path().join("destination");
        let staging_root = temp.path().join("staging");
        let db_path = temp.path().join("exporter.sqlite3");
        let fixture = payload();
        let raw_uuid = "meeting-retry";
        let file_id = "file-retry";
        let start = start_time();
        let download_server = TestServer::start(vec![
            TestResponse::new(500, b"temporary failure".to_vec()),
            TestResponse::new(200, fixture.clone()).with_header("etag", "\"etag-1\""),
        ])
        .await;
        let download_url = format!(
            "{}/download?token=signed-secret",
            download_server.base_url()
        );
        let api_server = TestServer::start(Vec::new()).await;
        let tokens = test_tokens(&api_server.base_url());
        let api = ZoomApi::new(tokens.clone(), Client::new(), test_retry());
        let downloader = Downloader::new(tokens).expect("downloader builds");
        let db = ExporterDb::open(&db_path).expect("exporter database");
        let destination = destination_config(&destination_root);
        let provider = destination_provider(&destination).expect("local provider builds");
        let ledger = Arc::new(Ledger::in_memory().expect("in-memory ledger"));
        let review = review(raw_uuid, file_id, download_url, fixture.len(), start);
        let paths = staging_paths(
            &staging_root,
            "account-1",
            raw_uuid,
            Some("Synthetic meeting"),
            file_id,
            Some("MP4"),
            Some("MP4"),
        );

        let report = {
            let engine = SyncEngine::new(
                &db,
                ledger.clone(),
                provider.clone(),
                destination.clone(),
                &api,
                &downloader,
                &PlentyOfSpace,
                staging_root.clone(),
                Some(destination_root.clone()),
            );
            engine
                .sync_review("account-1", &review)
                .await
                .expect("failed download is reported, not fatal")
        };
        assert_eq!(report.failed_files.len(), 1);
        assert_eq!(
            report.failed_files[0].zoom_file_id.as_deref(),
            Some(file_id)
        );
        assert!(report.failed_files[0].reason.contains("HTTP 500"));
        assert!(report.paused.is_none());
        assert_eq!(report.downloads_completed, 0);
        let job = db
            .load_download_job("account-1", raw_uuid, file_id, &destination.id)
            .expect("load failed job")
            .expect("failed job exists");
        assert_eq!(job.phase, DownloadPhase::Failed);
        assert_eq!(job.attempts, 1);
        assert!(job.next_retry_at.is_some());
        assert_eq!(job.staging_path.as_deref(), Some(paths.part_path.as_path()));
        assert!(paths.part_path.exists(), "the .part file must be retained");

        let report = {
            let engine = SyncEngine::new(
                &db,
                ledger,
                provider,
                destination.clone(),
                &api,
                &downloader,
                &PlentyOfSpace,
                staging_root.clone(),
                Some(destination_root.clone()),
            );
            engine
                .sync_review("account-1", &review)
                .await
                .expect("retry succeeds")
        };
        assert!(report.failed_files.is_empty());
        assert_eq!(report.downloads_completed, 1);
        assert_eq!(report.core.manifested, 1);
        assert_eq!(report.manifested, 1);
        assert!(
            !paths.part_path.exists(),
            "the .part file is renamed on success"
        );
        assert_eq!(
            std::fs::read(&paths.final_path).expect("read final staging file"),
            fixture
        );
        let job = db
            .load_download_job("account-1", raw_uuid, file_id, &destination.id)
            .expect("load retried job")
            .expect("retried job exists");
        assert_eq!(job.phase, DownloadPhase::Manifested);
        assert_eq!(download_server.requests().len(), 2);
        assert_eq!(api_server.requests().len(), 0);

        download_server.shutdown().await;
        api_server.shutdown().await;
    }

    #[tokio::test]
    async fn vanished_recording_is_skipped_and_not_retried() {
        let temp = tempfile::tempdir().expect("temp dir");
        let destination_root = temp.path().join("destination");
        let staging_root = temp.path().join("staging");
        let db_path = temp.path().join("exporter.sqlite3");
        let fixture = payload();
        let raw_uuid = "meeting-vanished";
        let file_id = "file-vanished";
        let start = start_time();
        let download_server =
            TestServer::start(vec![TestResponse::new(404, b"gone".to_vec())]).await;
        let download_url = format!(
            "{}/download?token=signed-secret",
            download_server.base_url()
        );
        let api_server = TestServer::start(Vec::new()).await;
        let tokens = test_tokens(&api_server.base_url());
        let api = ZoomApi::new(tokens.clone(), Client::new(), test_retry());
        let downloader = Downloader::new(tokens).expect("downloader builds");
        let db = ExporterDb::open(&db_path).expect("exporter database");
        let destination = destination_config(&destination_root);
        let provider = destination_provider(&destination).expect("local provider builds");
        let ledger = Arc::new(Ledger::in_memory().expect("in-memory ledger"));
        let review = review(raw_uuid, file_id, download_url, fixture.len(), start);
        let paths = staging_paths(
            &staging_root,
            "account-1",
            raw_uuid,
            Some("Synthetic meeting"),
            file_id,
            Some("MP4"),
            Some("MP4"),
        );

        let report = {
            let engine = SyncEngine::new(
                &db,
                ledger.clone(),
                provider.clone(),
                destination.clone(),
                &api,
                &downloader,
                &PlentyOfSpace,
                staging_root.clone(),
                Some(destination_root.clone()),
            );
            engine
                .sync_review("account-1", &review)
                .await
                .expect("vanished recording is skipped, not fatal")
        };
        assert!(report.failed_files.is_empty());
        assert_eq!(report.downloads_completed, 0);
        let job = db
            .load_download_job("account-1", raw_uuid, file_id, &destination.id)
            .expect("load skipped job")
            .expect("skipped job exists");
        assert_eq!(job.phase, DownloadPhase::Skipped);
        assert!(job.failure_reason.as_deref().unwrap().contains("404"));
        assert!(!paths.part_path.exists());
        assert_eq!(download_server.requests().len(), 1);

        let report = {
            let engine = SyncEngine::new(
                &db,
                ledger,
                provider,
                destination.clone(),
                &api,
                &downloader,
                &PlentyOfSpace,
                staging_root.clone(),
                Some(destination_root.clone()),
            );
            engine
                .sync_review("account-1", &review)
                .await
                .expect("second run skips the vanished recording")
        };
        assert!(report.failed_files.is_empty());
        assert_eq!(report.downloads_completed, 0);
        assert_eq!(download_server.requests().len(), 1);

        download_server.shutdown().await;
        api_server.shutdown().await;
    }

    #[tokio::test]
    async fn per_meeting_batch_flushes_uploads_before_a_rate_limit_pause() {
        let temp = tempfile::tempdir().expect("temp dir");
        let staging_root = temp.path().join("staging");
        let db_path = temp.path().join("exporter.sqlite3");
        let fixture = payload();
        let start = start_time();
        let download_server = TestServer::start(vec![
            TestResponse::new(200, fixture.clone()).with_header("etag", "\"etag-1\""),
            TestResponse::new(429, b"slow down".to_vec())
                .with_header("retry-after", "3600")
                .with_header("x-ratelimit-type", "Daily")
                .with_header("x-ratelimit-remaining", "0"),
        ])
        .await;
        let first_url = format!("{}/download/one?token=signed", download_server.base_url());
        let second_url = format!("{}/download/two?token=signed", download_server.base_url());
        let api_server = TestServer::start(Vec::new()).await;
        let tokens = test_tokens(&api_server.base_url());
        let api = ZoomApi::new(tokens.clone(), Client::new(), test_retry());
        let downloader = Downloader::new(tokens).expect("downloader builds");
        let db = ExporterDb::open(&db_path).expect("exporter database");
        let cloud = Arc::new(FakeCloudDestination::new());
        let destination = destination_config(&temp.path().join("destination"));
        let ledger = Arc::new(Ledger::in_memory().expect("in-memory ledger"));
        let mut combined = review("meeting-1", "file-1", first_url, fixture.len(), start);
        let second = review("meeting-2", "file-2", second_url, fixture.len(), start);
        combined.meetings.extend(second.meetings);

        let report = {
            let engine = SyncEngine::new(
                &db,
                ledger,
                cloud.clone(),
                destination.clone(),
                &api,
                &downloader,
                &PlentyOfSpace,
                staging_root,
                None,
            );
            engine
                .sync_review("account-1", &combined)
                .await
                .expect("pause after the first meeting's batch is reported")
        };
        assert!(report.paused.as_deref().unwrap().contains("rate limit"));
        assert_eq!(report.downloads_completed, 1);
        assert!(report.core.processed >= 1);
        assert!(report.core.manifested >= 1);
        assert!(cloud.uploads() >= 1);
        let manifest_path =
            metadata_paths("meeting-1", Some(start), epoch_for_test()).manifest_path;
        assert!(cloud.object(&manifest_path).is_some());
        assert_eq!(download_server.requests().len(), 2);
        download_server.shutdown().await;
        api_server.shutdown().await;
    }

    #[tokio::test]
    async fn failed_core_upload_is_surfaced_as_a_failed_item() {
        let temp = tempfile::tempdir().expect("temp dir");
        let fixture = payload();
        let start = start_time();
        let download_server =
            TestServer::start(vec![TestResponse::new(200, fixture.clone())]).await;
        let download_url = format!("{}/download?token=signed", download_server.base_url());
        let api_server = TestServer::start(Vec::new()).await;
        let tokens = test_tokens(&api_server.base_url());
        let api = ZoomApi::new(tokens.clone(), Client::new(), test_retry());
        let downloader = Downloader::new(tokens).expect("downloader builds");
        let db = ExporterDb::open(&temp.path().join("exporter.sqlite3")).expect("exporter db");
        let cloud = Arc::new(FakeCloudDestination::new());
        cloud.fail_uploads();
        let destination = destination_config(&temp.path().join("destination"));
        let ledger = Arc::new(Ledger::in_memory().expect("in-memory ledger"));
        let review = review("meeting-1", "file-1", download_url, fixture.len(), start);

        let report = {
            let engine = SyncEngine::new(
                &db,
                ledger,
                cloud.clone(),
                destination.clone(),
                &api,
                &downloader,
                &PlentyOfSpace,
                temp.path().join("staging"),
                None,
            );
            engine
                .sync_review("account-1", &review)
                .await
                .expect("upload failure is reported, not fatal")
        };
        assert_eq!(report.core.failed_jobs, 1);
        assert_eq!(report.failed_files.len(), 1);
        assert!(report.failed_files[0].reason.contains("rejected"));
        let job = db
            .load_download_job("account-1", "meeting-1", "file-1", &destination.id)
            .expect("load failed job")
            .expect("failed job exists");
        assert_eq!(job.phase, DownloadPhase::Failed);
        assert!(job.failure_reason.as_deref().unwrap().contains("rejected"));
        download_server.shutdown().await;
        api_server.shutdown().await;
    }

    struct CancelDuringUploadControl {
        cloud: Arc<FakeCloudDestination>,
    }

    impl SyncControl for CancelDuringUploadControl {
        fn paused(&self) -> bool {
            false
        }

        fn cancelled(&self) -> bool {
            // The first upload marks the run cancelled. The queue monitor or
            // the post-batch check then reports the run as paused instead of
            // silently finishing it.
            self.cloud.uploads() > 0
        }
    }

    #[tokio::test]
    async fn cancellation_during_upload_marks_the_run_paused() {
        let temp = tempfile::tempdir().expect("temp dir");
        let fixture = payload();
        let start = start_time();
        let download_server =
            TestServer::start(vec![TestResponse::new(200, fixture.clone())]).await;
        let download_url = format!("{}/download?token=signed", download_server.base_url());
        let api_server = TestServer::start(Vec::new()).await;
        let tokens = test_tokens(&api_server.base_url());
        let api = ZoomApi::new(tokens.clone(), Client::new(), test_retry());
        let downloader = Downloader::new(tokens).expect("downloader builds");
        let db = ExporterDb::open(&temp.path().join("exporter.sqlite3")).expect("exporter db");
        let cloud = Arc::new(FakeCloudDestination::new());
        let destination = destination_config(&temp.path().join("destination"));
        let ledger = Arc::new(Ledger::in_memory().expect("in-memory ledger"));
        let review = review("meeting-1", "file-1", download_url, fixture.len(), start);
        let control = CancelDuringUploadControl {
            cloud: cloud.clone(),
        };

        let report = {
            let engine = SyncEngine::new(
                &db,
                ledger,
                cloud.clone(),
                destination.clone(),
                &api,
                &downloader,
                &PlentyOfSpace,
                temp.path().join("staging"),
                None,
            )
            .with_control(Arc::new(control));
            engine
                .sync_review("account-1", &review)
                .await
                .expect("cancel is reported, not fatal")
        };
        assert_eq!(report.paused.as_deref(), Some("sync cancelled by user"));
        assert!(cloud.uploads() > 0);
        let job = db
            .load_download_job("account-1", "meeting-1", "file-1", &destination.id)
            .expect("load job")
            .expect("job exists");
        assert_ne!(job.phase, DownloadPhase::Failed);
        download_server.shutdown().await;
        api_server.shutdown().await;
    }

    struct ResumeAfterDelayControl {
        paused_calls: AtomicUsize,
    }

    impl ResumeAfterDelayControl {
        fn new() -> Self {
            Self {
                paused_calls: AtomicUsize::new(0),
            }
        }
    }

    impl SyncControl for ResumeAfterDelayControl {
        fn paused(&self) -> bool {
            // False for the initial run check and the meeting boundary, true
            // for the download-phase checks, then false so the run resumes.
            let call = self.paused_calls.fetch_add(1, Ordering::SeqCst) + 1;
            (4..=6).contains(&call)
        }

        fn cancelled(&self) -> bool {
            false
        }
    }

    #[tokio::test]
    async fn pause_during_download_phase_waits_and_resumes() {
        let temp = tempfile::tempdir().expect("temp dir");
        let destination_root = temp.path().join("destination");
        let staging_root = temp.path().join("staging");
        let db_path = temp.path().join("exporter.sqlite3");
        let fixture = payload();
        let raw_uuid = "meeting-paused";
        let file_id = "file-paused";
        let start = start_time();
        let download_server = TestServer::start(vec![
            TestResponse::new(200, fixture.clone()).with_header("etag", "\"etag-1\"")
        ])
        .await;
        let download_url = format!(
            "{}/download?token=signed-secret",
            download_server.base_url()
        );
        let api_server = TestServer::start(Vec::new()).await;
        let tokens = test_tokens(&api_server.base_url());
        let api = ZoomApi::new(tokens.clone(), Client::new(), test_retry());
        let downloader = Downloader::new(tokens).expect("downloader builds");
        let db = ExporterDb::open(&db_path).expect("exporter database");
        let destination = destination_config(&destination_root);
        let provider = destination_provider(&destination).expect("local provider builds");
        let ledger = Arc::new(Ledger::in_memory().expect("in-memory ledger"));
        let review = review(raw_uuid, file_id, download_url, fixture.len(), start);
        let report = {
            let engine = SyncEngine::new(
                &db,
                ledger,
                provider,
                destination,
                &api,
                &downloader,
                &PlentyOfSpace,
                staging_root.clone(),
                Some(destination_root.clone()),
            )
            .with_control(Arc::new(ResumeAfterDelayControl::new()));
            engine
                .sync_review("account-1", &review)
                .await
                .expect("paused run resumes and completes")
        };
        assert!(report.paused.is_none());
        assert!(report.failed_files.is_empty());
        assert_eq!(report.downloads_completed, 1);
        assert_eq!(report.manifested, 1);
        let paths = staging_paths(
            &staging_root,
            "account-1",
            raw_uuid,
            Some("Synthetic meeting"),
            file_id,
            Some("MP4"),
            Some("MP4"),
        );
        assert_eq!(std::fs::read(&paths.final_path).unwrap(), fixture);
        download_server.shutdown().await;
        api_server.shutdown().await;
    }

    #[tokio::test]
    async fn interrupted_part_resumes_with_range_and_saved_validators() {
        let temp = tempfile::tempdir().expect("temp dir");
        let destination_root = temp.path().join("destination");
        let staging_root = temp.path().join("staging");
        let db_path = temp.path().join("exporter.sqlite3");
        let fixture = payload();
        let split = fixture.len() / 4;
        let raw_uuid = "meeting-resume";
        let file_id = "file-resume";
        let start = start_time();
        let paths = staging_paths(
            &staging_root,
            "account-1",
            raw_uuid,
            Some("Synthetic meeting"),
            file_id,
            Some("MP4"),
            Some("MP4"),
        );
        std::fs::create_dir_all(paths.final_path.parent().expect("staging parent"))
            .expect("create staging folder");
        std::fs::write(&paths.part_path, &fixture[..split]).expect("write partial download");

        let download_server =
            TestServer::start(vec![TestResponse::new(206, fixture[split..].to_vec())
                .with_header(
                    "content-range",
                    format!(
                        "bytes {split}-{}/{total}",
                        fixture.len() - 1,
                        total = fixture.len()
                    ),
                )
                .with_header("etag", "\"etag-1\"")])
            .await;
        let download_url = format!(
            "{}/download?token=signed-secret",
            download_server.base_url()
        );
        let api_server = TestServer::start(vec![TestResponse::json(
            200,
            &meeting_detail_json(raw_uuid, file_id, &download_url, fixture.len()),
        )])
        .await;
        let tokens = test_tokens(&api_server.base_url());
        let api = ZoomApi::new(tokens.clone(), Client::new(), test_retry());
        let downloader = Downloader::new(tokens).expect("downloader builds");
        let db = ExporterDb::open(&db_path).expect("exporter database");
        let destination = destination_config(&destination_root);
        let provider = destination_provider(&destination).expect("local provider builds");
        let ledger = Arc::new(Ledger::in_memory().expect("in-memory ledger"));
        let review = review(raw_uuid, file_id, download_url, fixture.len(), start);

        db.upsert_download_job(&DownloadJobUpdate {
            account_id: "account-1",
            meeting_uuid: raw_uuid,
            zoom_file_id: file_id,
            destination_id: &destination.id,
            phase: DownloadPhase::Failed,
            staging_path: Some(&paths.part_path),
            expected_size: Some(fixture.len() as u64),
            bytes_downloaded: Some(split as u64),
            sha256: None,
            asset_id: None,
            fingerprint: None,
            etag: Some("\"etag-1\""),
            last_modified: None,
            failure_reason: Some("connection interrupted"),
        })
        .expect("interrupted job stores");

        let report = {
            let engine = SyncEngine::new(
                &db,
                ledger,
                provider,
                destination.clone(),
                &api,
                &downloader,
                &PlentyOfSpace,
                staging_root.clone(),
                Some(destination_root.clone()),
            );
            engine
                .sync_review("account-1", &review)
                .await
                .expect("interrupted download resumes")
        };
        assert!(report.failed_files.is_empty());
        assert_eq!(report.downloads_completed, 1);
        assert_eq!(report.manifested, 1);
        assert_eq!(
            std::fs::read(&paths.final_path).expect("read resumed staging file"),
            fixture
        );
        assert!(
            !paths.part_path.exists(),
            "the resumed .part is renamed on success"
        );

        let requests = download_server.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0].header("range"),
            Some(format!("bytes={split}-").as_str())
        );
        assert_eq!(requests[0].header("if-range"), Some("\"etag-1\""));
        download_server.shutdown().await;
        api_server.shutdown().await;
    }

    #[tokio::test]
    async fn orchestrator_records_redacted_events() {
        let temp = tempfile::tempdir().expect("temp dir");
        let destination_root = temp.path().join("destination");
        let staging_root = temp.path().join("staging");
        let db_path = temp.path().join("exporter.sqlite3");
        let db = ExporterDb::open(&db_path).expect("exporter database");
        let destination = destination_config(&destination_root);
        let provider = destination_provider(&destination).expect("local provider builds");
        let ledger = Arc::new(Ledger::in_memory().expect("in-memory ledger"));

        let api_server = TestServer::start(vec![TestResponse::json(
            200,
            &json!({
                "page_count": 0,
                "page_size": 300,
                "total_records": 0,
                "meetings": []
            }),
        )])
        .await;
        let tokens = test_tokens(&api_server.base_url());
        let api = ZoomApi::new(tokens.clone(), Client::new(), test_retry());
        {
            let enumeration = EnumerationEngine::new(&api, &db);
            enumeration
                .run(
                    "account-1",
                    DateRange::new(date(2024, 1, 1), date(2024, 1, 31)).expect("valid range"),
                )
                .await
                .expect("empty enumeration succeeds");
        }

        let failed_server =
            TestServer::start(vec![TestResponse::new(500, b"temporary failure".to_vec())]).await;
        let failed_review = review(
            "meeting-fail",
            "file-fail",
            format!("{}/download?token=signed-secret", failed_server.base_url()),
            1024,
            start_time(),
        );
        let failed_downloader = Downloader::with_client(Client::new());
        let failed_report = {
            let engine = SyncEngine::new(
                &db,
                ledger.clone(),
                provider.clone(),
                destination.clone(),
                &api,
                &failed_downloader,
                &PlentyOfSpace,
                staging_root.clone(),
                Some(destination_root.clone()),
            );
            engine
                .sync_review("account-1", &failed_review)
                .await
                .expect("failed download is reported")
        };
        assert_eq!(failed_report.failed_files.len(), 1);

        let disk_review = review(
            "meeting-disk",
            "file-disk",
            "https://zoom.invalid/download?token=signed-secret".into(),
            1024,
            start_time(),
        );
        let disk_downloader = Downloader::with_client(Client::new());
        let disk_report = {
            let engine = SyncEngine::new(
                &db,
                ledger.clone(),
                provider.clone(),
                destination.clone(),
                &api,
                &disk_downloader,
                &TightDisk,
                staging_root.clone(),
                Some(destination_root.clone()),
            );
            engine
                .sync_review("account-1", &disk_review)
                .await
                .expect("disk pause is reported")
        };
        assert!(disk_report.paused.is_some());
        assert!(disk_report.failed_files.is_empty());

        let rate_server = TestServer::start(vec![
            TestResponse::new(429, b"rate limited".to_vec()).with_header("retry-after", "120")
        ])
        .await;
        let rate_review = review(
            "meeting-rate",
            "file-rate",
            format!("{}/download?token=signed-secret", rate_server.base_url()),
            1024,
            start_time(),
        );
        let rate_downloader = Downloader::with_client(Client::new());
        let rate_report = {
            let engine = SyncEngine::new(
                &db,
                ledger.clone(),
                provider.clone(),
                destination.clone(),
                &api,
                &rate_downloader,
                &PlentyOfSpace,
                staging_root.clone(),
                Some(destination_root.clone()),
            );
            engine
                .sync_review("account-1", &rate_review)
                .await
                .expect("rate-limit pause is reported")
        };
        assert!(rate_report.paused.is_some());
        assert!(rate_report.failed_files.is_empty());

        let reauth_server =
            TestServer::start(vec![TestResponse::new(401, b"unauthorized".to_vec())]).await;
        let token_server = TestServer::start(vec![TestResponse::json(
            400,
            &json!({ "error": "invalid_grant" }),
        )])
        .await;
        let reauth_tokens = test_tokens_with_endpoint(
            &reauth_server.base_url(),
            &format!("{}/oauth/token", token_server.base_url()),
        );
        let reauth_review = review(
            "meeting-reauth",
            "file-reauth",
            format!("{}/download?token=signed-secret", reauth_server.base_url()),
            1024,
            start_time(),
        );
        let reauth_downloader = Downloader::new(reauth_tokens).expect("reauth downloader builds");
        let reauth_report = {
            let engine = SyncEngine::new(
                &db,
                ledger.clone(),
                provider.clone(),
                destination.clone(),
                &api,
                &reauth_downloader,
                &PlentyOfSpace,
                staging_root.clone(),
                Some(destination_root.clone()),
            );
            engine
                .sync_review("account-1", &reauth_review)
                .await
                .expect("reauth pause is reported")
        };
        assert!(reauth_report.paused.is_some());
        assert!(reauth_report.failed_files.is_empty());

        let events = db.recent_events("account-1", 200).expect("read run events");
        let names: HashSet<&str> = events.iter().map(|event| event.event.as_str()).collect();
        for expected in [
            "enumeration_started",
            "enumeration_finished",
            "download_failed",
            "download_paused_disk",
            "download_paused_rate_limit",
            "reauth_required",
            "sync_paused",
            "core_queue_finished",
        ] {
            assert!(names.contains(expected), "missing event {expected}");
        }
        let paused_count = events
            .iter()
            .filter(|event| event.event == "sync_paused")
            .count();
        assert!(
            paused_count >= 3,
            "expected disk, rate-limit, and reauth pauses"
        );
        for event in &events {
            if let Some(detail) = event.detail.as_deref() {
                assert!(
                    !detail.contains("signed-secret"),
                    "leaked signed URL: {detail}"
                );
                assert!(
                    !detail.contains("access-1"),
                    "leaked access token: {detail}"
                );
                assert!(
                    !detail.contains("refresh-1"),
                    "leaked refresh token: {detail}"
                );
            }
        }
        let failed_detail = events
            .iter()
            .find(|event| event.event == "download_failed")
            .and_then(|event| event.detail.as_deref())
            .expect("download_failed detail");
        assert!(failed_detail.contains("HTTP 500"));

        for job in db.download_jobs("account-1").expect("read download jobs") {
            match job.meeting_uuid.as_str() {
                "meeting-disk" => assert_eq!(job.phase, DownloadPhase::InsufficientDisk),
                "meeting-rate" => assert_eq!(job.phase, DownloadPhase::RateLimited),
                "meeting-reauth" => assert_eq!(job.phase, DownloadPhase::ReauthRequired),
                _ => {}
            }
        }

        failed_server.shutdown().await;
        rate_server.shutdown().await;
        reauth_server.shutdown().await;
        token_server.shutdown().await;
        api_server.shutdown().await;
    }
}
