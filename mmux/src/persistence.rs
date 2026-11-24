//! Durable state for the single mmux session: projects, layout trees, pane
//! definitions, and the active project. Processes are not serialized, so a
//! restore starts fresh panes from these definitions; resolved `--session-id`
//! values let programs that support them resume.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::config::PaneConfig;
use crate::fsutil::write_atomic;

const VERSION: u32 = 1;
const SESSION_FILE: &str = "session.json";

/// The on-disk description of one project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectRecord {
    pub id: Uuid,
    pub name: String,
    pub cwd: String,
    pub layout: LayoutConfig,
}

/// A persisted layout tree. `Leaf` carries the pane definition; splits carry
/// geometry as a percentage of the first child.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum LayoutConfig {
    /// A project with no open panes.
    Empty,
    Leaf {
        pane: PaneConfig,
    },
    Split {
        axis: AxisConfig,
        /// Percentage allocated to `first`, 10..=90.
        ratio: u16,
        first: Box<LayoutConfig>,
        second: Box<LayoutConfig>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AxisConfig {
    /// Children are stacked top and bottom.
    Horizontal,
    /// Children are placed left and right.
    Vertical,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SessionFile {
    version: u32,
    #[serde(default)]
    active: Option<Uuid>,
    #[serde(default)]
    projects: Vec<ProjectRecord>,
}

/// `$XDG_STATE_HOME/mmux`.
pub fn default_state_dir() -> Option<PathBuf> {
    directories::ProjectDirs::from("", "", "mmux")
        .and_then(|dirs| dirs.state_dir().map(Path::to_owned))
}

pub fn session_path(state_dir: &Path) -> PathBuf {
    state_dir.join(SESSION_FILE)
}

/// Loads the persisted session. A missing file is an empty session; a damaged
/// file is an error so the caller can refuse to overwrite it.
pub fn load(state_dir: &Path) -> Result<Option<SessionRecord>> {
    let path = session_path(state_dir);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err).with_context(|| format!("reading {}", path.display())),
    };
    let file: SessionFile =
        serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    if file.version != VERSION {
        bail!(
            "unsupported session version {} in {} (expected {VERSION})",
            file.version,
            path.display()
        );
    }
    let mut seen = HashSet::new();
    for project in &file.projects {
        if !seen.insert(project.id) {
            bail!("duplicate project id {} in {}", project.id, path.display());
        }
        validate_layout(&project.layout)?;
    }
    Ok(Some(SessionRecord {
        active: file.active,
        projects: file.projects,
    }))
}

#[derive(Debug, Clone, Default)]
pub struct SessionRecord {
    pub active: Option<Uuid>,
    pub projects: Vec<ProjectRecord>,
}

pub fn save(state_dir: &Path, record: &SessionRecord) -> Result<()> {
    let file = SessionFile {
        version: VERSION,
        active: record.active,
        projects: record.projects.clone(),
    };
    let bytes = serde_json::to_vec_pretty(&file).context("serializing session")?;
    write_atomic(&session_path(state_dir), &bytes)
}

/// Copies a project record aside. The caller removes it from the session.
pub fn archive(state_dir: &Path, project: &ProjectRecord) -> Result<()> {
    let dir = archive_dir(state_dir, project.id);
    let bytes = serde_json::to_vec_pretty(project).context("serializing archived project")?;
    write_atomic(&dir.join("project.json"), &bytes)
}

pub fn archive_dir(state_dir: &Path, id: Uuid) -> PathBuf {
    state_dir.join("archive").join(id.to_string())
}

/// Reads archived project records. The directories are the source of truth;
/// entries that are not this format are left alone and skipped.
pub fn load_archive(state_dir: &Path) -> Result<Vec<ProjectRecord>> {
    let root = state_dir.join("archive");
    let entries = match fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err).with_context(|| format!("reading {}", root.display())),
    };
    let mut projects = Vec::new();
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let Some(id) = entry
            .file_name()
            .to_str()
            .and_then(|name| Uuid::parse_str(name).ok())
        else {
            continue;
        };
        let path = entry.path().join("project.json");
        let Ok(bytes) = fs::read(&path) else {
            continue;
        };
        let Ok(project) = serde_json::from_slice::<ProjectRecord>(&bytes) else {
            continue;
        };
        if project.id != id || validate_layout(&project.layout).is_err() {
            continue;
        }
        projects.push(project);
    }
    projects.sort_by(|left, right| left.name.cmp(&right.name).then(left.id.cmp(&right.id)));
    Ok(projects)
}

pub fn delete_archived(state_dir: &Path, id: Uuid) -> Result<()> {
    let dir = archive_dir(state_dir, id);
    match fs::remove_dir_all(&dir) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).with_context(|| format!("removing {}", dir.display())),
    }
}

fn validate_layout(layout: &LayoutConfig) -> Result<()> {
    match layout {
        LayoutConfig::Empty | LayoutConfig::Leaf { .. } => Ok(()),
        LayoutConfig::Split {
            ratio,
            first,
            second,
            ..
        } => {
            if !(10..=90).contains(ratio) {
                bail!("layout split ratio must be between 10 and 90");
            }
            validate_layout(first)?;
            validate_layout(second)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::PaneConfig;
    use std::collections::BTreeMap;

    fn record() -> ProjectRecord {
        ProjectRecord {
            id: Uuid::new_v4(),
            name: "api".into(),
            cwd: "/tmp/api".into(),
            layout: LayoutConfig::Split {
                axis: AxisConfig::Vertical,
                ratio: 50,
                first: Box::new(LayoutConfig::Leaf {
                    pane: PaneConfig {
                        command: vec!["pi".into()],
                        env: Default::default(),
                        integration: Some("pi".into()),
                        metadata: BTreeMap::from([("session_id".into(), "01a1e1ab".into())]),
                    },
                }),
                second: Box::new(LayoutConfig::Leaf {
                    pane: PaneConfig::default(),
                }),
            },
        }
    }

    #[test]
    fn missing_session_is_none() {
        let dir = tempfile::TempDir::new().unwrap();
        assert!(load(dir.path()).unwrap().is_none());
    }

    #[test]
    fn round_trips_the_session() {
        let dir = tempfile::TempDir::new().unwrap();
        let project = record();
        let record = SessionRecord {
            active: Some(project.id),
            projects: vec![project.clone()],
        };
        save(dir.path(), &record).unwrap();
        let loaded = load(dir.path()).unwrap().unwrap();
        assert_eq!(loaded.active, Some(project.id));
        assert_eq!(loaded.projects, vec![project]);
    }

    #[test]
    fn corrupt_files_are_errors() {
        let dir = tempfile::TempDir::new().unwrap();
        fs::write(session_path(dir.path()), "not json").unwrap();
        assert!(load(dir.path()).is_err());
    }

    #[test]
    fn archives_copy_a_project_aside() {
        let dir = tempfile::TempDir::new().unwrap();
        let project = record();
        archive(dir.path(), &project).unwrap();
        assert!(
            dir.path()
                .join("archive")
                .join(project.id.to_string())
                .join("project.json")
                .is_file()
        );
    }
}
