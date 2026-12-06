//! Thin Tauri command surface. Every command forwards to the headless
//! `zoom-exporter-agent` service; the shell owns no SQLite, provider, keychain,
//! download, or upload logic.

use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use serde::Serialize;
use tauri::{Manager, State};
use zoom_exporter_agent::config::ConfigView;
use zoom_exporter_agent::control::AtomicSyncControl;
use zoom_exporter_agent::core::download::redacted_error_text;
use zoom_exporter_agent::core::error::ExporterError;
use zoom_exporter_agent::core::sync::local_destination_root;
use zoom_exporter_agent::service::{
    date_range_from_strings, CleanupReport, ConnectReport, EventView, ExporterService, JobView,
    LogoutReport, ReviewView, SecretStoredReport, StatusReport, SyncOutcome, TestDestinationReport,
};
use zoom_recording_core::ledger::DestinationConfig;

struct AppState {
    service: Arc<ExporterService>,
    control: Arc<AtomicSyncControl>,
    running: Arc<AtomicBool>,
}

impl AppState {
    fn production() -> Result<Self, String> {
        let service = ExporterService::production().map_err(redacted_error)?;
        Ok(Self {
            service: Arc::new(service),
            control: Arc::new(AtomicSyncControl::new()),
            running: Arc::new(AtomicBool::new(false)),
        })
    }
}

#[derive(Debug, Clone, Serialize)]
struct ControlReport {
    running: bool,
    paused: bool,
    cancelled: bool,
}

#[derive(Debug, Clone, Serialize)]
struct RunStatusReport {
    running: bool,
    paused: bool,
    cancelled: bool,
    status: StatusReport,
    jobs: Vec<JobView>,
    events: Vec<EventView>,
}

struct RunningGuard(Arc<AtomicBool>);

impl Drop for RunningGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn redacted_error(error: ExporterError) -> String {
    redacted_error_text(&error)
}

fn control_report(state: &AppState) -> ControlReport {
    ControlReport {
        running: state.running.load(Ordering::Acquire),
        paused: state.control.is_paused(),
        cancelled: state.control.is_cancelled(),
    }
}

#[tauri::command]
fn app_status(state: State<'_, AppState>) -> Result<StatusReport, String> {
    state.service.status().map_err(redacted_error)
}

#[tauri::command]
fn config_view(state: State<'_, AppState>) -> ConfigView {
    state.service.config_view()
}

#[tauri::command]
async fn connect(
    state: State<'_, AppState>,
    client_id: Option<String>,
) -> Result<ConnectReport, String> {
    let service = state.service.clone();
    service
        .connect(client_id.as_deref())
        .await
        .map_err(redacted_error)
}

#[tauri::command]
fn logout(state: State<'_, AppState>) -> Result<LogoutReport, String> {
    state.service.logout().map_err(redacted_error)
}

#[tauri::command]
async fn enumerate(
    state: State<'_, AppState>,
    start: String,
    end: String,
) -> Result<ReviewView, String> {
    let service = state.service.clone();
    let range = date_range_from_strings(&start, &end).map_err(redacted_error)?;
    service.enumerate(range).await.map_err(redacted_error)
}

#[tauri::command]
async fn start_sync(
    state: State<'_, AppState>,
    start: String,
    end: String,
) -> Result<SyncOutcome, String> {
    let range = date_range_from_strings(&start, &end).map_err(redacted_error)?;
    if state
        .running
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return Err("a sync is already running".into());
    }
    state.control.reset();
    let _guard = RunningGuard(state.running.clone());
    let service = state.service.clone();
    let control = state.control.clone();
    service.sync(range, control).await.map_err(redacted_error)
}

#[tauri::command]
fn pause_sync(state: State<'_, AppState>) -> ControlReport {
    state.control.pause();
    control_report(state.inner())
}

#[tauri::command]
fn resume_sync(state: State<'_, AppState>) -> ControlReport {
    state.control.resume();
    control_report(state.inner())
}

#[tauri::command]
fn cancel_sync(state: State<'_, AppState>) -> ControlReport {
    state.control.cancel();
    control_report(state.inner())
}

