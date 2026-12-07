//! Headless CLI command dispatch. The binary only parses the config path and
//! calls this module; tests call the same dispatch with injected service seams.

use std::io::Read;
use std::sync::Arc;

use serde_json::Value;
use zoom_exporter_core::error::{ExporterError, Result};
use zoom_exporter_core::model::DateRange;

use crate::control::AtomicSyncControl;
use crate::service::{date_range_from_strings, ExporterService};

pub const EXIT_ERROR: u8 = 1;
pub const EXIT_USAGE: u8 = 2;
pub const EXIT_FAILED_JOBS: u8 = 3;
pub const EXIT_SIGINT: u8 = 130;
#[cfg(unix)]
pub const EXIT_SIGTERM: u8 = 143;

pub const USAGE: &str = "\
Zoom Cloud Recording Exporter agent

USAGE:
    zoom-cloud-exporter-agent [--config PATH] <command> [options]

COMMANDS:
    connect              Authorize Zoom through the loopback OAuth flow
    status               Print connection and job status
    enumerate --start YYYY-MM-DD --end YYYY-MM-DD
                         List recordings without downloading
    sync --start YYYY-MM-DD --end YYYY-MM-DD
                         Download, upload, and publish recordings
    test-destination [--id ID]
                         Probe the active or named destination
    logout               Remove the stored Zoom OAuth bundle
    cleanup              Remove orphaned parts and manifested staging
    config               Print the non-secret configuration view
    set-secret --reference SERVICE/ACCOUNT
                         Store one secret value read from stdin

OPTIONS:
    --config PATH        Use an explicit configuration file
    -h, --help           Print this help and exit
    -V, --version        Print the version and exit

SIGNALS:
    SIGINT / SIGTERM stop a sync gracefully; a second signal exits immediately.

EXIT STATUS:
    0   success (including a paused run)
    1   the run could not complete
    2   bad usage
    3   the run finished but some files or uploads failed
    130 interrupted by SIGINT
    143 interrupted by SIGTERM";

pub fn command_is_known(command: &str) -> bool {
    matches!(
        command,
        "connect"
            | "status"
            | "enumerate"
            | "sync"
            | "test-destination"
            | "logout"
            | "cleanup"
            | "config"
            | "set-secret"
    )
}

/// Maps a completed sync report to the documented exit status.
pub fn exit_code(command: &str, report: &Value) -> u8 {
    if command != "sync" {
        return 0;
    }
    if report
        .get("cancelled")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return EXIT_SIGINT;
    }
    let failed_files = report
        .get("failed_files")
        .and_then(Value::as_array)
        .map(|files| !files.is_empty())
        .unwrap_or(false);
    let core_failed = report
        .get("core_failed")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if failed_files || core_failed > 0 {
        EXIT_FAILED_JOBS
    } else {
        0
    }
}

/// Runs one CLI command against a service. The return value is the JSON object
/// the binary prints on success. Errors contain structural, redacted text only.
pub async fn run(args: &[String], service: &ExporterService) -> Result<Value> {
    run_with_control(args, service, Arc::new(AtomicSyncControl::new())).await
}

