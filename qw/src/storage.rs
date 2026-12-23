//! Reads used by settings and credential stores before a read-modify-write.

use std::io::ErrorKind;
use std::path::Path;

use anyhow::{Context, Result};
use serde::de::DeserializeOwned;

/// Only absence permits creating a new file. In particular, invalid UTF-8
/// and permission errors must not cause an existing store to be overwritten.
pub(crate) fn read_optional(path: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        // A dangling link is an existing store entry, not permission to
        // replace it with a new empty store during a read-modify-write.
        Err(error)
            if error.kind() == ErrorKind::NotFound
                && std::fs::symlink_metadata(path)
                    .is_err_and(|error| error.kind() == ErrorKind::NotFound) =>
        {
            Ok(None)
        }
        Err(error) => Err(error).with_context(|| format!("failed to read {}", path.display())),
    }
}

pub(crate) fn read_json_or_default<T: DeserializeOwned + Default>(path: &Path) -> Result<T> {
    let Some(text) = read_optional(path)? else {
        return Ok(T::default());
    };
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    serde_json::from_str(text).with_context(|| format!("failed to parse {}", path.display()))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn missing_target_does_not_make_a_linked_store_absent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        assert!(read_optional(&path).unwrap().is_none());
        std::os::unix::fs::symlink("offline.json", &path).unwrap();
        assert!(read_optional(&path).is_err());
        std::fs::write(dir.path().join("offline.json"), "{}").unwrap();
        assert_eq!(read_optional(&path).unwrap().as_deref(), Some("{}"));
    }
}
