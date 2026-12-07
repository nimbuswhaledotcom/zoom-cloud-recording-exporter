//! Non-secret application configuration.
//!
//! The config file contains paths, destination definitions with `$secret`
//! placeholders, and keychain reference names. It never contains Zoom tokens or
//! resolved destination credentials. Zoom tokens live in the OS keychain and
//! destination credentials are resolved only inside the provider factory.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use zoom_exporter_core::db::default_data_dir;
use zoom_exporter_core::error::{ExporterError, Result};
use zoom_exporter_core::oauth::DEFAULT_KEYCHAIN_REFERENCE;
use zoom_recording_core::ledger::DestinationConfig;

use crate::provider::{
    GOOGLE_DRIVE_CLIENT_ID_REFERENCE, GOOGLE_DRIVE_CLIENT_SECRET_REFERENCE,
    GOOGLE_DRIVE_REFRESH_TOKEN_REFERENCE,
};

/// Public client ID for the user's dedicated Zoom Marketplace app. The ID is not
/// a secret, but it is stored in the keychain like the token bundle so the app
/// has one credential path and config files stay free of account material.
pub const DEFAULT_ZOOM_CLIENT_ID_REFERENCE: &str = "zoom-cloud-exporter/zoom-client-id";
pub const DEFAULT_ZOOM_TOKEN_ENDPOINT: &str = "https://zoom.us/oauth/token";
pub const DEFAULT_ZOOM_AUTHORIZE_URL: &str = "https://zoom.us/oauth/authorize";
pub const DEFAULT_LOCAL_DESTINATION_ID: &str = "local-primary";
pub const DEFAULT_LOCAL_DESTINATION_NAME: &str = "Local folder";

/// Complete application configuration. Missing fields use the defaults below;
/// `normalize` fills effective paths and creates the zero-credential local
/// destination when no destination is configured.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub data_dir: PathBuf,
    pub staging_root: Option<PathBuf>,
    pub exporter_db_path: Option<PathBuf>,
    pub core_ledger_path: Option<PathBuf>,
    pub active_destination: String,
    pub destinations: Vec<DestinationConfig>,
    pub zoom_client_id_reference: String,
    pub zoom_token_reference: String,
    pub zoom_token_endpoint: String,
    pub zoom_authorize_url: String,
    pub drive_client_id_reference: String,
    pub drive_client_secret_reference: String,
    pub drive_refresh_token_reference: String,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            data_dir: default_data_dir(),
            staging_root: None,
            exporter_db_path: None,
            core_ledger_path: None,
            active_destination: DEFAULT_LOCAL_DESTINATION_ID.to_owned(),
            destinations: Vec::new(),
            zoom_client_id_reference: DEFAULT_ZOOM_CLIENT_ID_REFERENCE.to_owned(),
            zoom_token_reference: DEFAULT_KEYCHAIN_REFERENCE.to_owned(),
            zoom_token_endpoint: DEFAULT_ZOOM_TOKEN_ENDPOINT.to_owned(),
            zoom_authorize_url: DEFAULT_ZOOM_AUTHORIZE_URL.to_owned(),
            drive_client_id_reference: GOOGLE_DRIVE_CLIENT_ID_REFERENCE.to_owned(),
            drive_client_secret_reference: GOOGLE_DRIVE_CLIENT_SECRET_REFERENCE.to_owned(),
            drive_refresh_token_reference: GOOGLE_DRIVE_REFRESH_TOKEN_REFERENCE.to_owned(),
        }
    }
}

impl AppConfig {
    /// Loads a config file or creates a default one. The returned config has
    /// effective paths and at least one destination.
    pub fn load_or_create(path: &Path) -> Result<(Self, bool)> {
        if path.exists() {
            let text = std::fs::read_to_string(path).map_err(|error| {
                ExporterError::Message(format!("unable to read config {}: {error}", path.display()))
            })?;
            let mut config: AppConfig = serde_json::from_str(&text).map_err(|error| {
                ExporterError::Message(format!(
                    "config {} is not valid JSON: {error}",
                    path.display()
                ))
            })?;
            config.normalize()?;
            Ok((config, false))
        } else {
            let mut config = Self::default();
            config.normalize()?;
            config.save(path)?;
            Ok((config, true))
        }
    }