/// Same dispatch as [`run`] but with a caller-owned control so the binary can
/// cancel a sync from a signal handler.
pub async fn run_with_control(
    args: &[String],
    service: &ExporterService,
    control: Arc<AtomicSyncControl>,
) -> Result<Value> {
    let command = args
        .first()
        .map(String::as_str)
        .ok_or_else(|| ExporterError::Usage(USAGE.into()))?;
    if !command_is_known(command) {
        return Err(ExporterError::Usage(format!(
            "unknown command '{command}'; run --help for the command list"
        )));
    }
    let flags = &args[1..];

    // Startup cleanup is part of the documented app lifecycle. It keeps active
    // `.part` files and removes only orphaned parts and manifested staging.
    // `cleanup` reports its own run instead of doing this twice.
    if !matches!(command, "config" | "set-secret" | "cleanup") {
        let report = service.cleanup().await?;
        for error in &report.errors {
            eprintln!("startup cleanup warning: {error}");
        }
    }

    match command {
        "connect" => {
            let client_id = flag_value(flags, "--client-id").or_else(|| {
                std::env::var("ZOOM_CLIENT_ID")
                    .ok()
                    .map(|value| value.trim().to_owned())
                    .filter(|value| !value.is_empty())
            });
            let report = service.connect(client_id.as_deref()).await?;
            to_json(report)
        }
        "status" => to_json(service.status()?),
        "enumerate" => {
            let range = parse_range(flags)?;
            let report = service.enumerate(range).await?;
            to_json(report)
        }
        "sync" => {
            let range = parse_range(flags)?;
            let report = service.sync(range, control).await?;
            to_json(report)
        }
        "test-destination" => {
            let id = flag_value(flags, "--id");
            let report = service.test_destination(id.as_deref()).await?;
            to_json(report)
        }
        "logout" => to_json(service.logout()?),
        "cleanup" => {
            let report = service.cleanup().await?;
            to_json(report)
        }
        "config" => to_json(service.config_view()),
        "set-secret" => {
            let reference = flag_value(flags, "--reference").ok_or_else(|| {
                ExporterError::Usage("set-secret requires --reference <service/account>".into())
            })?;
            let mut value = String::new();
            std::io::stdin()
                .read_to_string(&mut value)
                .map_err(ExporterError::Io)?;
            let value = value.trim_end_matches(['\r', '\n']).to_owned();
            let report = service.set_secret(&reference, &value)?;
            to_json(report)
        }
        _ => unreachable!("command was validated above"),
    }
}

fn to_json<T: serde::Serialize>(value: T) -> Result<Value> {
    serde_json::to_value(value)
        .map_err(|error| ExporterError::Message(format!("unable to serialize output: {error}")))
}

fn flag_value(flags: &[String], name: &str) -> Option<String> {
    flags
        .iter()
        .position(|flag| flag == name)
        .and_then(|position| flags.get(position + 1))
        .cloned()
}

