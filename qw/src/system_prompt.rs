//! Project/global system prompt discovery and assembly.

use std::path::{Path, PathBuf};

const DEFAULT_PROMPT: &str = "You are a coding assistant running inside qw, a minimal terminal coding agent harness. Help the user inspect files, run commands, and modify code.";

pub fn discover(cwd: &Path, data_dir: &Path) -> Option<(PathBuf, String)> {
    find_prompt(cwd, data_dir, "SYSTEM.md")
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

pub fn with_preamble(preamble: &str, prompt: &str) -> String {
    if prompt.is_empty() {
        preamble.to_owned()
    } else {
        format!("{preamble}\n\n{prompt}")
    }
}

pub fn build(cwd: &Path, data_dir: &Path) -> String {
    let mut prompt = discover(cwd, data_dir)
        .map(|(_, content)| content.trim().to_owned())
        .unwrap_or_else(|| DEFAULT_PROMPT.to_owned());
    prompt.push_str("\n\n<cwd>\n");
    prompt.push_str(&cwd.to_string_lossy().replace('\\', "/"));
    prompt.push_str("\n</cwd>");
    prompt
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovers_project_before_global() {
        let directory = tempfile::tempdir().unwrap();
        let cwd = directory.path().join("project");
        let data = directory.path().join("data");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join("SYSTEM.md"), "global system").unwrap();
        std::fs::write(cwd.join("SYSTEM.md"), "project system").unwrap();

        assert_eq!(discover(&cwd, &data).unwrap().1, "project system");
        let prompt = build(&cwd, &data);
        assert!(prompt.starts_with("project system"));
        assert!(!prompt.contains("global system"));
        assert!(prompt.contains("<cwd>"));
    }

    #[test]
    fn ignores_append_system() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("APPEND_SYSTEM.md"), "append rules").unwrap();
        let prompt = build(directory.path(), directory.path());
        assert!(!prompt.contains("append rules"));
    }

    #[test]
    fn preamble_is_the_first_line() {
        let prompt = with_preamble("you are the root orchestrator", "base");
        assert_eq!(prompt, "you are the root orchestrator\n\nbase");
        assert_eq!(with_preamble("only", ""), "only");
    }

    #[test]
    fn falls_back_to_the_builtin_prompt() {
        let directory = tempfile::tempdir().unwrap();
        let prompt = build(directory.path(), directory.path());
        assert!(prompt.contains("minimal terminal coding agent"));
    }
}
