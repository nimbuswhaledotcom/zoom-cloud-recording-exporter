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

/// Returns whether a secret reference exists in the exporter's OS keychain
/// namespace. References outside `zoom-cloud-exporter/` are treated as absent.
pub fn secret_exists(reference: &str) -> bool {
    use crate::keychain::{OsKeychainBackend, SecretBackend};

    if crate::keychain::parse_reference(reference).is_err() {
        return false;
    }
    OsKeychainBackend
        .load(reference)
        .map(|value| value.is_some())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    #[test]
    fn version_is_present() {
        assert!(!super::version().is_empty());
    }
}
