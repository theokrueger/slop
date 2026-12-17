//! Filesystem helpers shared by the daemon and session persistence.

use std::fs::{self, DirBuilder, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use uuid::Uuid;

/// Expands a leading `~` without converting the path to UTF-8.
pub fn expand_tilde(path: &Path) -> PathBuf {
    if let Ok(suffix) = path.strip_prefix("~")
        && let Some(dirs) = directories::BaseDirs::new()
    {
        if suffix.as_os_str().is_empty() {
            dirs.home_dir().to_owned()
        } else {
            dirs.home_dir().join(suffix)
        }
    } else {
        path.to_owned()
    }
}

/// Writes through a unique temporary file, fsyncs, then renames into place.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().context("path has no parent directory")?;
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent)
        .with_context(|| format!("creating {}", parent.display()))?;

    let temporary = parent.join(format!(".mmux-tmp-{}", Uuid::new_v4()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)
        .with_context(|| format!("creating {}", temporary.display()))?;
    let result = (|| {
        file.write_all(bytes)
            .with_context(|| format!("writing {}", temporary.display()))?;
        file.sync_all()
            .with_context(|| format!("syncing {}", temporary.display()))?;
        drop(file);
        fs::rename(&temporary, path).with_context(|| format!("replacing {}", path.display()))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    } else {
        let _ = fs::File::open(parent).and_then(|dir| dir.sync_all());
    }
    result
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn tilde_expansion_preserves_non_utf8_paths() {
        let suffix = OsStr::from_bytes(b"test-\xff");
        let path = Path::new("~").join(suffix);
        let home = directories::BaseDirs::new().unwrap();
        assert_eq!(expand_tilde(&path), home.home_dir().join(suffix));
        assert_eq!(expand_tilde(Path::new(suffix)), Path::new(suffix));
        assert_eq!(expand_tilde(Path::new("~someone")), Path::new("~someone"));
    }

    #[test]
    fn atomic_write_preserves_existing_directory_permissions() {
        let dir = tempfile::TempDir::new().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o750)).unwrap();
        let path = dir.path().join("state.json");
        write_atomic(&path, b"first").unwrap();
        write_atomic(&path, b"second").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"second");
        assert_eq!(
            fs::metadata(dir.path()).unwrap().permissions().mode() & 0o777,
            0o750
        );
        assert_eq!(fs::metadata(path).unwrap().permissions().mode() & 0o077, 0);
    }

    #[test]
    fn atomic_write_cleans_up_after_failed_rename() {
        let dir = tempfile::TempDir::new().unwrap();
        let target = dir.path().join("target");
        fs::create_dir(&target).unwrap();
        assert!(write_atomic(&target, b"not a directory").is_err());
        let entries = fs::read_dir(dir.path())
            .unwrap()
            .collect::<std::io::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path(), target);
    }
}
