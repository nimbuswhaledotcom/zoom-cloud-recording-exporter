//! Stable exporter asset identity and deterministic staging layout.
//!
//! The core ledger's asset fingerprint is owned by this exporter. It includes
//! the Zoom account ID, the raw Zoom meeting UUID, the Zoom recording file ID,
//! and the completed download's SHA-256 so two accounts can never collide on a
//! shared destination. The core asset ID is versioned on content change.

use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::model::RecordingFileInfo;

const ASSET_DOMAIN: &[u8] = b"zoom-cloud-exporter/asset/v1";
const MEETING_DOMAIN: &[u8] = b"zoom-cloud-exporter/meeting/v1";

/// The stable identity of one downloaded Zoom recording file. Both fields are
/// derived from account, meeting, file, and content so the identity is stable
/// across runs and changes when the content changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssetIdentity {
    pub asset_id: String,
    pub fingerprint: String,
}

/// Computes the exporter's core asset identity. The fingerprint is the full
/// SHA-256 of the canonical identity; the asset ID is a versioned, full-length
/// form of the same digest.
pub fn asset_identity(
    account_id: &str,
    meeting_uuid: &str,
    zoom_file_id: &str,
    content_sha256: &str,
) -> AssetIdentity {
    let mut hasher = Sha256::new();
    hasher.update(ASSET_DOMAIN);
    for part in [account_id, meeting_uuid, zoom_file_id, content_sha256] {
        hasher.update([0_u8]);
        hasher.update(part.as_bytes());
    }
    let fingerprint = hex::encode(hasher.finalize());
    let asset_id = format!("zoom-v1-{fingerprint}");
    AssetIdentity {
        asset_id,
        fingerprint,
    }
}

/// The exporter's stable meeting identity. The core meeting row ID and the
/// staging folder suffix share the same account-aware digest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeetingIdentity {
    pub core_meeting_id: String,
    pub folder_suffix: String,
}

pub fn meeting_identity(account_id: &str, meeting_uuid: &str) -> MeetingIdentity {
    let mut hasher = Sha256::new();
    hasher.update(MEETING_DOMAIN);
    for part in [account_id, meeting_uuid] {
        hasher.update([0_u8]);
        hasher.update(part.as_bytes());
    }
    let digest = hex::encode(hasher.finalize());
    let folder_suffix: String = digest.chars().take(32).collect();
    MeetingIdentity {
        core_meeting_id: format!("zoom-meeting-v1-{folder_suffix}"),
        folder_suffix,
    }
}

/// A unique, deterministic staging folder per (account, meeting). The readable
/// topic prefix is sanitized; the account-aware suffix prevents collisions
/// between two meetings that share a topic.
pub fn meeting_folder(
    staging_root: &Path,
    account_id: &str,
    meeting_uuid: &str,
    topic: Option<&str>,
) -> PathBuf {
    let identity = meeting_identity(account_id, meeting_uuid);
    let topic_part = safe_meeting_topic(topic);
    staging_root.join(format!("{topic_part}-{}", identity.folder_suffix))
}

fn safe_meeting_topic(topic: Option<&str>) -> String {
    let sanitized =
        zoom_recording_core::manifest::safe_path_part(topic.unwrap_or("Zoom recording"), "meeting");
    // `safe_path_part` permits dots, so a topic such as "../Bad" can contain a
    // literal ".." substring. Collapse repeated dots and trim edge dots so the
    // readable prefix is always a safe, unambiguous single path component.
    let mut cleaned = String::with_capacity(sanitized.len());
    let mut previous_was_dot = false;
    for character in sanitized.chars() {
        if character == '.' {
            if previous_was_dot {
                continue;
            }
            previous_was_dot = true;
        } else {
            previous_was_dot = false;
        }
        cleaned.push(character);
    }
    let cleaned = cleaned.trim_matches('.');
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        "meeting".to_owned()
    } else {
        cleaned.to_owned()
    }
}

/// Deterministic staging paths for one Zoom recording file. The final path is
/// the completed, integrity-checked file; the part path is the resumable
/// download target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagingPaths {
    pub final_path: PathBuf,
    pub part_path: PathBuf,
}

pub fn staging_paths(
    staging_root: &Path,
    account_id: &str,
    meeting_uuid: &str,
    topic: Option<&str>,
    zoom_file_id: &str,
    file_type: Option<&str>,
    file_extension: Option<&str>,
) -> StagingPaths {
    let folder = meeting_folder(staging_root, account_id, meeting_uuid, topic);
    // Use the exact same extension computation as the manifest asset name so
    // the staged file and the destination file agree when Zoom omits
    // `file_extension` but supplies a known `file_type`.
    let extension = core_asset_extension_from_parts(file_type, file_extension);
    let file_name = format!(
        "{}.{}",
        zoom_recording_core::manifest::safe_path_part(zoom_file_id, "file"),
        extension
    );
    let final_path = folder.join(&file_name);
    let part_path = final_path.with_file_name(format!("{file_name}.part"));
    StagingPaths {
        final_path,
        part_path,
    }
}

