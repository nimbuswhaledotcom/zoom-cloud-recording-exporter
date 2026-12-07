use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OptionalExtension};

use crate::error::{ExporterError, Result};
use crate::identity::ZoomIdentity;
use crate::model::{DateRange, DownloadPhase, FileAvailability, MeetingSummary, RecordingFileInfo};
use crate::rate_limit::RateLimitSnapshot;

/// Current exporter database schema version. Migrations are additive.
pub const EXPORTER_DB_VERSION: i64 = 4;

/// Retention bound for redacted run events per account. Older events are
/// pruned as new ones arrive so the database cannot grow without limit.
const MAX_RUN_EVENTS_PER_ACCOUNT: i64 = 500;

/// A recording file the exporter marked as failed during enumeration, with the
/// redacted reason the UI can show and retry by Zoom file ID.
#[derive(Debug, Clone, PartialEq)]
pub struct FailedFileRecord {
    pub file: RecordingFileInfo,
    pub reason: Option<String>,
}

/// Exporter-owned download state for one Zoom recording file at one
/// destination. The core ledger remains authoritative for upload state.
#[derive(Debug, Clone, PartialEq)]
pub struct DownloadJobRecord {
    pub account_id: String,
    pub meeting_uuid: String,
    pub zoom_file_id: String,
    pub destination_id: String,
    pub phase: DownloadPhase,
    pub staging_path: Option<PathBuf>,
    pub expected_size: Option<u64>,
    pub bytes_downloaded: u64,
    pub sha256: Option<String>,
    pub asset_id: Option<String>,
    pub fingerprint: Option<String>,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub failure_reason: Option<String>,
    pub attempts: u32,
    pub next_retry_at: Option<DateTime<Utc>>,
    pub updated_at: DateTime<Utc>,
}

/// Fields accepted by [`ExporterDb::upsert_download_job`]. `None` values keep
/// the previous value for the columns that are only known after a completed
/// download.
#[derive(Debug, Clone)]
pub struct DownloadJobUpdate<'a> {
    pub account_id: &'a str,
    pub meeting_uuid: &'a str,
    pub zoom_file_id: &'a str,
    pub destination_id: &'a str,
    pub phase: DownloadPhase,
    pub staging_path: Option<&'a Path>,
    pub expected_size: Option<u64>,
    pub bytes_downloaded: Option<u64>,
    pub sha256: Option<&'a str>,
    pub asset_id: Option<&'a str>,
    pub fingerprint: Option<&'a str>,
    pub etag: Option<&'a str>,
    pub last_modified: Option<&'a str>,
    pub failure_reason: Option<&'a str>,
}

/// A bounded, redacted progress or error event for the UI/CLI history.
#[derive(Debug, Clone, PartialEq)]
pub struct RunEvent {
    pub id: i64,
    pub level: String,
    pub event: String,
    pub detail: Option<String>,
    pub created_at: DateTime<Utc>,
}

/// Exporter-owned state. The shared core ledger remains authoritative for upload
/// verification and manifest publication; this database owns Zoom-specific state.
pub struct ExporterDb {
    conn: Connection,
}

