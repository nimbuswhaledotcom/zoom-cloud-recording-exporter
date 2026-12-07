//! Headless command-line entry point. All command behavior lives in the
//! library so tests can exercise the same dispatch with injected seams.

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;

use zoom_exporter_agent::cli::{
    command_is_known, exit_code, run_with_control, EXIT_ERROR, EXIT_SIGINT, EXIT_USAGE, USAGE,
};
use zoom_exporter_agent::config::default_config_path;
use zoom_exporter_agent::control::AtomicSyncControl;
use zoom_exporter_agent::service::ExporterService;

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|arg| arg == "-h" || arg == "--help") {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    if args.iter().any(|arg| arg == "-V" || arg == "--version") {
        println!("{}", zoom_exporter_core::VERSION);
        return ExitCode::SUCCESS;
    }
    let config_path = match take_config_path(&mut args) {
        Ok(path) => path,
        Err(message) => return fail(&message, EXIT_USAGE),
    };
    if let Some(command) = args.first() {
        if !command_is_known(command) {
            return fail(
                &format!("unknown command '{command}'; run --help for the command list"),
                EXIT_USAGE,
            );
        }
    }

    let control = Arc::new(AtomicSyncControl::new());
    let signalled = Arc::new(AtomicU8::new(0));
    install_signal_handler(control.clone(), signalled.clone());

    let service = match ExporterService::production_with_config_path(config_path) {
        Ok(service) => service,
        Err(error) => {
            return fail(
                &zoom_exporter_agent::core::download::redacted_error_text(&error),
                EXIT_ERROR,
            )
        }
    };

    let command = args.first().cloned().unwrap_or_default();
    match run_with_control(&args, &service, control).await {
        Ok(report) => {
            println!("{report}");
            let signal = signalled.load(Ordering::SeqCst);
            if signal != 0 {
                ExitCode::from(signal)
            } else {
                ExitCode::from(exit_code(&command, &report))
            }
        }
        Err(error) => {
            let code = match error {
                zoom_exporter_agent::core::error::ExporterError::Usage(_) => EXIT_USAGE,
                _ => EXIT_ERROR,
            };
            fail(
                &zoom_exporter_agent::core::download::redacted_error_text(&error),
                code,
            )
        }
    }
}

/// Installs SIGINT/SIGTERM handling. The first signal cancels the active sync so
/// partial work is tracked; a second signal exits immediately.
fn install_signal_handler(control: Arc<AtomicSyncControl>, signalled: Arc<AtomicU8>) {
    tokio::spawn(async move {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{signal, SignalKind};
            let Ok(mut terminate) = signal(SignalKind::terminate()) else {
                let _ = tokio::signal::ctrl_c().await;
                signalled.store(EXIT_SIGINT, Ordering::SeqCst);
                control.cancel();
                return;
            };
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {
                    signalled.store(EXIT_SIGINT, Ordering::SeqCst);
                    control.cancel();
                }
                _ = terminate.recv() => {
                    signalled.store(zoom_exporter_agent::cli::EXIT_SIGTERM, Ordering::SeqCst);
                    control.cancel();
                }
            }
            tokio::select! {
                _ = tokio::signal::ctrl_c() => std::process::exit(i32::from(EXIT_SIGINT)),
                _ = terminate.recv() => std::process::exit(i32::from(
                    zoom_exporter_agent::cli::EXIT_SIGTERM
                )),
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
            signalled.store(EXIT_SIGINT, Ordering::SeqCst);
            control.cancel();
        }
    });
}

/// Accepts `--config <path>` anywhere before dispatch and removes it from the
/// command arguments. `ZOOM_CLOUD_EXPORTER_CONFIG` is an equivalent override
/// for schedulers that prefer environment-based configuration.
fn take_config_path(args: &mut Vec<String>) -> Result<PathBuf, String> {
    let mut path = std::env::var_os("ZOOM_CLOUD_EXPORTER_CONFIG").map(PathBuf::from);
    let mut index = 0;
    while index < args.len() {
        if args[index] == "--config" {
            let Some(value) = args.get(index + 1) else {
                return Err("--config requires a path".into());
            };
            path = Some(PathBuf::from(value));
            args.drain(index..=index + 1);
            continue;
        }
        index += 1;
    }
    Ok(path.unwrap_or_else(default_config_path))
}

fn fail(message: &str, code: u8) -> ExitCode {
    // Structural, redacted text only. The caller never sees token values.
    println!("{}", serde_json::json!({ "ok": false, "error": message }));
    ExitCode::from(code)
}
