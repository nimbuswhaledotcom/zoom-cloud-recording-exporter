//! Headless CLI support for Zoom Cloud Recording Exporter.

pub use zoom_exporter_core as core;

pub mod cli;
pub mod config;
pub mod control;
pub mod keychain;
pub mod provider;
pub mod service;

#[cfg(test)]
mod memory_secret;

pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// Returns whether a secret reference exists in the OS keychain.
///
/// The exporter reuses the uploader agent's keychain helper semantics. This
/// wrapper keeps the dependency surface explicit for the CLI.
pub fn secret_exists(reference: &str) -> bool {
    zoom_uploader_agent::credentials::secret_exists(reference).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    #[test]
    fn version_is_present() {
        assert!(!super::version().is_empty());
    }
}
