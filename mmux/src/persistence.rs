//! Durable state for the single mmux session.
//!
//! The session is a list of projects, each with a layout tree and pane
//! definitions, plus the active project. Running processes cannot be
//! serialized: restoring a project starts fresh panes from these definitions.
//! Pane definitions may carry resolved `--session-id` values, so programs that
//! accept a stable session ID can resume after a restart.

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::config::PaneConfig;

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
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            if let Some(record) = migrate_legacy_web_state(state_dir) {
                save(state_dir, &record)?;
                return Ok(Some(record));
            }
            return Ok(None);
        }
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

// ---------------------------------------------------------------------------
// Migration from the previous web multiplexer
//
// The old state is `projects/index.json` plus one `project.json` per project
// with four fixed slots. It is read once, converted to layout trees, and
// written as `session.json`; the old directory is left untouched.
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct LegacyIndex {
    version: u32,
    projects: Vec<Uuid>,
}

#[derive(Debug, Deserialize)]
struct LegacyProject {
    version: u32,
    id: Uuid,
    name: String,
    cwd: String,
    #[serde(default)]
    panes: Vec<LegacyPane>,
}

#[derive(Debug, Deserialize)]
struct LegacyPane {
    #[serde(default)]
    slot: String,
    #[serde(default)]
    command: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
}

fn migrate_legacy_web_state(state_dir: &Path) -> Option<SessionRecord> {
    let index_path = state_dir.join("projects").join("index.json");
    let index: LegacyIndex = fs::read(&index_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<LegacyIndex>(&bytes).ok())?;
    if index.version != 1 {
        tracing::warn!(
            path = %index_path.display(),
            version = index.version,
            "not migrating unsupported legacy project index"
        );
        return None;
    }

    let mut projects = Vec::new();
    for id in index.projects {
        let path = state_dir
            .join("projects")
            .join(id.to_string())
            .join("project.json");
        let project: LegacyProject = match fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<LegacyProject>(&bytes).ok())
        {
            Some(project) if project.id == id && project.version == 1 => project,
            Some(_) => {
                tracing::warn!(path = %path.display(), "legacy project id or version mismatch");
                continue;
            }
            None => {
                tracing::warn!(path = %path.display(), "could not read legacy project");
                continue;
            }
        };
        projects.push(ProjectRecord {
            id: project.id,
            name: project.name,
            cwd: project.cwd,
            layout: legacy_layout(project.panes),
        });
    }
    if projects.is_empty() {
        return None;
    }
    tracing::info!(
        projects = projects.len(),
        state = %state_dir.display(),
        "migrated projects from the previous mmux"
    );
    Some(SessionRecord {
        active: projects.first().map(|project| project.id),
        projects,
    })
}

fn legacy_layout(panes: Vec<LegacyPane>) -> LayoutConfig {
    let mut top_left = None;
    let mut top_right = None;
    let mut bottom_left = None;
    let mut bottom_right = None;
    for pane in panes {
        let config = PaneConfig {
            command: pane.command,
            env: pane.env,
        };
        match pane.slot.as_str() {
            "top-left" => top_left = Some(config),
            "top-right" => top_right = Some(config),
            "bottom-left" => bottom_left = Some(config),
            "bottom-right" => bottom_right = Some(config),
            other => tracing::warn!(slot = other, "ignoring unknown legacy pane slot"),
        }
    }
    let left = legacy_column(top_left, bottom_left);
    let right = legacy_column(top_right, bottom_right);
    match (left, right) {
        (Some(first), Some(second)) => LayoutConfig::Split {
            axis: AxisConfig::Vertical,
            ratio: 50,
            first: Box::new(first),
            second: Box::new(second),
        },
        (Some(only), None) | (None, Some(only)) => only,
        (None, None) => LayoutConfig::Empty,
    }
}

fn legacy_column(top: Option<PaneConfig>, bottom: Option<PaneConfig>) -> Option<LayoutConfig> {
    match (top, bottom) {
        (Some(first), Some(second)) => Some(LayoutConfig::Split {
            axis: AxisConfig::Horizontal,
            ratio: 50,
            first: Box::new(LayoutConfig::Leaf { pane: first }),
            second: Box::new(LayoutConfig::Leaf { pane: second }),
        }),
        (Some(pane), None) | (None, Some(pane)) => Some(LayoutConfig::Leaf { pane }),
        (None, None) => None,
    }
}

pub fn save(state_dir: &Path, record: &SessionRecord) -> Result<()> {
    create_private_dir(state_dir)?;
    let file = SessionFile {
        version: VERSION,
        active: record.active,
        projects: record.projects.clone(),
    };
    let bytes = serde_json::to_vec_pretty(&file).context("serializing session")?;
    write_atomic(&session_path(state_dir), &bytes)
}

/// Copies a closed project's record aside. The live session is not changed by
/// this; callers remove the project from the session separately.
pub fn archive(state_dir: &Path, project: &ProjectRecord) -> Result<()> {
    let dir = archive_dir(state_dir, project.id);
    create_private_dir(&dir)?;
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
            // Old web archives use a different schema.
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

fn create_private_dir(path: &Path) -> Result<()> {
    fs::create_dir_all(path).with_context(|| format!("creating {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("setting permissions on {}", path.display()))?;
    }
    Ok(())
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().context("path has no parent directory")?;
    create_private_dir(parent)?;
    let temporary = path.with_extension("json.tmp");
    let mut options = OpenOptions::new();
    options.create(true).truncate(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&temporary)
        .with_context(|| format!("opening {}", temporary.display()))?;
    file.write_all(bytes)
        .with_context(|| format!("writing {}", temporary.display()))?;
    file.sync_all()
        .with_context(|| format!("syncing {}", temporary.display()))?;
    fs::rename(&temporary, path).with_context(|| format!("replacing {}", path.display()))?;
    #[cfg(unix)]
    if let Some(parent) = path.parent() {
        let _ = fs::File::open(parent).and_then(|dir| dir.sync_all());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::PaneConfig;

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
                    },
                }),
                second: Box::new(LayoutConfig::Leaf {
                    pane: PaneConfig::shell(),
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
    fn migrates_the_previous_web_project_state() {
        let dir = tempfile::TempDir::new().unwrap();
        let projects = dir.path().join("projects");
        let id = Uuid::new_v4();
        std::fs::create_dir_all(projects.join(id.to_string())).unwrap();
        std::fs::write(
            projects.join("index.json"),
            serde_json::json!({ "version": 1, "projects": [id] }).to_string(),
        )
        .unwrap();
        std::fs::write(
            projects.join(id.to_string()).join("project.json"),
            serde_json::json!({
                "version": 1,
                "id": id,
                "name": "api",
                "cwd": "/tmp/api",
                "panes": [
                    { "slot": "top-left", "command": ["pi"] },
                    { "slot": "bottom-left", "command": [] }
                ]
            })
            .to_string(),
        )
        .unwrap();

        let record = load(dir.path()).unwrap().expect("legacy state migrates");
        assert_eq!(record.projects.len(), 1);
        assert_eq!(record.projects[0].name, "api");
        assert_eq!(record.projects[0].id, id);
        match &record.projects[0].layout {
            LayoutConfig::Split { axis, first, .. } => {
                assert_eq!(*axis, AxisConfig::Horizontal);
                assert!(matches!(
                    first.as_ref(),
                    LayoutConfig::Leaf { pane } if pane.command == vec!["pi"]
                ));
            }
            other => panic!("unexpected layout: {other:?}"),
        }
        assert!(session_path(dir.path()).is_file());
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