fn parse_range(flags: &[String]) -> Result<DateRange> {
    match (
        flag_value(flags, "--start"),
        flag_value(flags, "--end"),
        flag_value(flags, "--months"),
    ) {
        (Some(start), Some(end), _) => date_range_from_strings(&start, &end),
        (None, None, months) => {
            let months = match months {
                Some(months) => months.parse::<u32>().map_err(|error| {
                    ExporterError::InvalidDateRange(format!(
                        "invalid --months value '{months}': {error}"
                    ))
                })?,
                None => 12,
            };
            if months == 0 {
                return Err(ExporterError::InvalidDateRange(
                    "--months must be at least 1".into(),
                ));
            }
            DateRange::last_months(chrono::Utc::now().date_naive(), months)
        }
        _ => Err(ExporterError::InvalidDateRange(
            "provide both --start and --end, or neither (with optional --months)".into(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{local_destination, DEFAULT_LOCAL_DESTINATION_ID};
    use crate::memory_secret::MemorySecretBackend;
    use crate::provider::{
        GOOGLE_DRIVE_CLIENT_ID_REFERENCE, GOOGLE_DRIVE_CLIENT_SECRET_REFERENCE,
        GOOGLE_DRIVE_REFRESH_TOKEN_REFERENCE,
    };
    use crate::service::local_only_config;
    use chrono::Utc;
    use serde_json::json;
    use std::path::{Path, PathBuf};
    use zoom_exporter_core::db::{DownloadJobUpdate, ExporterDb};
    use zoom_exporter_core::download::{DiskProbe, PREFLIGHT_MARGIN_BYTES};
    use zoom_exporter_core::identity::ZoomIdentity;
    use zoom_exporter_core::model::DownloadPhase;
    use zoom_exporter_core::oauth::BrowserOpener;
    use zoom_exporter_core::test_server::{TestResponse, TestServer};

    struct NoopBrowser;

    impl BrowserOpener for NoopBrowser {
        fn open(&self, _url: &str) -> Result<()> {
            Ok(())
        }
    }

    /// Returns exactly one byte less than the doubled requirement and fails if
    /// the preflight does not consult the destination volume.
    struct DoubledRequirementProbe {
        file_size: u64,
        staging: PathBuf,
        destination: PathBuf,
    }

    impl DiskProbe for DoubledRequirementProbe {
        fn available_bytes(&self, _path: &Path) -> Result<u64> {
            Ok(2 * self.file_size + PREFLIGHT_MARGIN_BYTES - 1)
        }

        fn same_volume(&self, first: &Path, second: &Path) -> Result<bool> {
            assert!(
                first.starts_with(&self.staging),
                "preflight staging path {} is outside {}",
                first.display(),
                self.staging.display()
            );
            assert_eq!(
                second,
                self.destination.as_path(),
                "local destination root must be wired"
            );
            Ok(true)
        }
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

    fn meeting_json(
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

    fn token_bundle(api_url: &str) -> zoom_exporter_core::oauth::TokenBundle {
        zoom_exporter_core::oauth::TokenBundle {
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
            destination_id: DEFAULT_LOCAL_DESTINATION_ID,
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

    fn service_with(
        config: crate::config::AppConfig,
        config_path: PathBuf,
        backend: Arc<MemorySecretBackend>,
        probe: Arc<dyn DiskProbe>,
    ) -> ExporterService {
        ExporterService::new(
            config,
            config_path,
            backend.clone(),
            backend,
            probe,
            Arc::new(NoopBrowser),
        )
        .expect("service builds")
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cli_sync_requires_two_copies_for_a_same_volume_local_destination() {
        let temp = tempfile::tempdir().expect("temp dir");
        let staging = temp.path().join("data").join("staging");
        let destination = temp.path().join("exports");
        let data_dir = temp.path().join("data");
        let config =
            local_only_config(data_dir.clone(), destination.clone()).expect("config builds");
        seed_identity(&config.exporter_db_path());
        let fixture_size = 4096usize;

        let download_server =
            TestServer::start(vec![TestResponse::new(200, vec![7u8; fixture_size])]).await;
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
                    "meetings": [meeting_json("meeting-1", "file-1", &download_url, fixture_size)]
                }),
            ),
            TestResponse::json(
                200,
                &meeting_json("meeting-1", "file-1", &download_url, fixture_size),
            ),
        ])
        .await;
        let backend = Arc::new(MemorySecretBackend::new());
        backend.put(
            zoom_exporter_core::oauth::DEFAULT_KEYCHAIN_REFERENCE,
            &serde_json::to_string(&token_bundle(&api_server.base_url()))
                .expect("bundle serializes"),
        );
        let probe = Arc::new(DoubledRequirementProbe {
            file_size: fixture_size as u64,
            staging: staging.clone(),
            destination: destination.clone(),
        });
        let service = service_with(
            config.clone(),
            temp.path().join("config.json"),
            backend,
            probe,
        );
        let output = run(
            &[
                "sync".into(),
                "--start".into(),
                "2024-01-01".into(),
                "--end".into(),
                "2024-01-31".into(),
            ],
            &service,
        )
        .await
        .expect("CLI sync pauses instead of failing");
        let required = 2 * fixture_size as u64 + PREFLIGHT_MARGIN_BYTES;
        let paused = output["paused"].as_str().expect("paused reason");
        assert!(
            paused.contains(&format!("need {required} bytes")),
            "paused reason must show the doubled requirement: {paused}"
        );
        assert!(
            download_server.requests().is_empty(),
            "no download should start"
        );
        let db = ExporterDb::open(&config.exporter_db_path()).expect("exporter db opens");
        let job = db
            .load_download_job(
                "account-1",
                "meeting-1",
                "file-1",
                DEFAULT_LOCAL_DESTINATION_ID,
            )
            .expect("job loads")
            .expect("job exists");
        assert_eq!(job.phase, DownloadPhase::InsufficientDisk);
        assert!(job
            .failure_reason
            .as_deref()
            .unwrap_or_default()
            .contains("insufficient disk space"));
        download_server.shutdown().await;
        api_server.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cli_status_runs_startup_cleanup_without_deleting_active_parts() {
        let temp = tempfile::tempdir().expect("temp dir");
        let staging = temp.path().join("data").join("staging");
        std::fs::create_dir_all(&staging).expect("staging exists");
        let config = local_only_config(temp.path().join("data"), temp.path().join("exports"))
            .expect("config builds");
        seed_identity(&config.exporter_db_path());
        let active = staging.join("active.part");
        let orphan = staging.join("orphan.part");
        std::fs::write(&active, b"active").expect("active part writes");
        std::fs::write(&orphan, b"orphan").expect("orphan part writes");
        seed_job(
            &config.exporter_db_path(),
            "meeting-1",
            "file-active",
            DownloadPhase::Downloading,
            Some(&active),
        );
        let backend = Arc::new(MemorySecretBackend::new());
        let service = service_with(
            config.clone(),
            temp.path().join("config.json"),
            backend,
            Arc::new(zoom_exporter_core::download::SystemDiskProbe),
        );
        let output = run(&["status".into()], &service)
            .await
            .expect("status succeeds");
        assert!(active.exists(), "active .part must survive startup cleanup");
        assert!(!orphan.exists(), "orphan .part must be removed at startup");
        assert_eq!(output["counts"]["active_parts"].as_u64(), Some(1));
        let text = output.to_string();
        assert!(!text.contains("access-secret-1"));
        assert!(!text.contains("refresh-secret-1"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cli_cleanup_removes_orphaned_parts_and_manifested_staging_only() {
        let temp = tempfile::tempdir().expect("temp dir");
        let staging = temp.path().join("data").join("staging");
        std::fs::create_dir_all(&staging).expect("staging exists");
        let config = local_only_config(temp.path().join("data"), temp.path().join("exports"))
            .expect("config builds");
        seed_identity(&config.exporter_db_path());
        let active = staging.join("active.part");
        let failed = staging.join("failed.part");
        let orphan = staging.join("orphan.part");
        let manifested = staging.join("manifested.mp4");
        let pending = staging.join("pending.mp4");
        for path in [&active, &failed, &orphan, &manifested, &pending] {
            std::fs::write(path, b"fixture").expect("fixture writes");
        }
        seed_job(
            &config.exporter_db_path(),
            "m1",
            "f-active",
            DownloadPhase::Downloading,
            Some(&active),
        );
        seed_job(
            &config.exporter_db_path(),
            "m2",
            "f-failed",
            DownloadPhase::Failed,
            Some(&failed),
        );
        seed_job(
            &config.exporter_db_path(),
            "m3",
            "f-manifested",
            DownloadPhase::Manifested,
            Some(&manifested),
        );
        seed_job(
            &config.exporter_db_path(),
            "m4",
            "f-pending",
            DownloadPhase::CoreQueued,
            Some(&pending),
        );
        let backend = Arc::new(MemorySecretBackend::new());
        let service = service_with(
            config,
            temp.path().join("config.json"),
            backend,
            Arc::new(zoom_exporter_core::download::SystemDiskProbe),
        );
        let output = run(&["cleanup".into()], &service)
            .await
            .expect("cleanup succeeds");
        assert!(active.exists());
        assert!(failed.exists());
        assert!(pending.exists());
        assert!(!orphan.exists());
        assert!(!manifested.exists());
        let removed_orphans = output["removed_orphaned_parts"]
            .as_array()
            .expect("orphan list");
        let removed_manifested = output["removed_manifested_files"]
            .as_array()
            .expect("manifested list");
        assert_eq!(removed_orphans.len(), 1);
        assert_eq!(removed_manifested.len(), 1);
        assert!(output["errors"].as_array().expect("errors list").is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cli_status_prints_references_not_secret_values() {
        let temp = tempfile::tempdir().expect("temp dir");
        let config = local_only_config(temp.path().join("data"), temp.path().join("exports"))
            .expect("config builds");
        seed_identity(&config.exporter_db_path());
        let backend = Arc::new(MemorySecretBackend::new());
        backend.put(
            zoom_exporter_core::oauth::DEFAULT_KEYCHAIN_REFERENCE,
            &serde_json::to_string(&token_bundle("https://api.zoom.us"))
                .expect("bundle serializes"),
        );
        backend.put(GOOGLE_DRIVE_CLIENT_ID_REFERENCE, "drive-client-id-value");
        backend.put(
            GOOGLE_DRIVE_CLIENT_SECRET_REFERENCE,
            "drive-client-secret-value",
        );
        backend.put(GOOGLE_DRIVE_REFRESH_TOKEN_REFERENCE, "drive-refresh-value");
        let service = service_with(
            config,
            temp.path().join("config.json"),
            backend,
            Arc::new(zoom_exporter_core::download::SystemDiskProbe),
        );
        let output = run(&["status".into()], &service)
            .await
            .expect("status succeeds");
        let text = output.to_string();
        assert!(text.contains("zoom-cloud-exporter/zoom-oauth"));
        assert!(text.contains(GOOGLE_DRIVE_REFRESH_TOKEN_REFERENCE));
        assert!(text.contains("\"present\":true"));
        assert!(!text.contains("access-secret-1"));
        assert!(!text.contains("refresh-secret-1"));
        assert!(!text.contains("drive-client-id-value"));
        assert!(!text.contains("drive-client-secret-value"));
        assert!(!text.contains("drive-refresh-value"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cli_test_destination_reports_local_success_without_credentials() {
        let temp = tempfile::tempdir().expect("temp dir");
        let destination = temp.path().join("exports");
        let config = local_only_config(temp.path().join("data"), destination.clone())
            .expect("config builds");
        let backend = Arc::new(MemorySecretBackend::new());
        let service = service_with(
            config,
            temp.path().join("config.json"),
            backend,
            Arc::new(zoom_exporter_core::download::SystemDiskProbe),
        );
        let output = run(&["test-destination".into()], &service)
            .await
            .expect("local destination probe succeeds");
        assert_eq!(output["ok"], true);
        assert_eq!(output["kind"], "local");
        assert!(destination.exists());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cli_drive_missing_refresh_token_names_the_reference_and_manual_setup() {
        let temp = tempfile::tempdir().expect("temp dir");
        let mut config = local_only_config(temp.path().join("data"), temp.path().join("exports"))
            .expect("config builds");
        config.destinations.push(
            serde_json::from_value(json!({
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
        let service = service_with(
            config,
            temp.path().join("config.json"),
            backend,
            Arc::new(zoom_exporter_core::download::SystemDiskProbe),
        );
        let error = run(&["test-destination".into()], &service)
            .await
            .expect_err("missing Drive refresh token fails");
        let text = error.to_string();
        assert!(text.contains(GOOGLE_DRIVE_REFRESH_TOKEN_REFERENCE));
        assert!(text.contains("refresh token"));
        assert!(text.contains("out-of-band"));
        assert!(text.contains("README"));
        assert!(!text.contains("drive-client-id"));
        assert!(!text.contains("drive-client-secret"));
    }

    #[test]
    fn cli_usage_is_explicit_when_no_command_is_given() {
        let temp = tempfile::tempdir().expect("temp dir");
        let config = local_only_config(temp.path().join("data"), temp.path().join("exports"))
            .expect("config builds");
        let backend = Arc::new(MemorySecretBackend::new());
        let service = service_with(
            config,
            temp.path().join("config.json"),
            backend,
            Arc::new(zoom_exporter_core::download::SystemDiskProbe),
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime builds");
        let error = runtime
            .block_on(run(&[], &service))
            .expect_err("missing command");
        assert!(error.to_string().contains("USAGE:"));

        let error = runtime
            .block_on(run(&["bogus".into()], &service))
            .expect_err("unknown command");
        assert!(matches!(error, ExporterError::Usage(_)));
    }

    #[test]
    fn partial_failures_map_to_the_documented_exit_status() {
        let failed = json!({
            "failed_files": [{"meeting_uuid": "meeting-1", "reason": "boom"}],
            "core_failed": 0,
            "cancelled": false
        });
        assert_eq!(exit_code("sync", &failed), EXIT_FAILED_JOBS);
        let core_failed = json!({
            "failed_files": [],
            "core_failed": 2,
            "cancelled": false
        });
        assert_eq!(exit_code("sync", &core_failed), EXIT_FAILED_JOBS);
        let clean = json!({
            "failed_files": [],
            "core_failed": 0,
            "cancelled": false
        });
        assert_eq!(exit_code("sync", &clean), 0);
        assert_eq!(exit_code("status", &failed), 0);
        let cancelled = json!({
            "failed_files": [],
            "core_failed": 0,
            "cancelled": true
        });
        assert_eq!(exit_code("sync", &cancelled), EXIT_SIGINT);
    }

    #[test]
    fn parse_range_requires_both_bounds_or_neither() {
        let error = parse_range(&["--start".into(), "2024-01-01".into()]).expect_err("missing end");
        assert!(error.to_string().contains("provide both"));
        let range = parse_range(&["--months".into(), "3".into()]).expect("months range");
        assert!(range.start < range.end);
    }

    #[test]
    fn local_destination_helper_builds_a_local_config() {
        let destination = local_destination("local-primary", "Local", Path::new("/tmp/exports"))
            .expect("local destination");
        assert_eq!(destination.kind, "local");
        assert_eq!(
            destination
                .config
                .get("root")
                .and_then(|value| value.as_str()),
            Some("/tmp/exports")
        );
    }
}