impl ExporterDb {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            crate::fs_security::create_private_dir(parent)?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            // Create the database owner-only, and tighten an existing file.
            std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(false)
                .mode(0o600)
                .open(path)?;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        }
        let conn = Connection::open(path)?;
        let db = Self { conn };
        db.configure()?;
        db.configure_file_backed()?;
        db.migrate()?;
        Ok(db)
    }

    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        let db = Self { conn };
        db.configure()?;
        db.migrate()?;
        Ok(db)
    }

    fn configure(&self) -> Result<()> {
        self.conn
            .execute_batch("PRAGMA foreign_keys = ON; PRAGMA busy_timeout = 5000;")?;
        Ok(())
    }

    /// File-backed exporter state uses WAL with normal synchronous durability.
    /// The shared core ledger remains the durable upload authority; the
    /// exporter database is a rebuildable cache of Zoom-specific progress.
    fn configure_file_backed(&self) -> Result<()> {
        self.conn
            .query_row("PRAGMA journal_mode = WAL", [], |row| {
                row.get::<_, String>(0)
            })?;
        self.conn.execute_batch("PRAGMA synchronous = NORMAL;")?;
        Ok(())
    }

    fn migrate(&self) -> Result<()> {
        let version: i64 = self
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if version > EXPORTER_DB_VERSION {
            return Err(ExporterError::Database(format!(
                "exporter database schema version {version} is newer than supported version {EXPORTER_DB_VERSION}"
            )));
        }
        if version < 1 {
            self.conn.execute_batch(
                "BEGIN;
                 CREATE TABLE IF NOT EXISTS accounts (
                     zoom_user_id TEXT PRIMARY KEY,
                     account_id TEXT NOT NULL,
                     display_name TEXT,
                     email TEXT,
                     keychain_reference TEXT NOT NULL,
                     connected_at TEXT NOT NULL,
                     updated_at TEXT NOT NULL
                 );
                 PRAGMA user_version = 1;
                 COMMIT;",
            )?;
        }
        if version < 2 {
            self.conn.execute_batch(
                "BEGIN;
                 CREATE TABLE IF NOT EXISTS sync_runs (
                     id INTEGER PRIMARY KEY AUTOINCREMENT,
                     account_id TEXT NOT NULL,
                     requested_start TEXT NOT NULL,
                     requested_end TEXT NOT NULL,
                     status TEXT NOT NULL,
                     empty INTEGER NOT NULL DEFAULT 0,
                     created_at TEXT NOT NULL,
                     updated_at TEXT NOT NULL
                 );
                 CREATE TABLE IF NOT EXISTS meetings (
                     account_id TEXT NOT NULL,
                     meeting_uuid TEXT NOT NULL,
                     numeric_id INTEGER,
                     topic TEXT,
                     start_time TEXT,
                     duration_minutes INTEGER,
                     total_size INTEGER,
                     recording_count INTEGER,
                     discovered_at TEXT NOT NULL,
                     PRIMARY KEY (account_id, meeting_uuid)
                 );
                 CREATE TABLE IF NOT EXISTS recording_files (
                     account_id TEXT NOT NULL,
                     meeting_uuid TEXT NOT NULL,
                     zoom_file_id TEXT NOT NULL,
                     file_type TEXT,
                     file_extension TEXT,
                     file_size INTEGER,
                     recording_start TEXT,
                     recording_end TEXT,
                     recording_type TEXT,
                     status TEXT,
                     download_url TEXT,
                     availability TEXT NOT NULL,
                     failure_reason TEXT,
                     discovered_at TEXT NOT NULL,
                     PRIMARY KEY (account_id, meeting_uuid, zoom_file_id)
                 );
                 CREATE TABLE IF NOT EXISTS sync_windows (
                     id INTEGER PRIMARY KEY AUTOINCREMENT,
                     account_id TEXT NOT NULL,
                     start_date TEXT NOT NULL,
                     end_date TEXT NOT NULL,
                     status TEXT NOT NULL,
                     completed_at TEXT,
                     UNIQUE(account_id, start_date, end_date)
                 );
                 CREATE TABLE IF NOT EXISTS rate_limits (
                     scope TEXT PRIMARY KEY,
                     category TEXT,
                     limit_type TEXT,
                     limit_value INTEGER,
                     remaining INTEGER,
                     reset_at TEXT,
                     retry_after TEXT,
                     observed_at TEXT NOT NULL
                 );
                 PRAGMA user_version = 2;
                 COMMIT;",
            )?;
        }
        if version < 3 {
            self.conn.execute_batch(
                "BEGIN;
                 CREATE TABLE IF NOT EXISTS download_jobs (
                     account_id TEXT NOT NULL,
                     meeting_uuid TEXT NOT NULL,
                     zoom_file_id TEXT NOT NULL,
                     destination_id TEXT NOT NULL DEFAULT '',
                     phase TEXT NOT NULL,
                     staging_path TEXT,
                     expected_size INTEGER,
                     bytes_downloaded INTEGER NOT NULL DEFAULT 0,
                     sha256 TEXT,
                     asset_id TEXT,
                     fingerprint TEXT,
                     etag TEXT,
                     last_modified TEXT,
                     failure_reason TEXT,
                     attempts INTEGER NOT NULL DEFAULT 0,
                     next_retry_at TEXT,
                     updated_at TEXT NOT NULL,
                     PRIMARY KEY (account_id, meeting_uuid, zoom_file_id, destination_id)
                 );
                 CREATE TABLE IF NOT EXISTS run_events (
                     id INTEGER PRIMARY KEY AUTOINCREMENT,
                     account_id TEXT NOT NULL,
                     level TEXT NOT NULL,
                     event TEXT NOT NULL,
                     detail TEXT,
                     created_at TEXT NOT NULL
                 );
                 PRAGMA user_version = 3;
                 COMMIT;",
            )?;
        }
        if version < 4 {
            // Signed Zoom download URLs are short-lived and are kept only in
            // memory. Clear any values persisted by earlier schema versions.
            self.conn.execute_batch(
                "BEGIN;
                 UPDATE recording_files SET download_url = NULL;
                 PRAGMA user_version = 4;
                 COMMIT;",
            )?;
        }
        Ok(())
    }

    pub fn upsert_identity(&self, identity: &ZoomIdentity, keychain_reference: &str) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        self.conn.execute(
            "INSERT INTO accounts (zoom_user_id, account_id, display_name, email, keychain_reference, connected_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)
             ON CONFLICT(zoom_user_id) DO UPDATE SET
                 account_id = excluded.account_id,
                 display_name = excluded.display_name,
                 email = excluded.email,
                 keychain_reference = excluded.keychain_reference,
                 updated_at = excluded.updated_at",
            params![
                &identity.zoom_user_id,
                &identity.account_id,
                &identity.display_name,
                &identity.email,
                keychain_reference,
                &now
            ],
        )?;
        Ok(())
    }

    pub fn load_identity(&self) -> Result<Option<ZoomIdentity>> {
        let identity = self
            .conn
            .query_row(
                "SELECT zoom_user_id, account_id, display_name, email FROM accounts ORDER BY updated_at DESC LIMIT 1",
                [],
                |row| {
                    Ok(ZoomIdentity {
                        zoom_user_id: row.get(0)?,
                        account_id: row.get(1)?,
                        display_name: row.get(2)?,
                        email: row.get(3)?,
                    })
                },
            )
            .optional()?;
        Ok(identity)
    }

    pub fn start_sync_run(&self, account_id: &str, requested: &DateRange) -> Result<i64> {
        let now = Utc::now().to_rfc3339();
        self.conn.execute(
            "INSERT INTO sync_runs (account_id, requested_start, requested_end, status, created_at, updated_at)
             VALUES (?1, ?2, ?3, 'running', ?4, ?4)",
            params![
                account_id,
                requested.from_query(),
                requested.to_query(),
                &now
            ],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn finish_sync_run(&self, run_id: i64, status: &str, empty: bool) -> Result<()> {
        self.conn.execute(
            "UPDATE sync_runs SET status = ?2, empty = ?3, updated_at = ?4 WHERE id = ?1",
            params![run_id, status, empty, Utc::now().to_rfc3339()],
        )?;
        Ok(())
    }

    pub fn sync_run_status(&self, run_id: i64) -> Result<Option<(String, bool)>> {
        let status = self
            .conn
            .query_row(
                "SELECT status, empty FROM sync_runs WHERE id = ?1",
                params![run_id],
                |row| Ok((row.get(0)?, row.get::<_, i64>(1)? != 0)),
            )
            .optional()?;
        Ok(status)
    }

    pub fn upsert_meeting(&self, account_id: &str, meeting: &MeetingSummary) -> Result<()> {
        self.conn.execute(
            "INSERT INTO meetings (
                 account_id, meeting_uuid, numeric_id, topic, start_time,
                 duration_minutes, total_size, recording_count, discovered_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(account_id, meeting_uuid) DO UPDATE SET
                 numeric_id = excluded.numeric_id,
                 topic = excluded.topic,
                 start_time = excluded.start_time,
                 duration_minutes = excluded.duration_minutes,
                 total_size = excluded.total_size,
                 recording_count = excluded.recording_count,
                 discovered_at = excluded.discovered_at",
            params![
                account_id,
                &meeting.meeting_uuid,
                meeting.numeric_id,
                &meeting.topic,
                datetime_string(meeting.start_time),
                meeting.duration_minutes,
                meeting.total_size,
                meeting.recording_count,
                Utc::now().to_rfc3339(),
            ],
        )?;
        Ok(())
    }

    /// Loads the exporter's non-secret meeting metadata, including the
    /// effective start time used for deterministic manifest paths.
    pub fn load_meeting(
        &self,
        account_id: &str,
        meeting_uuid: &str,
    ) -> Result<Option<MeetingSummary>> {
        let meeting = self
            .conn
            .query_row(
                "SELECT meeting_uuid, numeric_id, topic, start_time, duration_minutes,
                        total_size, recording_count
                 FROM meetings
                 WHERE account_id = ?1 AND meeting_uuid = ?2",
                params![account_id, meeting_uuid],
                |row| {
                    let start_time: Option<String> = row.get(3)?;
                    Ok(MeetingSummary {
                        meeting_uuid: row.get(0)?,
                        numeric_id: row.get(1)?,
                        topic: row.get(2)?,
                        start_time: parse_stored_datetime(start_time),
                        duration_minutes: row.get(4)?,
                        total_size: row.get(5)?,
                        recording_count: row.get(6)?,
                    })
                },
            )
            .optional()?;
        Ok(meeting)
    }

    pub fn upsert_recording_file(
        &self,
        account_id: &str,
        file: &RecordingFileInfo,
        availability: FileAvailability,
        reason: Option<&str>,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO recording_files (
                 account_id, meeting_uuid, zoom_file_id, file_type, file_extension,
                 file_size, recording_start, recording_end, recording_type, status,
                 download_url, availability, failure_reason, discovered_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
             ON CONFLICT(account_id, meeting_uuid, zoom_file_id) DO UPDATE SET
                 file_type = excluded.file_type,
                 file_extension = excluded.file_extension,
                 file_size = excluded.file_size,
                 recording_start = excluded.recording_start,
                 recording_end = excluded.recording_end,
                 recording_type = excluded.recording_type,
                 status = excluded.status,
                 download_url = excluded.download_url,
                 availability = excluded.availability,
                 failure_reason = excluded.failure_reason,
                 discovered_at = excluded.discovered_at",
            params![
                account_id,
                &file.meeting_uuid,
                &file.zoom_file_id,
                &file.file_type,
                &file.file_extension,
                file.file_size,
                datetime_string(file.recording_start),
                datetime_string(file.recording_end),
                &file.recording_type,
                &file.status,
                // Signed download URLs are short-lived and must not be stored
                // in plaintext SQLite; enumeration keeps them in memory only.
                None::<String>,
                availability.as_str(),
                reason,
                Utc::now().to_rfc3339(),
            ],
        )?;
        Ok(())
    }

    pub fn record_sync_window(
        &self,
        account_id: &str,
        window: &DateRange,
        status: &str,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO sync_windows (account_id, start_date, end_date, status, completed_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(account_id, start_date, end_date) DO UPDATE SET
                 status = excluded.status,
                 completed_at = excluded.completed_at",
            params![
                account_id,
                window.from_query(),
                window.to_query(),
                status,
                Utc::now().to_rfc3339(),
            ],
        )?;
        Ok(())
    }

    pub fn sync_window_count(&self, account_id: &str) -> Result<i64> {
        let count = self.conn.query_row(
            "SELECT COUNT(*) FROM sync_windows WHERE account_id = ?1",
            params![account_id],
            |row| row.get(0),
        )?;
        Ok(count)
    }

    pub fn save_rate_limit(&self, scope: &str, snapshot: &RateLimitSnapshot) -> Result<()> {
        let observed = snapshot.observed_at.unwrap_or_else(Utc::now).to_rfc3339();
        self.conn.execute(
            "INSERT INTO rate_limits (
                 scope, category, limit_type, limit_value, remaining,
                 reset_at, retry_after, observed_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(scope) DO UPDATE SET
                 category = excluded.category,
                 limit_type = excluded.limit_type,
                 limit_value = excluded.limit_value,
                 remaining = excluded.remaining,
                 reset_at = excluded.reset_at,
                 retry_after = excluded.retry_after,
                 observed_at = excluded.observed_at",
            params![
                scope,
                &snapshot.category,
                &snapshot.limit_type,
                snapshot.limit,
                snapshot.remaining,
                datetime_string(snapshot.reset_at),
                datetime_string(snapshot.retry_after),
                observed,
            ],
        )?;
        Ok(())
    }

    pub fn load_rate_limit(&self, scope: &str) -> Result<Option<RateLimitSnapshot>> {
        let snapshot = self
            .conn
            .query_row(
                "SELECT category, limit_type, limit_value, remaining, reset_at, retry_after, observed_at
                 FROM rate_limits WHERE scope = ?1",
                params![scope],
                |row| {
                    let reset: Option<String> = row.get(4)?;
                    let retry: Option<String> = row.get(5)?;
                    let observed: Option<String> = row.get(6)?;
                    Ok(RateLimitSnapshot {
                        category: row.get(0)?,
                        limit_type: row.get(1)?,
                        limit: row.get(2)?,
                        remaining: row.get(3)?,
                        reset_at: parse_stored_datetime(reset),
                        retry_after: parse_stored_datetime(retry),
                        observed_at: parse_stored_datetime(observed),
                    })
                },
            )
            .optional()?;
        Ok(snapshot)
    }

    /// Inserts or updates exporter-owned download state. Columns that are only
    /// known after a completed download keep their previous value when the
    /// corresponding update field is `None`.
    pub fn upsert_download_job(&self, update: &DownloadJobUpdate<'_>) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        self.conn.execute(
            "INSERT INTO download_jobs (
                 account_id, meeting_uuid, zoom_file_id, destination_id, phase,
                 staging_path, expected_size, bytes_downloaded, sha256, asset_id,
                 fingerprint, etag, last_modified, failure_reason, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
             ON CONFLICT(account_id, meeting_uuid, zoom_file_id, destination_id) DO UPDATE SET
                 phase = excluded.phase,
                 staging_path = COALESCE(excluded.staging_path, download_jobs.staging_path),
                 expected_size = COALESCE(excluded.expected_size, download_jobs.expected_size),
                 bytes_downloaded = COALESCE(excluded.bytes_downloaded, download_jobs.bytes_downloaded),
                 sha256 = CASE WHEN excluded.phase IN ('downloaded', 'core_queued', 'manifested')
                               THEN COALESCE(excluded.sha256, download_jobs.sha256)
                               ELSE excluded.sha256 END,
                 asset_id = CASE WHEN excluded.phase IN ('downloaded', 'core_queued', 'manifested')
                                 THEN COALESCE(excluded.asset_id, download_jobs.asset_id)
                                 ELSE excluded.asset_id END,
                 fingerprint = CASE WHEN excluded.phase IN ('downloaded', 'core_queued', 'manifested')
                                    THEN COALESCE(excluded.fingerprint, download_jobs.fingerprint)
                                    ELSE excluded.fingerprint END,
                 etag = CASE WHEN excluded.phase IN ('downloaded', 'core_queued', 'manifested')
                             THEN COALESCE(excluded.etag, download_jobs.etag)
                             ELSE excluded.etag END,
                 last_modified = CASE WHEN excluded.phase IN ('downloaded', 'core_queued', 'manifested')
                                      THEN COALESCE(excluded.last_modified, download_jobs.last_modified)
                                      ELSE excluded.last_modified END,
                 failure_reason = excluded.failure_reason,
                 updated_at = excluded.updated_at",
            params![
                update.account_id,
                update.meeting_uuid,
                update.zoom_file_id,
                update.destination_id,
                update.phase.as_str(),
                update.staging_path.map(|path| path.to_string_lossy().into_owned()),
                update.expected_size.map(|value| value as i64),
                update.bytes_downloaded.map(|value| value as i64),
                update.sha256,
                update.asset_id,
                update.fingerprint,
                update.etag,
                update.last_modified,
                update.failure_reason,
                now,
            ],
        )?;
        Ok(())
    }

    /// Marks a download as failed and increments its attempt counter. This is
    /// distinct from a disk-space pause, which is never a failure.
    pub fn mark_download_failed(
        &self,
        account_id: &str,
        meeting_uuid: &str,
        zoom_file_id: &str,
        destination_id: &str,
        reason: &str,
        retry_at: Option<DateTime<Utc>>,
    ) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let retry = retry_at.map(|value| value.to_rfc3339());
        self.conn.execute(
            "INSERT INTO download_jobs (
                 account_id, meeting_uuid, zoom_file_id, destination_id, phase,
                 bytes_downloaded, failure_reason, attempts, next_retry_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, 'failed', 0, ?5, 1, ?6, ?7)
             ON CONFLICT(account_id, meeting_uuid, zoom_file_id, destination_id) DO UPDATE SET
                 phase = 'failed',
                 attempts = download_jobs.attempts + 1,
                 failure_reason = excluded.failure_reason,
                 next_retry_at = excluded.next_retry_at,
                 updated_at = excluded.updated_at",
            params![
                account_id,
                meeting_uuid,
                zoom_file_id,
                destination_id,
                reason,
                retry,
                now
            ],
        )?;
        Ok(())
    }

    /// Updates an existing download job's phase, redacted reason, and retry
    /// time without incrementing the download attempt counter. Used for pauses
    /// (rate limit, reauthentication) and for exporter-side phase transitions.
    #[allow(clippy::too_many_arguments)]
    pub fn set_download_phase(
        &self,
        account_id: &str,
        meeting_uuid: &str,
        zoom_file_id: &str,
        destination_id: &str,
        phase: DownloadPhase,
        reason: Option<&str>,
        retry_at: Option<DateTime<Utc>>,
    ) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        self.conn.execute(
            "INSERT INTO download_jobs (
                 account_id, meeting_uuid, zoom_file_id, destination_id, phase,
                 failure_reason, next_retry_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(account_id, meeting_uuid, zoom_file_id, destination_id) DO UPDATE SET
                 phase = excluded.phase,
                 failure_reason = excluded.failure_reason,
                 next_retry_at = excluded.next_retry_at,
                 updated_at = excluded.updated_at",
            params![
                account_id,
                meeting_uuid,
                zoom_file_id,
                destination_id,
                phase.as_str(),
                reason,
                retry_at.map(|value| value.to_rfc3339()),
                now,
            ],
        )?;
        Ok(())
    }

    pub fn load_download_job(
        &self,
        account_id: &str,
        meeting_uuid: &str,
        zoom_file_id: &str,
        destination_id: &str,
    ) -> Result<Option<DownloadJobRecord>> {
        let record = self
            .conn
            .query_row(
                "SELECT account_id, meeting_uuid, zoom_file_id, destination_id, phase,
                        staging_path, expected_size, bytes_downloaded, sha256, asset_id,
                        fingerprint, etag, last_modified, failure_reason, attempts,
                        next_retry_at, updated_at
                 FROM download_jobs
                 WHERE account_id = ?1 AND meeting_uuid = ?2 AND zoom_file_id = ?3
                   AND destination_id = ?4",
                params![account_id, meeting_uuid, zoom_file_id, destination_id],
                download_job_row,
            )
            .optional()?;
        Ok(record)
    }

    /// All download records for an account, used to rebuild the exporter cache
    /// and to show per-item status in the UI.
    pub fn download_jobs(&self, account_id: &str) -> Result<Vec<DownloadJobRecord>> {
        let mut statement = self.conn.prepare(
            "SELECT account_id, meeting_uuid, zoom_file_id, destination_id, phase,
                    staging_path, expected_size, bytes_downloaded, sha256, asset_id,
                    fingerprint, etag, last_modified, failure_reason, attempts,
                    next_retry_at, updated_at
             FROM download_jobs
             WHERE account_id = ?1
             ORDER BY meeting_uuid, zoom_file_id, destination_id",
        )?;
        let rows = statement.query_map(params![account_id], download_job_row)?;
        let mut records = Vec::new();
        for row in rows {
            records.push(row?);
        }
        Ok(records)
    }

    /// `.part` paths that are actively downloading. Startup cleanup keeps
    /// these and removes every other `.part` file under the staging root.
    pub fn active_part_paths(&self, account_id: &str) -> Result<Vec<PathBuf>> {
        let mut statement = self.conn.prepare(
            "SELECT staging_path FROM download_jobs
             WHERE account_id = ?1
               AND phase NOT IN ('skipped', 'manifested')
               AND staging_path IS NOT NULL",
        )?;
        let rows = statement.query_map(params![account_id], |row| {
            row.get::<_, String>(0).map(PathBuf::from)
        })?;
        let mut paths = Vec::new();
        for row in rows {
            let path = row?;
            if path.extension().and_then(|value| value.to_str()) == Some("part") {
                paths.push(path);
            }
        }
        Ok(paths)
    }

    /// Records one redacted run event. Callers must not pass tokens or raw
    /// signed download URLs.
    pub fn record_event(
        &self,
        account_id: &str,
        level: &str,
        event: &str,
        detail: Option<&str>,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO run_events (account_id, level, event, detail, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![account_id, level, event, detail, Utc::now().to_rfc3339()],
        )?;
        self.conn.execute(
            "DELETE FROM run_events
             WHERE account_id = ?1
               AND id NOT IN (
                   SELECT id FROM run_events
                   WHERE account_id = ?1
                   ORDER BY id DESC
                   LIMIT ?2
               )",
            params![account_id, MAX_RUN_EVENTS_PER_ACCOUNT],
        )?;
        Ok(())
    }

    pub fn recent_events(&self, account_id: &str, limit: usize) -> Result<Vec<RunEvent>> {
        let mut statement = self.conn.prepare(
            "SELECT id, level, event, detail, created_at
             FROM run_events
             WHERE account_id = ?1
             ORDER BY id DESC
             LIMIT ?2",
        )?;
        let rows = statement.query_map(params![account_id, limit as i64], |row| {
            let created_at: String = row.get(4)?;
            Ok(RunEvent {
                id: row.get(0)?,
                level: row.get(1)?,
                event: row.get(2)?,
                detail: row.get(3)?,
                created_at: parse_stored_datetime(Some(created_at)).unwrap_or_else(Utc::now),
            })
        })?;
        let mut events = Vec::new();
        for row in rows {
            events.push(row?);
        }
        Ok(events)
    }

    pub fn failed_files(&self, account_id: &str) -> Result<Vec<FailedFileRecord>> {
        let mut statement = self.conn.prepare(
            "SELECT meeting_uuid, zoom_file_id, file_type, file_extension, file_size,
                    recording_start, recording_end, recording_type, status, download_url,
                    failure_reason
             FROM recording_files
             WHERE account_id = ?1 AND availability = 'failed'
             ORDER BY meeting_uuid, zoom_file_id",
        )?;
        let rows = statement.query_map(params![account_id], |row| {
            let recording_start: Option<String> = row.get(5)?;
            let recording_end: Option<String> = row.get(6)?;
            Ok(FailedFileRecord {
                file: RecordingFileInfo {
                    meeting_uuid: row.get(0)?,
                    zoom_file_id: row.get(1)?,
                    file_type: row.get(2)?,
                    file_extension: row.get(3)?,
                    file_size: row.get(4)?,
                    recording_start: parse_stored_datetime(recording_start),
                    recording_end: parse_stored_datetime(recording_end),
                    recording_type: row.get(7)?,
                    status: row.get(8)?,
                    download_url: row.get(9)?,
                },
                reason: row.get(10)?,
            })
        })?;
        let mut files = Vec::new();
        for row in rows {
            files.push(row?);
        }
        Ok(files)
    }
}