    /// Validates and fills defaults. This is deliberately conservative: it
    /// rejects duplicate destination IDs, empty IDs, and an active destination
    /// that does not exist, so a typo cannot silently export to the wrong place.
    pub fn normalize(&mut self) -> Result<()> {
        if self.data_dir.as_os_str().is_empty() {
            self.data_dir = default_data_dir();
        }
        if self.destinations.is_empty() {
            let root = self.data_dir.join("exports");
            self.destinations.push(local_destination(
                DEFAULT_LOCAL_DESTINATION_ID,
                DEFAULT_LOCAL_DESTINATION_NAME,
                &root,
            )?);
        }
        if self.active_destination.trim().is_empty() {
            self.active_destination = self.destinations[0].id.clone();
        }
        validate_oauth_endpoint("zoom_authorize_url", &self.zoom_authorize_url)?;
        validate_oauth_endpoint("zoom_token_endpoint", &self.zoom_token_endpoint)?;
        self.validate_destinations()?;
        if !self
            .destinations
            .iter()
            .any(|destination| destination.id == self.active_destination)
        {
            return Err(ExporterError::Message(format!(
                "active destination '{}' is not defined in the destinations list",
                self.active_destination
            )));
        }
        Ok(())
    }

    fn validate_destinations(&self) -> Result<()> {
        validate_destination_list(&self.destinations)
    }