/// Maps a Zoom recording file to the core asset kind. The mapping is
/// intentionally conservative; unknown types stay `other` rather than being
/// misclassified.
pub fn core_asset_kind(file: &RecordingFileInfo) -> &'static str {
    let file_type = file
        .file_type
        .as_deref()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let extension = file
        .file_extension
        .as_deref()
        .unwrap_or_default()
        .to_ascii_lowercase();
    // Zoom's `file_type` is authoritative. The extension is only a fallback
    // for providers that omit or invent the type, so a TRANSCRIPT recording
    // with a VTT extension stays a transcript rather than a caption.
    match file_type.as_str() {
        "mp4" | "mov" | "m4v" | "webm" | "mkv" | "avi" => "video",
        "m4a" | "mp3" | "wav" | "aac" | "ogg" => "audio",
        "chat" | "csv" => "chat",
        "cc" | "vtt" | "srt" => "caption",
        "transcript" | "txt" => "transcript",
        _ => match extension.as_str() {
            "mp4" | "mov" | "m4v" | "webm" | "mkv" | "avi" => "video",
            "m4a" | "mp3" | "wav" | "aac" | "ogg" => "audio",
            "csv" => "chat",
            "vtt" | "srt" => "caption",
            "txt" => "transcript",
            _ => "other",
        },
    }
}

/// A safe file extension for the staging file and the core manifest record.
pub fn core_asset_extension(file: &RecordingFileInfo) -> String {
    core_asset_extension_from_parts(file.file_type.as_deref(), file.file_extension.as_deref())
}

fn core_asset_extension_from_parts(file_type: Option<&str>, extension: Option<&str>) -> String {
    let extension = extension
        .map(|value| value.trim_start_matches('.').to_ascii_lowercase())
        .filter(|value| !value.is_empty());
    let derived = extension.or_else(|| match file_type.map(str::to_ascii_lowercase).as_deref() {
        Some("mp4") => Some("mp4".to_owned()),
        Some("m4a") => Some("m4a".to_owned()),
        Some("chat") => Some("txt".to_owned()),
        Some("csv") => Some("csv".to_owned()),
        Some("transcript" | "cc" | "vtt" | "srt") => Some("vtt".to_owned()),
        Some("txt") => Some("txt".to_owned()),
        Some("mov") => Some("mov".to_owned()),
        Some("mp3") => Some("mp3".to_owned()),
        _ => None,
    });
    zoom_recording_core::manifest::safe_path_part(derived.as_deref().unwrap_or("bin"), "bin")
}

