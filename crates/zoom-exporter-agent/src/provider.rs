//! Destination provider factory adapter.
//!
//! The exporter does not implement upload, manifest, ledger, or provider logic
//! itself. It resolves non-secret `$secret` placeholders through an injectable
//! secret resolver and then delegates construction to the uploader agent's
//! shared provider factory, which builds the core destination implementations.
//! Tests substitute an in-memory resolver; production uses the OS keychain.

use std::sync::Arc;

use serde_json::Value;
use zoom_exporter_core::error::{ExporterError, Result};
use zoom_recording_core::destinations::DestinationProvider;
use zoom_recording_core::ledger::DestinationConfig;

use crate::keychain::{OsKeychainBackend, SecretBackend};

const SECRET_MARKER: &str = "$secret";

/// The Zoom OAuth bundle lives in its own keychain entry. Google Drive uses
/// three separate entries, so a Zoom refresh rotation cannot overwrite Drive
/// credentials and a Drive reauthorization cannot overwrite the Zoom bundle.
pub const GOOGLE_DRIVE_CLIENT_ID_REFERENCE: &str = "zoom-cloud-exporter/google-drive/client-id";
pub const GOOGLE_DRIVE_CLIENT_SECRET_REFERENCE: &str =
    "zoom-cloud-exporter/google-drive/client-secret";
pub const GOOGLE_DRIVE_REFRESH_TOKEN_REFERENCE: &str =
    "zoom-cloud-exporter/google-drive/refresh-token";

/// Keychain references for the Google Drive OAuth credential fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoogleDriveSecretReferences {
    pub client_id: String,
    pub client_secret: String,
    pub refresh_token: String,
}

impl Default for GoogleDriveSecretReferences {
    fn default() -> Self {
        Self {
            client_id: GOOGLE_DRIVE_CLIENT_ID_REFERENCE.to_owned(),
            client_secret: GOOGLE_DRIVE_CLIENT_SECRET_REFERENCE.to_owned(),
            refresh_token: GOOGLE_DRIVE_REFRESH_TOKEN_REFERENCE.to_owned(),
        }
    }
}

/// Resolves one keychain reference. Production reads the OS keychain; tests
/// substitute a map-backed resolver so no test touches the real keychain.
pub trait SecretResolver: Send + Sync {
    fn resolve(&self, reference: &str) -> Result<String>;
}

/// Production resolver reading the exporter's own keychain namespace. The
/// backend seam exists so tests can prove the namespace and missing-entry
/// behavior without touching the real OS keychain.
pub struct OsKeychainResolver {
    backend: Arc<dyn SecretBackend>,
}

impl OsKeychainResolver {
    pub fn new() -> Self {
        Self::with_backend(Arc::new(OsKeychainBackend))
    }

    pub fn with_backend(backend: Arc<dyn SecretBackend>) -> Self {
        Self { backend }
    }
}

impl Default for OsKeychainResolver {
    fn default() -> Self {
        Self::new()
    }
}

impl SecretResolver for OsKeychainResolver {
    fn resolve(&self, reference: &str) -> Result<String> {
        // Validate first so a foreign namespace is rejected before the backend
        // is touched; this is the same contract `set_secret` enforces.
        crate::keychain::parse_reference(reference)?;
        let loaded = self.backend.load(reference).map_err(|error| {
            ExporterError::Keychain(format!(
                "unable to read secret reference '{reference}': {error}"
            ))
        })?;
        loaded.ok_or_else(|| {
            ExporterError::Keychain(format!(
                "secret reference '{reference}' is not present in the OS keychain"
            ))
        })
    }
}

/// Builds the exporter's Google Drive destination configuration. The persisted
/// config contains only `$secret` references for the three credential fields;
/// the root folder ID is non-secret.
pub fn google_drive_destination_config(
    id: impl Into<String>,
    name: impl Into<String>,
    root_folder_id: impl Into<String>,
    references: &GoogleDriveSecretReferences,
) -> Result<DestinationConfig> {
    serde_json::from_value(serde_json::json!({
        "id": id.into(),
        "name": name.into(),
        "kind": "google_drive",
        "concurrency": 1,
        "config": {
            "client_id": { "$secret": &references.client_id },
            "client_secret": { "$secret": &references.client_secret },
            "refresh_token": { "$secret": &references.refresh_token },
            "root_folder_id": root_folder_id.into()
        }
    }))
    .map_err(|error| {
        ExporterError::Message(format!("invalid Google Drive destination config: {error}"))
    })
}

