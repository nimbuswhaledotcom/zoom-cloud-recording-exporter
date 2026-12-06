//! Headless command-line entry point. All command behavior lives in the
//! library so tests can exercise the same dispatch with injected seams.

use std::path::PathBuf;
use std::process::ExitCode;

use zoom_exporter_agent::config::default_config_path;
use zoom_exporter_agent::service::ExporterService;

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let config_path = match take_config_path(&mut args) {
        Ok(path) => path,
        Err(message) => return fail(&message),
    };

    let service = match ExporterService::production_with_config_path(config_path) {
        Ok(service) => service,
        Err(error) => {
            return fail(&zoom_exporter_agent::core::download::redacted_error_text(
                &error,
            ))
        }
    };

    match zoom_exporter_agent::cli::run(&args, &service).await {
        Ok(report) => {
            println!("{report}");
            ExitCode::SUCCESS
        }
        Err(error) => fail(&zoom_exporter_agent::core::download::redacted_error_text(
            &error,
        )),
    }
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

fn fail(message: &str) -> ExitCode {
    // Structural, redacted text only. The caller never sees token values.
    println!("{}", serde_json::json!({ "ok": false, "error": message }));
    ExitCode::FAILURE
}
