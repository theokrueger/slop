//! Project/global system prompt discovery and assembly.

use std::path::{Path, PathBuf};

use crate::providers::ModelChoice;

const DEFAULT_PROMPT: &str = "You are a coding assistant running inside qw, a minimal terminal coding agent harness. Help the user inspect files, run commands, and modify code.";

#[derive(Debug, Default, Clone)]
pub struct PromptFiles {
    pub system: Option<(PathBuf, String)>,
    pub append: Option<(PathBuf, String)>,
}

pub fn discover(cwd: &Path, data_dir: &Path) -> PromptFiles {
    PromptFiles {
        system: find_prompt(cwd, data_dir, "SYSTEM.md"),
        append: find_prompt(cwd, data_dir, "APPEND_SYSTEM.md"),
    }
}

fn find_prompt(cwd: &Path, data_dir: &Path, name: &str) -> Option<(PathBuf, String)> {
    let candidates = [
        cwd.join(".qw").join(name),
        cwd.join(name),
        data_dir.join(name),
    ];
    candidates.into_iter().find_map(|path| {
        std::fs::read_to_string(&path)
            .ok()
            .map(|content| (path, content))
    })
}

pub fn build(cwd: &Path, data_dir: &Path, model: Option<&ModelChoice>) -> String {
    let files = discover(cwd, data_dir);
    let mut prompt = files
        .system
        .as_ref()
        .map(|(_, content)| content.trim().to_owned())
        .unwrap_or_else(|| DEFAULT_PROMPT.to_owned());
    if let Some((_, addendum)) = &files.append
        && !addendum.trim().is_empty()
    {
        prompt.push_str("\n\n<addendum>\n");
        prompt.push_str(addendum.trim());
        prompt.push_str("\n</addendum>");
    }
    prompt.push_str("\n\n<cwd>\n");
    prompt.push_str(&cwd.to_string_lossy().replace('\\', "/"));
    prompt.push_str("\n</cwd>");
    if let Some(model) = model {
        prompt.push_str("\n\n<model>\n");
        prompt.push_str(&format!(
            "{} (id: {}, provider: {})",
            model.name, model.id, model.provider
        ));
        prompt.push_str("\n</model>");
    }
    prompt
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovers_project_then_global_and_builds_addendum() {
        let directory = tempfile::tempdir().unwrap();
        let cwd = directory.path().join("project");
        let data = directory.path().join("data");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join("SYSTEM.md"), "global system").unwrap();
        std::fs::write(cwd.join("SYSTEM.md"), "project system").unwrap();
        std::fs::write(cwd.join("APPEND_SYSTEM.md"), "append rules").unwrap();

        let files = discover(&cwd, &data);
        assert_eq!(files.system.unwrap().1, "project system");
        assert_eq!(files.append.unwrap().1, "append rules");
        let prompt = build(&cwd, &data, None);
        assert!(prompt.contains("project system"));
        assert!(prompt.contains("<addendum>\nappend rules\n</addendum>"));
        assert!(prompt.contains("<cwd>"));
    }

    #[test]
    fn falls_back_to_the_builtin_prompt() {
        let directory = tempfile::tempdir().unwrap();
        let prompt = build(directory.path(), directory.path(), None);
        assert!(prompt.contains("minimal terminal coding agent"));
    }
}