fn datetime_string(value: Option<DateTime<Utc>>) -> Option<String> {
    value.map(|value| value.to_rfc3339())
}

fn download_job_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<DownloadJobRecord> {
    let phase: String = row.get(4)?;
    let staging_path: Option<String> = row.get(5)?;
    let expected_size: Option<i64> = row.get(6)?;
    let bytes_downloaded: i64 = row.get(7)?;
    let attempts: i64 = row.get(14)?;
    let next_retry_at: Option<String> = row.get(15)?;
    let updated_at: String = row.get(16)?;
    Ok(DownloadJobRecord {
        account_id: row.get(0)?,
        meeting_uuid: row.get(1)?,
        zoom_file_id: row.get(2)?,
        destination_id: row.get(3)?,
        phase: DownloadPhase::parse(&phase).unwrap_or(DownloadPhase::Discovered),
        staging_path: staging_path.map(PathBuf::from),
        expected_size: expected_size.map(|value| value.max(0) as u64),
        bytes_downloaded: bytes_downloaded.max(0) as u64,
        sha256: row.get(8)?,
        asset_id: row.get(9)?,
        fingerprint: row.get(10)?,
        etag: row.get(11)?,
        last_modified: row.get(12)?,
        failure_reason: row.get(13)?,
        attempts: attempts.max(0) as u32,
        next_retry_at: parse_stored_datetime(next_retry_at),
        updated_at: parse_stored_datetime(Some(updated_at)).unwrap_or_else(Utc::now),
    })
}