/// A safe, human-readable staging file name. The core manifest uses the asset
/// ID for the destination media name; this name is for local diagnostics.
pub fn staging_file_name(file: &RecordingFileInfo) -> String {
    format!(
        "{}.{}",
        zoom_recording_core::manifest::safe_path_part(&file.zoom_file_id, "file"),
        core_asset_extension(file)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file() -> RecordingFileInfo {
        RecordingFileInfo {
            zoom_file_id: "file-1".into(),
            meeting_uuid: "meeting/uuid//one".into(),
            file_type: Some("MP4".into()),
            file_extension: Some("MP4".into()),
            file_size: Some(4096),
            recording_start: None,
            recording_end: None,
            recording_type: Some("shared_screen".into()),
            status: Some("completed".into()),
            download_url: Some("https://zoom.example/file".into()),
        }
    }

    #[test]
    fn asset_identity_is_stable_and_account_aware() {
        let first = asset_identity("account-1", "meeting-1", "file-1", "abc123");
        let second = asset_identity("account-1", "meeting-1", "file-1", "abc123");
        assert_eq!(first, second);
        assert_eq!(first.fingerprint.len(), 64);
        assert!(first.asset_id.starts_with("zoom-v1-"));

        let other_account = asset_identity("account-2", "meeting-1", "file-1", "abc123");
        assert_ne!(first.fingerprint, other_account.fingerprint);
        assert_ne!(first.asset_id, other_account.asset_id);

        let changed_content = asset_identity("account-1", "meeting-1", "file-1", "def456");
        assert_ne!(first.fingerprint, changed_content.fingerprint);
        assert_ne!(first.asset_id, changed_content.asset_id);
    }

    #[test]
    fn core_asset_fingerprint_includes_account_id() {
        // Acceptance-critical: the core asset fingerprint must include the Zoom
        // account ID alongside meeting UUID, recording file ID, and SHA-256 so
        // two accounts cannot collide on a shared destination.
        let first = asset_identity("account-1", "meeting-1", "file-1", "sha-abc");
        let same = asset_identity("account-1", "meeting-1", "file-1", "sha-abc");
        let other_account = asset_identity("account-2", "meeting-1", "file-1", "sha-abc");
        let other_meeting = asset_identity("account-1", "meeting-2", "file-1", "sha-abc");
        let other_file = asset_identity("account-1", "meeting-1", "file-2", "sha-abc");
        let other_content = asset_identity("account-1", "meeting-1", "file-1", "sha-def");

        assert_eq!(first, same);
        assert_eq!(first.fingerprint.len(), 64);
        assert!(first.asset_id.ends_with(&first.fingerprint));
        assert_ne!(first.fingerprint, other_account.fingerprint);
        assert_ne!(first.fingerprint, other_meeting.fingerprint);
        assert_ne!(first.fingerprint, other_file.fingerprint);
        assert_ne!(first.fingerprint, other_content.fingerprint);
        assert_ne!(first.fingerprint, "sha-abc");
    }

    #[test]
    fn meeting_folder_is_deterministic_and_collision_free() {
        let root = Path::new("/tmp/staging");
        let first = meeting_folder(root, "account-1", "meeting-1", Some("Weekly sync"));
        let second = meeting_folder(root, "account-1", "meeting-1", Some("Weekly sync"));
        assert_eq!(first, second);

        let other_meeting = meeting_folder(root, "account-1", "meeting-2", Some("Weekly sync"));
        assert_ne!(first, other_meeting);

        let other_account = meeting_folder(root, "account-2", "meeting-1", Some("Weekly sync"));
        assert_ne!(first, other_account);

        let unsafe_topic = meeting_folder(root, "account-1", "meeting-3", Some("../Bad: topic?"));
        assert!(!unsafe_topic.to_string_lossy().contains(".."));
        assert!(!unsafe_topic.to_string_lossy().contains(':'));
    }

    #[test]
    fn staging_paths_are_inside_the_meeting_folder() {
        let root = Path::new("/tmp/staging");
        let paths = staging_paths(
            root,
            "account-1",
            "meeting/uuid//one",
            Some("Weekly sync"),
            "file-1",
            Some("MP4"),
            Some("MP4"),
        );
        assert_eq!(
            paths.final_path.extension().and_then(|v| v.to_str()),
            Some("mp4")
        );
        assert_eq!(
            paths.part_path.to_string_lossy(),
            format!("{}.part", paths.final_path.to_string_lossy())
        );
        assert!(paths.final_path.starts_with(root));
        assert!(paths.part_path.starts_with(root));
    }

    #[test]
    fn staging_extension_matches_the_asset_name_when_extension_is_missing() {
        let root = Path::new("/tmp/staging");
        let mut file = file();
        file.file_extension = None;
        let paths = staging_paths(
            root,
            "account-1",
            "meeting-1",
            Some("Weekly sync"),
            &file.zoom_file_id,
            file.file_type.as_deref(),
            file.file_extension.as_deref(),
        );
        let expected = staging_file_name(&file);
        assert_eq!(
            paths.final_path.file_name().and_then(|v| v.to_str()),
            Some(expected.as_str())
        );
        assert_eq!(
            paths.final_path.extension().and_then(|v| v.to_str()),
            Some("mp4")
        );
    }

    #[test]
    fn classifies_known_zoom_file_types() {
        assert_eq!(core_asset_kind(&file()), "video");
        let mut audio = file();
        audio.file_type = Some("M4A".into());
        audio.file_extension = Some("M4A".into());
        assert_eq!(core_asset_kind(&audio), "audio");
        let mut chat = file();
        chat.file_type = Some("CHAT".into());
        chat.file_extension = Some("TXT".into());
        assert_eq!(core_asset_kind(&chat), "chat");
        let mut transcript = file();
        transcript.file_type = Some("TRANSCRIPT".into());
        transcript.file_extension = Some("VTT".into());
        assert_eq!(core_asset_kind(&transcript), "transcript");
        assert_eq!(core_asset_extension(&transcript), "vtt");
        let mut cc = file();
        cc.file_type = Some("CC".into());
        cc.file_extension = Some("VTT".into());
        assert_eq!(core_asset_kind(&cc), "caption");
        let mut chat_without_extension = file();
        chat_without_extension.file_type = Some("CHAT".into());
        chat_without_extension.file_extension = None;
        assert_eq!(core_asset_kind(&chat_without_extension), "chat");
        assert_eq!(core_asset_extension(&chat_without_extension), "txt");
        let mut other = file();
        other.file_type = Some("WEIRD".into());
        other.file_extension = Some("xyz".into());
        assert_eq!(core_asset_kind(&other), "other");
    }

    #[test]
    fn extension_fallback_classifies_only_when_file_type_is_unknown() {
        let mut vtt = file();
        vtt.file_type = Some("WEIRD".into());
        vtt.file_extension = Some("VTT".into());
        assert_eq!(core_asset_kind(&vtt), "caption");
        let mut txt = file();
        txt.file_type = Some("WEIRD".into());
        txt.file_extension = Some("TXT".into());
        assert_eq!(core_asset_kind(&txt), "transcript");
        let mut csv = file();
        csv.file_type = Some("WEIRD".into());
        csv.file_extension = Some("CSV".into());
        assert_eq!(core_asset_kind(&csv), "chat");
    }
}
