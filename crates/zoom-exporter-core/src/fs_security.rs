//! Owner-only permissions for exporter state, staging, and downloaded media.
//!
//! Recording downloads and the SQLite cache are private user data. On Unix the
//! exporter creates its directories as 0700 and files as 0600 instead of
//! relying on the ambient umask, which a desktop session may widen.

use std::path::Path;

use crate::error::Result;

/// Creates a directory tree and makes the leaf owner-only on Unix.
pub fn create_private_dir(path: &Path) -> Result<()> {
    std::fs::create_dir_all(path)?;
    restrict_dir(path)?;
    Ok(())
}

/// Tightens an existing directory to 0700 on Unix. A no-op elsewhere.
pub fn restrict_dir(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

/// Tightens an existing file to 0600 on Unix. A no-op elsewhere.
pub fn restrict_file(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

/// Async variant for download paths that already run on a Tokio runtime.
pub async fn create_private_dir_async(path: &Path) -> Result<()> {
    tokio::fs::create_dir_all(path).await?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).await?;
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn private_directories_and_files_are_owner_only() {
        let temp = tempfile::tempdir().expect("temp dir");
        let dir = temp.path().join("nested/staging");
        create_private_dir(&dir).expect("private dir");
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);

        let file = dir.join("recording.part");
        std::fs::write(&file, b"data").unwrap();
        restrict_file(&file).expect("private file");
        let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}