fn parse_stored_datetime(value: Option<String>) -> Option<DateTime<Utc>> {
    value.and_then(|value| {
        DateTime::parse_from_rfc3339(&value)
            .ok()
            .map(|value| value.with_timezone(&Utc))
    })
}

/// Default exporter data directory. Tokens are not stored here; they live in the
/// OS keychain.
pub fn default_data_dir() -> PathBuf {
    dirs::data_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("ZoomCloudRecordingExporter")
}

pub fn default_exporter_db_path() -> PathBuf {
    default_data_dir().join("exporter.sqlite3")
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    fn identity() -> ZoomIdentity {
        ZoomIdentity {
            zoom_user_id: "zoom-user-1".into(),
            account_id: "account-1".into(),
            display_name: Some("Ada Lovelace".into()),
            email: Some("ada@example.com".into()),
        }
    }

    #[test]
    fn migrates_and_round_trips_identity() {
        let db = ExporterDb::open_in_memory().unwrap();
        db.upsert_identity(&identity(), "zoom-cloud-exporter/zoom-oauth")
            .unwrap();
        assert_eq!(db.load_identity().unwrap(), Some(identity()));
    }

    #[test]
    fn updates_an_existing_account() {
        let db = ExporterDb::open_in_memory().unwrap();
        db.upsert_identity(&identity(), "zoom-cloud-exporter/zoom-oauth")
            .unwrap();
        let mut updated = identity();
        updated.display_name = Some("Ada L.".into());
        db.upsert_identity(&updated, "zoom-cloud-exporter/zoom-oauth")
            .unwrap();
        assert_eq!(db.load_identity().unwrap(), Some(updated));
    }

    #[test]
    fn rejects_a_newer_schema_version() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(&format!(
            "PRAGMA user_version = {};",
            EXPORTER_DB_VERSION + 1
        ))
        .unwrap();
        let db = ExporterDb { conn };
        db.configure().unwrap();
        assert!(matches!(db.migrate(), Err(ExporterError::Database(_))));
    }

    fn meeting() -> MeetingSummary {
        MeetingSummary {
            meeting_uuid: "meeting-uuid-1".into(),
            numeric_id: Some(123456789),
            topic: Some("Synthetic meeting".into()),
            start_time: Some(Utc::now()),
            duration_minutes: Some(30),
            total_size: Some(1024),
            recording_count: Some(1),
        }
    }

    fn file() -> RecordingFileInfo {
        RecordingFileInfo {
            zoom_file_id: "file-1".into(),
            meeting_uuid: "meeting-uuid-1".into(),
            file_type: Some("MP4".into()),
            file_extension: Some("MP4".into()),
            file_size: Some(1024),
            recording_start: Some(Utc::now()),
            recording_end: Some(Utc::now()),
            recording_type: Some("shared_screen".into()),
            status: Some("completed".into()),
            download_url: Some("https://zoom.example/file?token=redacted".into()),
        }
    }

    #[test]
    fn migrates_v1_database_to_current() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA user_version = 1;").unwrap();
        let db = ExporterDb { conn };
        db.configure().unwrap();
        db.migrate().unwrap();
        let version: i64 = db
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, EXPORTER_DB_VERSION);
        db.upsert_meeting("account-1", &meeting()).unwrap();
    }

    #[test]
    fn persists_meeting_and_failed_file() {
        let db = ExporterDb::open_in_memory().unwrap();
        db.upsert_meeting("account-1", &meeting()).unwrap();
        db.upsert_recording_file(
            "account-1",
            &file(),
            FileAvailability::Failed,
            Some("meeting detail returned HTTP 404"),
        )
        .unwrap();
        let failed = db.failed_files("account-1").unwrap();
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].file.zoom_file_id, "file-1");
        assert_eq!(failed[0].file.meeting_uuid, "meeting-uuid-1");
        assert_eq!(
            failed[0].reason.as_deref(),
            Some("meeting detail returned HTTP 404")
        );
    }

    #[test]
    fn file_backed_database_uses_wal_and_owner_only_permissions() {
        let temp = tempfile::tempdir().expect("temp dir");
        let path = temp.path().join("exporter.sqlite3");
        let db = ExporterDb::open(&path).expect("exporter database");
        let journal_mode: String = db
            .conn
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .expect("journal mode");
        assert_eq!(journal_mode.to_ascii_lowercase(), "wal");
        let synchronous: i64 = db
            .conn
            .query_row("PRAGMA synchronous", [], |row| row.get(0))
            .expect("synchronous mode");
        assert_eq!(synchronous, 1, "synchronous should be NORMAL");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path)
                .expect("database metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn file_backed_database_never_stores_signed_download_urls() {
        let temp = tempfile::tempdir().expect("temp dir");
        let path = temp.path().join("exporter.sqlite3");
        let db = ExporterDb::open(&path).expect("exporter database");
        db.upsert_meeting("account-1", &meeting()).unwrap();
        db.upsert_recording_file(
            "account-1",
            &file(),
            FileAvailability::Failed,
            Some("interrupted"),
        )
        .unwrap();
        drop(db);

        // Read the main database and any journal/WAL sidecars so the check is
        // independent of the configured journal mode.
        let mut bytes = Vec::new();
        for entry in std::fs::read_dir(temp.path()).expect("database directory") {
            let entry = entry.expect("directory entry");
            bytes.extend(std::fs::read(entry.path()).expect("database file bytes"));
        }
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            !text.contains("https://zoom.example/file?token=redacted"),
            "the signed download URL leaked into the SQLite file"
        );
        assert!(
            !text.contains("token=redacted"),
            "a signed URL token leaked into the SQLite file"
        );

        // The row is still readable; only the ephemeral URL is absent.
        let db = ExporterDb::open(&path).expect("reopen exporter database");
        let failed = db.failed_files("account-1").unwrap();
        assert_eq!(failed.len(), 1);
        assert!(failed[0].file.download_url.is_none());

        // An additive migration clears values persisted by older versions.
        db.conn
            .execute(
                "UPDATE recording_files SET download_url = ?1",
                params!["https://zoom.example/old?token=stale"],
            )
            .unwrap();
        db.conn.execute_batch("PRAGMA user_version = 3;").unwrap();
        drop(db);
        let db = ExporterDb::open(&path).expect("migrate older database");
        let stored: Option<String> = db
            .conn
            .query_row(
                "SELECT download_url FROM recording_files LIMIT 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(stored.is_none());
    }

    #[test]
    fn round_trips_rate_limit_state() {
        let db = ExporterDb::open_in_memory().unwrap();
        let reset_at = Utc::now() + chrono::Duration::hours(1);
        let snapshot = RateLimitSnapshot {
            category: Some("heavy".into()),
            limit_type: Some("Daily".into()),
            limit: Some(100),
            remaining: Some(0),
            reset_at: Some(reset_at),
            retry_after: None,
            observed_at: Some(Utc::now()),
        };
        db.save_rate_limit("users_me_recordings", &snapshot)
            .unwrap();
        let loaded = db
            .load_rate_limit("users_me_recordings")
            .unwrap()
            .expect("rate limit is stored");
        assert_eq!(loaded.category.as_deref(), Some("heavy"));
        assert_eq!(loaded.limit_type.as_deref(), Some("Daily"));
        assert_eq!(loaded.limit, Some(100));
        assert_eq!(loaded.remaining, Some(0));
        assert_eq!(loaded.reset_at.unwrap().timestamp(), reset_at.timestamp());
        assert!(loaded.is_daily());
    }

    #[test]
    fn download_jobs_round_trip_and_preserve_completed_fields() {
        let db = ExporterDb::open_in_memory().unwrap();
        let staging = Path::new("/tmp/staging/meeting-1/file-1.mp4.part");
        db.upsert_download_job(&DownloadJobUpdate {
            account_id: "account-1",
            meeting_uuid: "meeting-1",
            zoom_file_id: "file-1",
            destination_id: "dest-1",
            phase: DownloadPhase::Downloading,
            staging_path: Some(staging),
            expected_size: Some(4096),
            bytes_downloaded: Some(1024),
            sha256: None,
            asset_id: None,
            fingerprint: None,
            etag: Some("\"etag-1\""),
            last_modified: None,
            failure_reason: None,
        })
        .unwrap();
        let job = db
            .load_download_job("account-1", "meeting-1", "file-1", "dest-1")
            .unwrap()
            .unwrap();
        assert_eq!(job.phase, DownloadPhase::Downloading);
        assert_eq!(job.staging_path.as_deref(), Some(staging));
        assert_eq!(job.expected_size, Some(4096));
        assert_eq!(job.bytes_downloaded, 1024);
        assert_eq!(job.etag.as_deref(), Some("\"etag-1\""));

        db.upsert_download_job(&DownloadJobUpdate {
            account_id: "account-1",
            meeting_uuid: "meeting-1",
            zoom_file_id: "file-1",
            destination_id: "dest-1",
            phase: DownloadPhase::Downloaded,
            staging_path: None,
            expected_size: None,
            bytes_downloaded: Some(4096),
            sha256: Some("abc123"),
            asset_id: Some("asset-1"),
            fingerprint: Some("fingerprint-1"),
            etag: None,
            last_modified: Some("Wed, 10 Jan 2024 10:00:00 GMT"),
            failure_reason: None,
        })
        .unwrap();
        let job = db
            .load_download_job("account-1", "meeting-1", "file-1", "dest-1")
            .unwrap()
            .unwrap();
        assert_eq!(job.phase, DownloadPhase::Downloaded);
        assert_eq!(job.staging_path.as_deref(), Some(staging));
        assert_eq!(job.expected_size, Some(4096));
        assert_eq!(job.bytes_downloaded, 4096);
        assert_eq!(job.sha256.as_deref(), Some("abc123"));
        assert_eq!(job.asset_id.as_deref(), Some("asset-1"));
        assert_eq!(job.fingerprint.as_deref(), Some("fingerprint-1"));
        assert_eq!(job.etag.as_deref(), Some("\"etag-1\""));
        assert_eq!(
            job.last_modified.as_deref(),
            Some("Wed, 10 Jan 2024 10:00:00 GMT")
        );

        let jobs = db.download_jobs("account-1").unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].zoom_file_id, "file-1");
    }

    #[test]
    fn fresh_download_clears_stale_completion_fields() {
        let db = ExporterDb::open_in_memory().unwrap();
        db.upsert_download_job(&DownloadJobUpdate {
            account_id: "account-1",
            meeting_uuid: "meeting-1",
            zoom_file_id: "file-1",
            destination_id: "dest-1",
            phase: DownloadPhase::Downloaded,
            staging_path: Some(Path::new("/tmp/staging/meeting-1/file-1.mp4")),
            expected_size: Some(4096),
            bytes_downloaded: Some(4096),
            sha256: Some("old-sha"),
            asset_id: Some("old-asset"),
            fingerprint: Some("old-fingerprint"),
            etag: Some("\"old-etag\""),
            last_modified: Some("Wed, 10 Jan 2024 10:00:00 GMT"),
            failure_reason: None,
        })
        .unwrap();
        db.upsert_download_job(&DownloadJobUpdate {
            account_id: "account-1",
            meeting_uuid: "meeting-1",
            zoom_file_id: "file-1",
            destination_id: "dest-1",
            phase: DownloadPhase::Downloading,
            staging_path: Some(Path::new("/tmp/staging/meeting-1/file-1.mp4.part")),
            expected_size: Some(4096),
            bytes_downloaded: Some(0),
            sha256: None,
            asset_id: None,
            fingerprint: None,
            etag: None,
            last_modified: None,
            failure_reason: None,
        })
        .unwrap();
        let job = db
            .load_download_job("account-1", "meeting-1", "file-1", "dest-1")
            .unwrap()
            .unwrap();
        assert_eq!(job.phase, DownloadPhase::Downloading);
        assert_eq!(job.bytes_downloaded, 0);
        assert_eq!(job.sha256, None);
        assert_eq!(job.asset_id, None);
        assert_eq!(job.fingerprint, None);
        assert_eq!(job.etag, None);
        assert_eq!(job.last_modified, None);
    }

    #[test]
    fn failed_download_increments_attempts_and_retains_part() {
        let db = ExporterDb::open_in_memory().unwrap();
        let staging = Path::new("/tmp/staging/meeting-1/file-1.mp4.part");
        db.upsert_download_job(&DownloadJobUpdate {
            account_id: "account-1",
            meeting_uuid: "meeting-1",
            zoom_file_id: "file-1",
            destination_id: "dest-1",
            phase: DownloadPhase::Downloading,
            staging_path: Some(staging),
            expected_size: Some(4096),
            bytes_downloaded: Some(1024),
            sha256: None,
            asset_id: None,
            fingerprint: None,
            etag: None,
            last_modified: None,
            failure_reason: None,
        })
        .unwrap();
        let retry_at = Utc::now() + chrono::Duration::minutes(5);
        db.mark_download_failed(
            "account-1",
            "meeting-1",
            "file-1",
            "dest-1",
            "download returned HTTP 500",
            Some(retry_at),
        )
        .unwrap();
        let job = db
            .load_download_job("account-1", "meeting-1", "file-1", "dest-1")
            .unwrap()
            .unwrap();
        assert_eq!(job.phase, DownloadPhase::Failed);
        assert_eq!(job.attempts, 1);
        assert_eq!(
            job.failure_reason.as_deref(),
            Some("download returned HTTP 500")
        );
        assert_eq!(job.staging_path.as_deref(), Some(staging));
        assert!(job.next_retry_at.is_some());
        assert_eq!(
            db.active_part_paths("account-1").unwrap(),
            vec![staging.to_path_buf()]
        );

        db.mark_download_failed(
            "account-1",
            "meeting-1",
            "file-1",
            "dest-1",
            "download returned HTTP 503",
            None,
        )
        .unwrap();
        let job = db
            .load_download_job("account-1", "meeting-1", "file-1", "dest-1")
            .unwrap()
            .unwrap();
        assert_eq!(job.attempts, 2);
        assert_eq!(job.next_retry_at, None);
    }

    #[test]
    fn run_events_are_bounded_and_newest_first() {
        let db = ExporterDb::open_in_memory().unwrap();
        db.record_event("account-1", "info", "enumeration_started", None)
            .unwrap();
        db.record_event(
            "account-1",
            "warn",
            "download_paused",
            Some("insufficient disk space: need 100 bytes, have 50"),
        )
        .unwrap();
        db.record_event("account-1", "info", "download_completed", None)
            .unwrap();
        let events = db.recent_events("account-1", 2).unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].event, "download_completed");
        assert_eq!(events[1].event, "download_paused");
        assert_eq!(
            events[1].detail.as_deref(),
            Some("insufficient disk space: need 100 bytes, have 50")
        );
    }

    #[test]
    fn run_events_are_pruned_to_a_bounded_history() {
        let db = ExporterDb::open_in_memory().unwrap();
        for index in 0..505 {
            db.record_event("account-1", "info", &format!("event-{index}"), None)
                .unwrap();
        }
        let events = db.recent_events("account-1", 1000).unwrap();
        assert_eq!(events.len(), MAX_RUN_EVENTS_PER_ACCOUNT as usize);
        assert_eq!(events.first().unwrap().event, "event-504");
        assert_eq!(events.last().unwrap().event, "event-5");
        db.record_event("account-2", "info", "only-event", None)
            .unwrap();
        let other = db.recent_events("account-2", 10).unwrap();
        assert_eq!(other.len(), 1);
        assert_eq!(other[0].event, "only-event");
    }

    #[test]
    fn records_sync_run_and_windows() {
        let db = ExporterDb::open_in_memory().unwrap();
        let range = DateRange::new(
            NaiveDate::from_ymd_opt(2024, 1, 1).unwrap(),
            NaiveDate::from_ymd_opt(2024, 1, 31).unwrap(),
        )
        .unwrap();
        let run_id = db.start_sync_run("account-1", &range).unwrap();
        assert_eq!(
            db.sync_run_status(run_id).unwrap(),
            Some(("running".into(), false))
        );
        db.record_sync_window("account-1", &range, "completed")
            .unwrap();
        db.finish_sync_run(run_id, "completed", false).unwrap();
        assert_eq!(
            db.sync_run_status(run_id).unwrap(),
            Some(("completed".into(), false))
        );
        assert_eq!(db.sync_window_count("account-1").unwrap(), 1);
    }
}
