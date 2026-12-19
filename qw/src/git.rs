//! Minimal git metadata for the status bar.

use std::path::{Path, PathBuf};

/// Branch checked out for `directory`, or the short commit hash when HEAD is
/// detached. `None` when `directory` is not inside a repository.
pub fn branch(directory: &Path) -> Option<String> {
    let head = std::fs::read_to_string(git_dir(directory)?.join("HEAD")).ok()?;
    parse_head(head.trim())
}

/// Resolve the git directory governing `directory` by walking up to the first
/// `.git` entry. Worktrees and submodules use a `.git` file holding
/// `gitdir: <path>`.
fn git_dir(directory: &Path) -> Option<PathBuf> {
    let start = if directory.is_absolute() {
        directory.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(directory)
    };
    for candidate in start.ancestors() {
        let dot_git = candidate.join(".git");
        let Ok(metadata) = std::fs::metadata(&dot_git) else {
            continue;
        };
        if metadata.is_dir() {
            return Some(dot_git);
        }
        // A `.git` file points at the real directory, relative to its own.
        let contents = std::fs::read_to_string(&dot_git).ok()?;
        let target = contents.trim().strip_prefix("gitdir:")?.trim();
        let target = Path::new(target);
        return Some(if target.is_absolute() {
            target.to_path_buf()
        } else {
            candidate.join(target)
        });
    }
    None
}

/// `ref: refs/heads/topic` is a branch; anything else is a detached hash.
fn parse_head(head: &str) -> Option<String> {
    if let Some(reference) = head.strip_prefix("ref:") {
        let reference = reference.trim();
        ref_name(reference).map(str::to_owned)
    } else if head.len() >= 7 && head.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        Some(head[..7].to_owned())
    } else {
        None
    }
}

/// Branch refs live under `refs/heads/`; the name keeps its slashes, so
/// `refs/heads/feature/x` displays as `feature/x`. Other refs display as-is.
fn ref_name(reference: &str) -> Option<&str> {
    let name = reference.strip_prefix("refs/heads/").unwrap_or(reference);
    (!name.is_empty()).then_some(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_branch_name() {
        assert_eq!(parse_head("ref: refs/heads/main").as_deref(), Some("main"));
        assert_eq!(
            parse_head("ref: refs/heads/feature/nested").as_deref(),
            Some("feature/nested")
        );
    }

    #[test]
    fn reads_a_detached_head_as_a_short_hash() {
        assert_eq!(
            parse_head("1ffee7420b6e5b1c8e5c1a7f7f0e5d1e2c3b4a59").as_deref(),
            Some("1ffee74")
        );
    }

    #[test]
    fn ignores_unreadable_head_contents() {
        assert_eq!(parse_head(""), None);
        assert_eq!(parse_head("garbage"), None);
    }

    #[test]
    fn finds_the_repository_from_a_subdirectory() {
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::write(repo.join(".git").join("HEAD"), "ref: refs/heads/topic\n").unwrap();
        let nested = repo.join("src").join("deep");
        std::fs::create_dir_all(&nested).unwrap();

        assert_eq!(branch(&nested).as_deref(), Some("topic"));
    }

    #[test]
    fn follows_a_gitdir_file_for_worktrees() {
        let root = tempfile::tempdir().unwrap();
        let real = root.path().join("real");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(real.join("HEAD"), "ref: refs/heads/worktree\n").unwrap();
        let checkout = root.path().join("checkout");
        std::fs::create_dir_all(&checkout).unwrap();
        std::fs::write(checkout.join(".git"), "gitdir: ../real\n").unwrap();

        assert_eq!(branch(&checkout).as_deref(), Some("worktree"));
    }

    #[test]
    fn reports_nothing_outside_a_repository() {
        let root = tempfile::tempdir().unwrap();
        // Ancestors of the temp directory might hold a repository, so only
        // assert that a directory without `.git` anywhere above resolves to
        // the same answer as walking up manually.
        let expected = root
            .path()
            .ancestors()
            .any(|ancestor| ancestor.join(".git").exists());
        assert_eq!(branch(root.path()).is_some(), expected);
    }
}
