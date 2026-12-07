//! Headless engine for Zoom Cloud Recording Exporter.
//!
//! This crate owns Zoom OAuth, Zoom API enumeration, streaming downloads, exporter
//! state, and orchestration. The desktop shell only translates commands and events
//! to this engine.

pub mod api;
pub mod assets;
pub mod db;
pub mod download;
pub mod enumeration;
pub mod error;
pub mod fs_security;
pub mod http;
pub mod identity;
pub mod model;
pub mod oauth;
pub mod rate_limit;
pub mod sync;

#[cfg(any(test, feature = "test-support"))]
pub mod test_server;

/// Crate version reported by the CLI and the desktop About panel.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[cfg(test)]
mod tests {
    #[test]
    fn version_is_present() {
        assert!(!super::VERSION.is_empty());
    }
}