#[tauri::command]
fn run_status(state: State<'_, AppState>) -> Result<RunStatusReport, String> {
    let status = state.service.status().map_err(redacted_error)?;
    let jobs = state.service.jobs().map_err(redacted_error)?;
    let events = state.service.events(50).map_err(redacted_error)?;
    Ok(RunStatusReport {
        running: state.running.load(Ordering::Acquire),
        paused: state.control.is_paused(),
        cancelled: state.control.is_cancelled(),
        status,
        jobs,
        events,
    })
}

#[tauri::command]
async fn test_destination(
    state: State<'_, AppState>,
    id: Option<String>,
) -> Result<TestDestinationReport, String> {
    let service = state.service.clone();
    service
        .test_destination(id.as_deref())
        .await
        .map_err(redacted_error)
}

#[tauri::command]
async fn cleanup(state: State<'_, AppState>) -> Result<CleanupReport, String> {
    let service = state.service.clone();
    service.cleanup().await.map_err(redacted_error)
}

#[tauri::command]
fn set_secret(
    state: State<'_, AppState>,
    reference: String,
    value: String,
) -> Result<SecretStoredReport, String> {
    state
        .service
        .set_secret(&reference, &value)
        .map_err(redacted_error)
}

#[tauri::command]
fn save_destination(
    state: State<'_, AppState>,
    destination: DestinationConfig,
    make_active: bool,
) -> Result<ConfigView, String> {
    state
        .service
        .save_destination(destination, make_active)
        .map_err(redacted_error)
}

#[tauri::command]
fn open_destination(state: State<'_, AppState>) -> Result<String, String> {
    let config = state.service.config_view();
    let destination = config
        .destinations
        .iter()
        .find(|destination| destination.id == config.active_destination)
        .ok_or_else(|| "active destination is not defined".to_owned())?;
    if destination.kind != "local" {
        return Ok(format!(
            "{} is a {} destination; open it from its provider.",
            destination.name, destination.kind
        ));
    }
    let destination_config = DestinationConfig {
        id: destination.id.clone(),
        name: destination.name.clone(),
        kind: destination.kind.clone(),
        concurrency: destination.concurrency,
        config: destination.config.clone(),
    };
    let path = local_destination_root(&destination_config)
        .ok_or_else(|| "local destination has no root path".to_owned())?;
    std::fs::create_dir_all(&path)
        .map_err(|error| format!("unable to create {}: {error}", path.display()))?;
    open_path(&path)?;
    Ok(path.display().to_string())
}

fn open_path(path: &std::path::Path) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    let mut command = {
        let mut command = Command::new("explorer");
        command.arg(path);
        command
    };
    #[cfg(target_os = "macos")]
    let mut command = {
        let mut command = Command::new("open");
        command.arg(path);
        command
    };
    #[cfg(all(unix, not(target_os = "macos")))]
    let mut command = {
        let mut command = Command::new("xdg-open");
        command.arg(path);
        command
    };
    command
        .spawn()
        .map(|_| ())
        .map_err(|error| format!("unable to open {}: {error}", path.display()))
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let state = match AppState::production() {
        Ok(state) => state,
        Err(error) => {
            eprintln!("Zoom Cloud Recording Exporter failed to start: {error}");
            std::process::exit(1);
        }
    };
    tauri::Builder::default()
        .manage(state)
        .setup(|app| {
            // Startup orphan cleanup is part of the documented lifecycle. It
            // runs in the background so window creation is not blocked by
            // staging traversal.
            let cleanup_service = app.state::<AppState>().service.clone();
            tauri::async_runtime::spawn(async move {
                match cleanup_service.cleanup().await {
                    Ok(report) => {
                        for error in report.errors {
                            eprintln!("startup cleanup warning: {error}");
                        }
                    }
                    Err(error) => {
                        eprintln!("startup cleanup failed: {}", redacted_error(error))
                    }
                }
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            app_status,
            config_view,
            connect,
            logout,
            enumerate,
            start_sync,
            pause_sync,
            resume_sync,
            cancel_sync,
            run_status,
            test_destination,
            cleanup,
            set_secret,
            save_destination,
            open_destination,
        ])
        .run(tauri::generate_context!())
        .expect("failed to run Zoom Cloud Recording Exporter");
}