    /// Writes the config through a same-directory temporary file, syncs it,
    /// and renames it into place. Credentials never appear in the file because
    /// `normalize`/`upsert_destination` validate every secret field.
    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            zoom_exporter_core::fs_security::create_private_dir(parent)?;
        }
        let text = serde_json::to_string_pretty(self).map_err(|error| {
            ExporterError::Message(format!("unable to serialize config: {error}"))
        })?;
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        let file_name = path
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or("config.json");
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let temporary = parent.join(format!(".{file_name}.tmp-{}-{nonce}", std::process::id()));
        let result = write_config_atomically(&temporary, path, text.as_bytes());
        if result.is_err() {
            let _ = std::fs::remove_file(&temporary);
        }
        result
    }

    /// Adds or replaces a destination. When `make_active` is set, the new
    /// destination becomes the active one. Validation runs against a candidate
    /// list, so a rejected destination leaves the config untouched.
    pub fn upsert_destination(
        &mut self,
        destination: DestinationConfig,
        make_active: bool,
    ) -> Result<()> {
        let mut candidate = self.destinations.clone();
        match candidate
            .iter_mut()
            .find(|existing| existing.id == destination.id)
        {
            Some(existing) => *existing = destination.clone(),
            None => candidate.push(destination.clone()),
        }
        let active = if make_active {
            destination.id
        } else {
            self.active_destination.clone()
        };
        validate_destination_list(&candidate)?;
        if !candidate.iter().any(|existing| existing.id == active) {
            return Err(ExporterError::Message(format!(
                "active destination '{}' is not defined in the destinations list",
                active
            )));
        }
        self.destinations = candidate;
        self.active_destination = active;
        Ok(())
    }

    pub fn active_destination(&self) -> Result<&DestinationConfig> {
        self.destinations
            .iter()
            .find(|destination| destination.id == self.active_destination)
            .ok_or_else(|| {
                ExporterError::Message(format!(
                    "active destination '{}' is not defined",
                    self.active_destination
                ))
            })
    }

    pub fn destination(&self, id: Option<&str>) -> Result<&DestinationConfig> {
        match id {
            Some(id) => self
                .destinations
                .iter()
                .find(|destination| destination.id == id)
                .ok_or_else(|| {
                    ExporterError::Message(format!("destination '{id}' is not defined"))
                }),
            None => self.active_destination(),
        }
    }

    pub fn staging_root(&self) -> PathBuf {
        self.staging_root
            .clone()
            .unwrap_or_else(|| self.data_dir.join("staging"))
    }

    pub fn exporter_db_path(&self) -> PathBuf {
        self.exporter_db_path
            .clone()
            .unwrap_or_else(|| self.data_dir.join("exporter.sqlite3"))
    }

    pub fn core_ledger_path(&self) -> PathBuf {
        self.core_ledger_path
            .clone()
            .unwrap_or_else(|| self.data_dir.join("core-ledger.sqlite3"))
    }

    /// A non-secret config view for `status` and the UI. Destination `config`
    /// values are the persisted values, so `$secret` placeholders remain.
    pub fn view(&self, config_path: &Path) -> ConfigView {
        ConfigView {
            config_path: config_path.display().to_string(),
            data_dir: self.data_dir.display().to_string(),
            staging_root: self.staging_root().display().to_string(),
            exporter_db_path: self.exporter_db_path().display().to_string(),
            core_ledger_path: self.core_ledger_path().display().to_string(),
            active_destination: self.active_destination.clone(),
            destinations: self
                .destinations
                .iter()
                .map(DestinationView::from)
                .collect(),
            zoom_client_id_reference: self.zoom_client_id_reference.clone(),
            zoom_token_reference: self.zoom_token_reference.clone(),
            drive_client_id_reference: self.drive_client_id_reference.clone(),
            drive_client_secret_reference: self.drive_client_secret_reference.clone(),
            drive_refresh_token_reference: self.drive_refresh_token_reference.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DestinationView {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub concurrency: usize,
    pub config: serde_json::Value,
}

impl From<&DestinationConfig> for DestinationView {
    fn from(destination: &DestinationConfig) -> Self {
        Self {
            id: destination.id.clone(),
            name: destination.name.clone(),
            kind: destination.kind.clone(),
            concurrency: destination.concurrency,
            config: destination.config.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfigView {
    pub config_path: String,
    pub data_dir: String,
    pub staging_root: String,
    pub exporter_db_path: String,
    pub core_ledger_path: String,
    pub active_destination: String,
    pub destinations: Vec<DestinationView>,
    pub zoom_client_id_reference: String,
    pub zoom_token_reference: String,
    pub drive_client_id_reference: String,
    pub drive_client_secret_reference: String,
    pub drive_refresh_token_reference: String,
}

/// Builds a local-folder destination config through serde so core field
/// additions cannot break an exhaustive literal.
pub fn local_destination(
    id: impl Into<String>,
    name: impl Into<String>,
    root: &Path,
) -> Result<DestinationConfig> {
    serde_json::from_value(serde_json::json!({
        "id": id.into(),
        "name": name.into(),
        "kind": "local",
        "concurrency": 1,
        "config": { "root": root.to_string_lossy() }
    }))
    .map_err(|error| ExporterError::Message(format!("invalid local destination config: {error}")))
}

/// OAuth endpoints come from the config file and are handed to the browser or
/// used for token exchange, so a plain-HTTP non-loopback URL is rejected.
fn validate_oauth_endpoint(name: &str, value: &str) -> Result<()> {
    zoom_exporter_core::http::parse_secure_url(value)
        .map_err(|error| ExporterError::Message(format!("{name} is invalid: {}", error)))?;
    Ok(())
}

fn validate_destination_list(destinations: &[DestinationConfig]) -> Result<()> {
    let mut seen = std::collections::HashSet::new();
    for destination in destinations {
        if destination.id.trim().is_empty() {
            return Err(ExporterError::Message(
                "destination id must not be empty".into(),
            ));
        }
        if destination.kind.trim().is_empty() {
            return Err(ExporterError::Message(format!(
                "destination '{}' has an empty kind",
                destination.id
            )));
        }
        if destination.name.trim().is_empty() {
            return Err(ExporterError::Message(format!(
                "destination '{}' has an empty name",
                destination.id
            )));
        }
        if destination.concurrency == 0 {
            return Err(ExporterError::Message(format!(
                "destination '{}' must allow at least one concurrent upload",
                destination.id
            )));
        }
        if !seen.insert(destination.id.clone()) {
            return Err(ExporterError::Message(format!(
                "duplicate destination id '{}'",
                destination.id
            )));
        }
        validate_secret_placeholders(destination)?;
    }
    Ok(())
}

const SECRET_CONFIG_FIELDS: &[&str] = &[
    "client_secret",
    "refresh_token",
    "secret_access_key",
    "access_key",
    "access_key_id",
    "password",
    "passphrase",
];

/// Credential fields must be `$secret` placeholders. A plaintext value is a
/// configuration bug because the config file is meant to be non-secret.
fn validate_secret_placeholders(destination: &DestinationConfig) -> Result<()> {
    for field in SECRET_CONFIG_FIELDS {
        let Some(value) = destination.config.get(*field) else {
            continue;
        };
        if value.is_null() {
            continue;
        }
        let reference = value
            .get("$secret")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|reference| !reference.is_empty());
        let valid = reference
            .map(|reference| crate::keychain::parse_reference(reference).is_ok())
            .unwrap_or(false);
        if !valid {
            return Err(ExporterError::Message(format!(
                "destination '{}' field '{}' must be a {{\"$secret\": \"service/account\"}} placeholder, not a plaintext value",
                destination.id, field
            )));
        }
    }
    Ok(())
}

fn write_config_atomically(temporary: &Path, path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;

    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(temporary).map_err(|error| {
        ExporterError::Message(format!(
            "unable to create temporary config {}: {error}",
            temporary.display()
        ))
    })?;
    file.write_all(bytes).map_err(|error| {
        ExporterError::Message(format!(
            "unable to write temporary config {}: {error}",
            temporary.display()
        ))
    })?;
    file.sync_all().map_err(|error| {
        ExporterError::Message(format!(
            "unable to sync temporary config {}: {error}",
            temporary.display()
        ))
    })?;
    drop(file);
    std::fs::rename(temporary, path).map_err(|error| {
        ExporterError::Message(format!(
            "unable to replace config {}: {error}",
            path.display()
        ))
    })?;
    // Best-effort directory sync so the rename itself is durable.
    #[cfg(unix)]
    if let Some(parent) = path.parent() {
        if let Ok(directory) = std::fs::File::open(parent) {
            let _ = directory.sync_all();
        }
    }
    Ok(())
}

/// Default config path used by the CLI and desktop shell.
pub fn default_config_path() -> PathBuf {
    default_data_dir().join("config.json")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_creates_the_zero_credential_local_destination() {
        let mut config = AppConfig::default();
        config.normalize().expect("default config normalizes");
        assert_eq!(config.active_destination, DEFAULT_LOCAL_DESTINATION_ID);
        let destination = config.active_destination().expect("active destination");
        assert_eq!(destination.kind, "local");
        assert_eq!(
            destination
                .config
                .get("root")
                .and_then(|value| value.as_str()),
            Some(config.data_dir.join("exports").to_string_lossy().as_ref())
        );
        assert_eq!(
            config.zoom_token_reference,
            zoom_exporter_core::oauth::DEFAULT_KEYCHAIN_REFERENCE
        );
    }

    #[test]
    fn oauth_endpoints_must_be_secure_or_loopback() {
        let mut config = AppConfig {
            zoom_token_endpoint: "http://zoom.us/oauth/token".into(),
            ..Default::default()
        };
        let error = config.normalize().expect_err("plain HTTP is rejected");
        assert!(error.to_string().contains("zoom_token_endpoint"));

        let mut config = AppConfig {
            zoom_authorize_url: "http://[::1]:8080/oauth/authorize".into(),
            zoom_token_endpoint: "http://127.0.0.1:8080/oauth/token".into(),
            ..Default::default()
        };
        config
            .normalize()
            .expect("loopback HTTP endpoints are accepted");
    }

    #[test]
    fn config_round_trips_without_secret_values() {
        let temp = tempfile::tempdir().expect("temp dir");
        let path = temp.path().join("config.json");
        let mut config = AppConfig {
            data_dir: temp.path().join("data"),
            ..Default::default()
        };
        config.destinations.push(
            serde_json::from_value(serde_json::json!({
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
            .expect("Drive destination config deserializes"),
        );
        config.active_destination = "drive-primary".into();
        config.normalize().expect("config normalizes");
        config.save(&path).expect("config saves");
        let (loaded, created) = AppConfig::load_or_create(&path).expect("config loads");
        assert!(!created);
        assert_eq!(loaded.active_destination, "drive-primary");
        let text = std::fs::read_to_string(&path).expect("config reads");
        assert!(text.contains(GOOGLE_DRIVE_REFRESH_TOKEN_REFERENCE));
        assert!(!text.contains("super-secret-value"));
    }

    #[test]
    fn rejects_plaintext_credentials_and_saves_with_owner_only_mode() {
        let temp = tempfile::tempdir().expect("temp dir");
        let mut config = AppConfig {
            data_dir: temp.path().join("data"),
            ..Default::default()
        };
        config.destinations.push(
            serde_json::from_value(serde_json::json!({
                "id": "drive-primary",
                "name": "Google Drive",
                "kind": "google_drive",
                "concurrency": 1,
                "config": {
                    "client_id": { "$secret": GOOGLE_DRIVE_CLIENT_ID_REFERENCE },
                    "client_secret": "plaintext-client-secret",
                    "refresh_token": { "$secret": GOOGLE_DRIVE_REFRESH_TOKEN_REFERENCE },
                    "root_folder_id": "folder-123"
                }
            }))
            .expect("Drive destination config deserializes"),
        );
        config.active_destination = "drive-primary".into();
        let error = config.normalize().expect_err("plaintext secret rejected");
        assert!(error.to_string().contains("client_secret"));
        assert!(error.to_string().contains("$secret"));

        config.destinations[0].config["client_secret"] =
            serde_json::json!({ "$secret": GOOGLE_DRIVE_CLIENT_SECRET_REFERENCE });
        config.normalize().expect("placeholder config normalizes");
        let path = temp.path().join("config.json");
        config.save(&path).expect("config saves atomically");
        let text = std::fs::read_to_string(&path).expect("config reads");
        assert!(text.contains(GOOGLE_DRIVE_CLIENT_SECRET_REFERENCE));
        assert!(!text.contains("plaintext-client-secret"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path)
                .expect("config metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
        let leftovers: Vec<_> = std::fs::read_dir(temp.path())
            .expect("temp directory")
            .filter_map(|entry| entry.ok())
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".config.json.tmp-")
            })
            .collect();
        assert!(leftovers.is_empty(), "atomic save left temporary files");

        let mut plaintext = config.destinations[0].clone();
        plaintext.config["refresh_token"] = serde_json::json!("plaintext-refresh");
        let error = config
            .upsert_destination(plaintext, true)
            .expect_err("upsert rejects plaintext credentials");
        assert!(error.to_string().contains("refresh_token"));
    }

    #[test]
    fn failed_upsert_leaves_destinations_and_active_unchanged() {
        let mut config = AppConfig {
            data_dir: PathBuf::from("/tmp/exporter-data"),
            ..Default::default()
        };
        config.normalize().expect("config normalizes");
        let before_len = config.destinations.len();
        let before_active = config.active_destination.clone();
        let drive: DestinationConfig = serde_json::from_value(serde_json::json!({
            "id": "drive-primary",
            "name": "Google Drive",
            "kind": "google_drive",
            "concurrency": 1,
            "config": {
                "client_id": { "$secret": GOOGLE_DRIVE_CLIENT_ID_REFERENCE },
                "client_secret": "plaintext-client-secret",
                "refresh_token": { "$secret": GOOGLE_DRIVE_REFRESH_TOKEN_REFERENCE },
                "root_folder_id": "folder-123"
            }
        }))
        .expect("Drive destination config deserializes");
        let error = config
            .upsert_destination(drive, true)
            .expect_err("plaintext secret rejected");
        assert!(error.to_string().contains("client_secret"));
        assert_eq!(config.destinations.len(), before_len);
        assert!(!config
            .destinations
            .iter()
            .any(|destination| destination.id == "drive-primary"));
        assert_eq!(config.active_destination, before_active);
    }

    #[test]
    fn secret_placeholders_must_use_the_exporter_keychain_namespace() {
        let mut config = AppConfig {
            data_dir: PathBuf::from("/tmp/exporter-data"),
            ..Default::default()
        };
        config.destinations.push(
            serde_json::from_value(serde_json::json!({
                "id": "drive-primary",
                "name": "Google Drive",
                "kind": "google_drive",
                "concurrency": 1,
                "config": {
                    "client_id": { "$secret": GOOGLE_DRIVE_CLIENT_ID_REFERENCE },
                    "client_secret": { "$secret": "ZoomLocalUploader/google-drive-client-secret" },
                    "refresh_token": { "$secret": GOOGLE_DRIVE_REFRESH_TOKEN_REFERENCE },
                    "root_folder_id": "folder-123"
                }
            }))
            .expect("Drive destination config deserializes"),
        );
        config.active_destination = "drive-primary".into();
        let error = config
            .normalize()
            .expect_err("foreign keychain namespace is rejected");
        assert!(error.to_string().contains("client_secret"));
        assert!(error.to_string().contains("$secret"));

        config.destinations[0].config["client_secret"] =
            serde_json::json!({ "$secret": GOOGLE_DRIVE_CLIENT_SECRET_REFERENCE });
        config
            .normalize()
            .expect("exporter namespace placeholders normalize");
    }

    #[test]
    fn rejects_an_active_destination_that_is_not_defined() {
        let mut config = AppConfig {
            active_destination: "missing".into(),
            ..Default::default()
        };
        let error = config.normalize().expect_err("missing active destination");
        assert!(error.to_string().contains("missing"));
    }

    #[test]
    fn rejects_duplicate_destination_ids() {
        let mut config = AppConfig::default();
        config.normalize().expect("normalizes");
        let duplicate = config.destinations[0].clone();
        config.destinations.push(duplicate);
        let error = config.normalize().expect_err("duplicate id");
        assert!(error.to_string().contains("duplicate destination id"));
    }
}
