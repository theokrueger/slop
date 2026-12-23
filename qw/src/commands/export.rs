use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crate::app::App;
use crate::chat::{ChatItem, Timing};

use super::Command;

#[derive(Debug)]
pub struct Export;

impl Command for Export {
    fn name(&self) -> &'static str {
        "export"
    }

    fn description(&self) -> &'static str {
        "Export the session as Markdown"
    }

    fn execute(&self, app: &mut App, _full_text: &str) {
        let markdown = app.session.markdown();
        let path = app.session.export_path_in(&app.provider_data_dir);
        match write_export(&path, &markdown) {
            Ok(path) => app.push_chat(ChatItem::System {
                name: "session".into(),
                params: self.name().into(),
                body: format!("Session exported to {}.", path.display()),
                timing: Timing::new(0, 0),
            }),
            Err(error) => app.push_chat(ChatItem::Error {
                source: "session".into(),
                body: format!("Could not export session: {error}"),
                timing: Timing::new(0, 0),
            }),
        }
    }
}

// Export names have second precision. Publish only a complete file, and
// never replace a previous export when two requests share a timestamp.
fn write_export(path: &Path, markdown: &str) -> io::Result<PathBuf> {
    let directory = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(directory)?;
    let mut temp = tempfile::NamedTempFile::new_in(directory)?;
    temp.write_all(markdown.as_bytes())?;
    temp.as_file().sync_all()?;
    let mut candidate = path.to_owned();
    let mut suffix = 1u64;
    loop {
        match temp.persist_noclobber(&candidate) {
            Ok(_) => return Ok(candidate),
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
                temp = error.file;
                candidate = path.with_extension(format!("{suffix}.md"));
                suffix += 1;
            }
            Err(error) => return Err(error.error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_exports_never_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.md");
        let first = write_export(&path, "first").unwrap();
        let second = write_export(&path, "second").unwrap();
        assert_eq!(std::fs::read_to_string(first).unwrap(), "first");
        assert_eq!(std::fs::read_to_string(second).unwrap(), "second");
    }
}