/// Resolves `$secret` placeholders in a destination config without mutating the
/// caller's value. This mirrors the uploader agent's resolution rule: an object
/// with exactly one `$secret` key becomes the referenced secret string.
pub fn resolve_secret_placeholders_with(
    resolver: &dyn SecretResolver,
    value: &mut Value,
) -> Result<()> {
    match value {
        Value::Object(object) => {
            if object.len() == 1 && object.contains_key(SECRET_MARKER) {
                let marker = object.get(SECRET_MARKER).cloned().unwrap_or_default();
                let reference = marker.as_str().ok_or_else(|| {
                    ExporterError::Message(
                        "$secret must be a service/account reference string".into(),
                    )
                })?;
                *value = Value::String(resolver.resolve(reference)?);
                return Ok(());
            }
            for child in object.values_mut() {
                resolve_secret_placeholders_with(resolver, child)?;
            }
        }
        Value::Array(items) => {
            for item in items {
                resolve_secret_placeholders_with(resolver, item)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Builds a destination provider through the uploader agent's shared factory
/// after resolving secret placeholders with the supplied resolver.
pub fn destination_provider_with_resolver(
    config: &DestinationConfig,
    resolver: &dyn SecretResolver,
) -> Result<Arc<dyn DestinationProvider>> {
    let mut resolved = config.clone();
    resolve_secret_placeholders_with(resolver, &mut resolved.config)?;
    // The shared factory owns destination construction. After resolution there
    // are no placeholders left, so its own keychain lookup is a no-op.
    Ok(zoom_uploader_agent::provider::destination_provider(
        &resolved,
    )?)
}

/// Production provider factory using the OS keychain.
pub fn destination_provider(config: &DestinationConfig) -> Result<Arc<dyn DestinationProvider>> {
    destination_provider_with_resolver(config, &OsKeychainResolver::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory_secret::MemorySecretBackend;
    use serde_json::json;

    struct NoSecrets;

    impl SecretResolver for NoSecrets {
        fn resolve(&self, reference: &str) -> Result<String> {
            panic!("unexpected secret resolution for '{reference}'")
        }
    }

    fn drive_config() -> DestinationConfig {
        google_drive_destination_config(
            "drive-test",
            "Google Drive test",
            "folder-123",
            &GoogleDriveSecretReferences::default(),
        )
        .expect("Google Drive config builds")
    }

    #[test]
    fn google_drive_config_uses_secret_placeholders_and_the_core_provider() {
        let config = drive_config();
        assert_eq!(config.kind, "google_drive");
        assert_eq!(
            config.config["client_id"],
            json!({ "$secret": GOOGLE_DRIVE_CLIENT_ID_REFERENCE })
        );
        assert_eq!(
            config.config["client_secret"],
            json!({ "$secret": GOOGLE_DRIVE_CLIENT_SECRET_REFERENCE })
        );
        assert_eq!(
            config.config["refresh_token"],
            json!({ "$secret": GOOGLE_DRIVE_REFRESH_TOKEN_REFERENCE })
        );
        assert_eq!(config.config["root_folder_id"], "folder-123");

        let backend = Arc::new(MemorySecretBackend::new());
        backend.put(GOOGLE_DRIVE_CLIENT_ID_REFERENCE, "drive-client-id-value");
        backend.put(
            GOOGLE_DRIVE_CLIENT_SECRET_REFERENCE,
            "drive-client-secret-value",
        );
        backend.put(GOOGLE_DRIVE_REFRESH_TOKEN_REFERENCE, "drive-refresh-value");
        let provider = destination_provider_with_resolver(&config, backend.as_ref())
            .expect("Google Drive provider builds");
        assert_eq!(provider.name(), "google_drive");
        assert_eq!(
            backend.reads(),
            vec![
                GOOGLE_DRIVE_CLIENT_ID_REFERENCE.to_owned(),
                GOOGLE_DRIVE_CLIENT_SECRET_REFERENCE.to_owned(),
                GOOGLE_DRIVE_REFRESH_TOKEN_REFERENCE.to_owned(),
            ]
        );

        // The caller's config keeps placeholders; resolved values never leak
        // back into the persisted destination configuration.
        assert_eq!(
            config.config["client_secret"],
            json!({ "$secret": GOOGLE_DRIVE_CLIENT_SECRET_REFERENCE })
        );
        let serialized = config.config.to_string();
        assert!(!serialized.contains("drive-client-id-value"));
        assert!(!serialized.contains("drive-client-secret-value"));
        assert!(!serialized.contains("drive-refresh-value"));
    }

    #[test]
    fn local_and_s3_configs_still_parse_through_the_shared_factory() {
        let local: DestinationConfig = serde_json::from_value(json!({
            "id": "local-test",
            "name": "Local test",
            "kind": "local",
            "concurrency": 1,
            "config": { "root": "/tmp/zoom-cloud-exporter-local-test" }
        }))
        .expect("local config deserializes");
        let provider =
            destination_provider_with_resolver(&local, &NoSecrets).expect("local provider builds");
        assert_eq!(provider.name(), "local_folder");

        let s3: DestinationConfig = serde_json::from_value(json!({
            "id": "s3-test",
            "name": "S3 test",
            "kind": "s3",
            "concurrency": 1,
            "config": {
                "bucket": "exporter-test-bucket",
                "region": "us-east-1",
                "access_key_id": "access-key",
                "secret_access_key": "secret-key",
                "prefix": "zoom-exports",
                "path_style": true,
                "allow_http": false
            }
        }))
        .expect("S3 config deserializes");
        let provider =
            destination_provider_with_resolver(&s3, &NoSecrets).expect("S3 provider builds");
        assert_eq!(provider.name(), "s3");
    }

    #[test]
    fn unknown_destination_kind_is_rejected() {
        let config: DestinationConfig = serde_json::from_value(json!({
            "id": "unknown",
            "name": "Unknown",
            "kind": "carrier_pigeon",
            "concurrency": 1,
            "config": {}
        }))
        .expect("config deserializes");
        let error = destination_provider_with_resolver(&config, &NoSecrets)
            .err()
            .expect("unknown kind must fail");
        assert!(error.to_string().contains("carrier_pigeon"));
    }

    #[test]
    fn missing_drive_secret_reports_the_reference_without_the_value() {
        let config = drive_config();
        let backend = Arc::new(MemorySecretBackend::new());
        backend.put(GOOGLE_DRIVE_CLIENT_ID_REFERENCE, "drive-client-id-value");
        backend.put(
            GOOGLE_DRIVE_CLIENT_SECRET_REFERENCE,
            "drive-client-secret-value",
        );
        // refresh token deliberately missing
        let error = destination_provider_with_resolver(&config, backend.as_ref())
            .err()
            .expect("missing Drive refresh token must fail");
        let text = error.to_string();
        assert!(text.contains(GOOGLE_DRIVE_REFRESH_TOKEN_REFERENCE));
        assert!(!text.contains("drive-client-id-value"));
        assert!(!text.contains("drive-client-secret-value"));
    }

    #[test]
    fn os_resolver_rejects_foreign_keychain_namespaces() {
        let backend = Arc::new(MemorySecretBackend::new());
        let resolver = OsKeychainResolver::with_backend(backend.clone());
        for reference in [
            "ZoomLocalUploader/foo",
            "ZoomLocalUploader/zoom-oauth",
            "no-slash",
            "zoom-cloud-exporter/",
        ] {
            let error = resolver
                .resolve(reference)
                .expect_err("foreign or malformed reference must be rejected");
            assert!(
                matches!(error, ExporterError::Keychain(_)),
                "expected a Keychain error for {reference}, got {error:?}"
            );
            assert!(
                error.to_string().contains(reference),
                "the error must name the rejected reference: {error}"
            );
            assert!(
                crate::keychain::parse_reference(reference).is_err(),
                "parse_reference must reject {reference} too"
            );
        }
        let error = resolver
            .resolve("ZoomLocalUploader/foo")
            .expect_err("foreign namespace is rejected");
        assert!(error.to_string().contains("zoom-cloud-exporter/"));
        assert!(
            backend.reads().is_empty(),
            "the backend must not be probed for rejected references"
        );
    }

    #[test]
    fn os_resolver_accepts_the_same_exporter_references_set_secret_stores() {
        let backend = Arc::new(MemorySecretBackend::new());
        backend.put(
            GOOGLE_DRIVE_CLIENT_SECRET_REFERENCE,
            "drive-client-secret-value",
        );
        let resolver = OsKeychainResolver::with_backend(backend.clone());

        assert_eq!(
            resolver
                .resolve(GOOGLE_DRIVE_CLIENT_SECRET_REFERENCE)
                .expect("exporter namespace reference resolves"),
            "drive-client-secret-value"
        );
        assert_eq!(
            crate::keychain::parse_reference(GOOGLE_DRIVE_CLIENT_SECRET_REFERENCE)
                .expect("parse_reference accepts what set_secret accepts"),
            ("zoom-cloud-exporter", "google-drive/client-secret")
        );
        assert_eq!(
            backend.reads(),
            vec![GOOGLE_DRIVE_CLIENT_SECRET_REFERENCE.to_owned()]
        );
    }

    struct FailingBackend;

    impl SecretBackend for FailingBackend {
        fn load(&self, _reference: &str) -> Result<Option<String>> {
            Err(ExporterError::Message("keychain unavailable".into()))
        }

        fn store(&self, _reference: &str, _value: &str) -> Result<()> {
            Ok(())
        }

        fn delete(&self, _reference: &str) -> Result<()> {
            Ok(())
        }
    }

    #[test]
    fn os_resolver_reports_missing_entries_and_backend_failures_as_keychain_errors() {
        let resolver = OsKeychainResolver::with_backend(Arc::new(MemorySecretBackend::new()));
        let error = resolver
            .resolve(GOOGLE_DRIVE_REFRESH_TOKEN_REFERENCE)
            .expect_err("missing entry must fail");
        assert!(matches!(error, ExporterError::Keychain(_)));
        assert!(error
            .to_string()
            .contains(GOOGLE_DRIVE_REFRESH_TOKEN_REFERENCE));

        let resolver = OsKeychainResolver::with_backend(Arc::new(FailingBackend));
        let error = resolver
            .resolve(GOOGLE_DRIVE_CLIENT_ID_REFERENCE)
            .expect_err("backend failure must fail");
        assert!(matches!(error, ExporterError::Keychain(_)));
        assert!(error.to_string().contains("keychain unavailable"));
    }
}
