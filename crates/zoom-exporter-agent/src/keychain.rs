//! OS keychain adapter for the exporter's OAuth token bundle.
//!
//! The bundle is stored as one JSON value under a `service/account` reference,
//! using the uploader agent's keychain helper semantics. The core owns the
//! `TokenStore` trait and all token handling; this crate only provides the
//! concrete keychain implementation. The backend seam exists so tests can share
//! one in-memory secret store with the destination provider factory without
//! touching the real OS keychain.

use std::sync::Arc;

use zoom_exporter_core::error::{ExporterError, Result};
use zoom_exporter_core::oauth::{TokenStore, DEFAULT_KEYCHAIN_REFERENCE};

/// The exporter owns this keychain service namespace. References passed by a
/// caller must start with `zoom-cloud-exporter/`, so a config typo or a stale
/// UI request can never read another application's credentials.
pub const KEYCHAIN_SERVICE: &str = "zoom-cloud-exporter";
const MAX_ACCOUNT_CHARS: usize = 256;

/// Validates a `zoom-cloud-exporter/<account>` reference and returns its parts.
pub fn parse_reference(reference: &str) -> Result<(&str, &str)> {
    let invalid = |why: String| ExporterError::Keychain(why);
    let (service, account) = reference.split_once('/').ok_or_else(|| {
        invalid(format!(
            "secret reference '{reference}' must use the service/account form"
        ))
    })?;
    if service != KEYCHAIN_SERVICE {
        return Err(invalid(format!(
            "secret reference '{reference}' must start with '{KEYCHAIN_SERVICE}/'"
        )));
    }
    if account.is_empty() {
        return Err(invalid(format!(
            "secret reference '{reference}' has an empty account"
        )));
    }
    if account.chars().count() > MAX_ACCOUNT_CHARS || account.chars().any(char::is_control) {
        return Err(invalid(format!(
            "secret reference '{reference}' has a too-long or invalid account"
        )));
    }
    Ok((service, account))
}

fn entry(reference: &str) -> Result<keyring::Entry> {
    let (service, account) = parse_reference(reference)?;
    keyring::Entry::new(service, account)
        .map_err(|error| ExporterError::Keychain(error.to_string()))
}

/// A single secret entry addressed by a `service/account` reference.
///
/// Zoom OAuth bundles and Google Drive credentials use different references, so
/// they are different keychain entries and cannot overwrite each other.
pub trait SecretBackend: Send + Sync {
    fn load(&self, reference: &str) -> Result<Option<String>>;
    fn store(&self, reference: &str, value: &str) -> Result<()>;
    fn delete(&self, reference: &str) -> Result<()>;
}

/// Production backend using the OS keychain directly. One `get_password` call
/// distinguishes a missing entry from a real keychain failure, so status
/// polling does not probe the store twice.
pub struct OsKeychainBackend;

impl SecretBackend for OsKeychainBackend {
    fn load(&self, reference: &str) -> Result<Option<String>> {
        match entry(reference)?.get_password() {
            Ok(value) => Ok(Some(value)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(error) => Err(ExporterError::Keychain(error.to_string())),
        }
    }

    fn store(&self, reference: &str, value: &str) -> Result<()> {
        entry(reference)?
            .set_password(value)
            .map_err(|error| ExporterError::Keychain(error.to_string()))
    }

    fn delete(&self, reference: &str) -> Result<()> {
        entry(reference)?
            .delete_credential()
            .map_err(|error| ExporterError::Keychain(error.to_string()))
    }
}

/// Stores the OAuth bundle in the OS keychain under a single reference.
pub struct KeychainTokenStore {
    reference: String,
    backend: Arc<dyn SecretBackend>,
}

impl KeychainTokenStore {
    pub fn new(reference: impl Into<String>) -> Self {
        Self::with_backend(reference, Arc::new(OsKeychainBackend))
    }

    /// Uses the exporter's standard `zoom-cloud-exporter/zoom-oauth` reference.
    pub fn with_default_reference() -> Self {
        Self::new(DEFAULT_KEYCHAIN_REFERENCE)
    }

    pub fn with_backend(reference: impl Into<String>, backend: Arc<dyn SecretBackend>) -> Self {
        Self {
            reference: reference.into(),
            backend,
        }
    }

    pub fn reference(&self) -> &str {
        &self.reference
    }
}

impl TokenStore for KeychainTokenStore {
    fn load(&self) -> Result<Option<String>> {
        self.backend.load(&self.reference)
    }

    fn store(&self, value: &str) -> Result<()> {
        self.backend.store(&self.reference, value)
    }

