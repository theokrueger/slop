//! Persistent cache of MCP server capabilities, instructions, and tools.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::client::RemoteTool;

const CACHE_VERSION: u8 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedServer {
    #[serde(default)]
    pub version: u8,
    #[serde(default)]
    pub key: String,
    #[serde(default)]
    pub server_name: String,
    #[serde(default)]
    pub protocol_version: String,
    #[serde(default)]
    pub stateless: bool,
    #[serde(default)]
    pub server_info: Option<String>,
    #[serde(default)]
    pub instructions: Option<String>,
    #[serde(default)]
    pub capabilities: Value,
    #[serde(default)]
    pub tools: Vec<RemoteTool>,
    #[serde(default)]
    pub cached_at: u64,
}

// The connection key includes literal headers, environment and OAuth secrets.
// Keep only its fingerprint on disk, using the existing filename prefix.
fn fingerprint(key: &str) -> String {
    format!("{:x}", Sha256::digest(key.as_bytes()))
}

fn cache_path(data_dir: &Path, fingerprint: &str) -> PathBuf {
    data_dir
        .join("cache")
        .join("mcp")
        .join(format!("{}.json", &fingerprint[..16]))
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

pub fn load(data_dir: &Path, key: &str) -> Option<CachedServer> {
    let digest = fingerprint(key);
    let text = std::fs::read_to_string(cache_path(data_dir, &digest)).ok()?;
    let mut entry: CachedServer = serde_json::from_str(&text).ok()?;
    if entry.version != CACHE_VERSION {
        return None;
    }
    if entry.key == key {
        // Migrate existing caches without losing offline tool metadata.
        entry.key = digest.clone();
        let _ = write_entry(data_dir, &entry);
    }
    (entry.key == digest).then_some(entry)
}

pub fn save(data_dir: &Path, mut entry: CachedServer) -> Result<()> {
    entry.key = fingerprint(&entry.key);
    write_entry(data_dir, &entry)
}

fn write_entry(data_dir: &Path, entry: &CachedServer) -> Result<()> {
    let path = cache_path(data_dir, &entry.key);
    let parent = path.parent().context("MCP cache path must have a parent")?;
    std::fs::create_dir_all(parent)
        .with_context(|| format!("failed to create MCP cache directory {}", parent.display()))?;
    let mut buffer = serde_json::to_vec_pretty(entry)?;
    buffer.push(b'\n');
    let mut temporary = tempfile::NamedTempFile::new_in(parent)
        .with_context(|| format!("failed to create temporary file in {}", parent.display()))?;
    temporary
        .write_all(&buffer)
        .and_then(|()| temporary.as_file().sync_all())
        .with_context(|| format!("failed to write {}", path.display()))?;
    temporary
        .persist(&path)
        .map_err(|error| error.error)
        .with_context(|| format!("failed to replace {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn cache_keeps_credentials_out_of_new_and_legacy_entries() {
        let dir = tempfile::tempdir().unwrap();
        let key = "server\u{1f}Authorization=Bearer test-secret";
        let path = cache_path(dir.path(), &fingerprint(key));
        let entry = json!({"version": CACHE_VERSION, "key": key, "instructions": "cached"});
        save(dir.path(), serde_json::from_value(entry.clone()).unwrap()).unwrap();
        for legacy in [false, true] {
            if legacy {
                std::fs::write(&path, entry.to_string()).unwrap();
            }
            let cached = load(dir.path(), key).unwrap();
            assert_eq!(cached.instructions.as_deref(), Some("cached"));
            assert!(
                !std::fs::read_to_string(&path)
                    .unwrap()
                    .contains("test-secret")
            );
        }
    }
}