    fn delete(&self) -> Result<()> {
        self.backend.delete(&self.reference)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory_secret::MemorySecretBackend;
    use crate::provider::{
        GOOGLE_DRIVE_CLIENT_ID_REFERENCE, GOOGLE_DRIVE_CLIENT_SECRET_REFERENCE,
        GOOGLE_DRIVE_REFRESH_TOKEN_REFERENCE,
    };
    use serde_json::json;
    use std::collections::HashSet;

    #[test]
    fn default_reference_is_stable() {
        let store = KeychainTokenStore::with_default_reference();
        assert_eq!(store.reference(), "zoom-cloud-exporter/zoom-oauth");
    }

    #[test]
    fn references_must_use_the_exporter_service_namespace() {
        assert_eq!(
            parse_reference("zoom-cloud-exporter/zoom-oauth").unwrap(),
            ("zoom-cloud-exporter", "zoom-oauth")
        );
        assert!(parse_reference("ZoomLocalUploader/zoom-oauth").is_err());
        assert!(parse_reference("zoom-cloud-exporter/").is_err());
        assert!(parse_reference("zoom-cloud-exporter/bad\naccount").is_err());
        assert!(parse_reference("no-slash").is_err());
    }

    #[test]
    fn zoom_and_drive_credentials_use_distinct_keychain_entries() {
        let references = [
            DEFAULT_KEYCHAIN_REFERENCE,
            GOOGLE_DRIVE_CLIENT_ID_REFERENCE,
            GOOGLE_DRIVE_CLIENT_SECRET_REFERENCE,
            GOOGLE_DRIVE_REFRESH_TOKEN_REFERENCE,
        ];
        let unique: HashSet<&str> = references.iter().copied().collect();
        assert_eq!(unique.len(), references.len());
        assert_ne!(
            GOOGLE_DRIVE_REFRESH_TOKEN_REFERENCE,
            DEFAULT_KEYCHAIN_REFERENCE
        );
    }

    #[test]
    fn zoom_rotation_does_not_clobber_drive_credentials() {
        let backend = Arc::new(MemorySecretBackend::new());
        backend.put(GOOGLE_DRIVE_CLIENT_ID_REFERENCE, "drive-client-id");
        backend.put(GOOGLE_DRIVE_CLIENT_SECRET_REFERENCE, "drive-client-secret");
        backend.put(GOOGLE_DRIVE_REFRESH_TOKEN_REFERENCE, "drive-refresh-1");
        let store = KeychainTokenStore::with_backend(DEFAULT_KEYCHAIN_REFERENCE, backend.clone());

        // Initial Zoom bundle.
        store
            .store(
                &json!({
                    "client_id": "zoom-client",
                    "access_token": "zoom-access-1",
                    "refresh_token": "zoom-refresh-1",
                    "expires_at": "2026-12-06T00:00:00Z",
                    "scope": "recording:read",
                    "token_type": "bearer",
                    "api_url": "https://api.zoom.us"
                })
                .to_string(),
            )
            .expect("store initial Zoom bundle");

        // A refresh rotation replaces the whole Zoom bundle in one write. It
        // must not touch the Drive entries.
        store
            .store(
                &json!({
                    "client_id": "zoom-client",
                    "access_token": "zoom-access-2",
                    "refresh_token": "zoom-refresh-2",
                    "expires_at": "2026-12-06T01:00:00Z",
                    "scope": "recording:read",
                    "token_type": "bearer",
                    "api_url": "https://api.zoom.us"
                })
                .to_string(),
            )
            .expect("store rotated Zoom bundle");

        assert_eq!(
            backend.get(GOOGLE_DRIVE_CLIENT_ID_REFERENCE).as_deref(),
            Some("drive-client-id")
        );
        assert_eq!(
            backend.get(GOOGLE_DRIVE_CLIENT_SECRET_REFERENCE).as_deref(),
            Some("drive-client-secret")
        );
        assert_eq!(
            backend.get(GOOGLE_DRIVE_REFRESH_TOKEN_REFERENCE).as_deref(),
            Some("drive-refresh-1")
        );
        let zoom_bundle: serde_json::Value =
            serde_json::from_str(&store.load().unwrap().expect("Zoom bundle"))
                .expect("bundle JSON");
        assert_eq!(zoom_bundle["access_token"], "zoom-access-2");
        assert_eq!(zoom_bundle["refresh_token"], "zoom-refresh-2");

        // A Drive refresh-token rotation writes only the Drive entry.
        backend
            .store(GOOGLE_DRIVE_REFRESH_TOKEN_REFERENCE, "drive-refresh-2")
            .expect("rotate Drive refresh token");
        let zoom_bundle: serde_json::Value =
            serde_json::from_str(&store.load().unwrap().expect("Zoom bundle"))
                .expect("bundle JSON");
        assert_eq!(zoom_bundle["access_token"], "zoom-access-2");
        assert_eq!(zoom_bundle["refresh_token"], "zoom-refresh-2");
        assert_eq!(
            backend.get(GOOGLE_DRIVE_REFRESH_TOKEN_REFERENCE).as_deref(),
            Some("drive-refresh-2")
        );
        assert_eq!(
            backend.writes(),
            vec![
                DEFAULT_KEYCHAIN_REFERENCE.to_owned(),
                DEFAULT_KEYCHAIN_REFERENCE.to_owned(),
                GOOGLE_DRIVE_REFRESH_TOKEN_REFERENCE.to_owned(),
            ]
        );
    }
}
