use std::fs;
use std::io::{self, Write};
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail};

/// Edit prompt text in a temporary Markdown file. The caller is responsible
/// for suspending the terminal UI.
pub fn edit(command: &str, content: &str) -> Result<String> {
    edit_in(command, content, Path::new("."))
}

/// The active workspace can change after startup, and the original private
/// workspace may no longer exist. Don't change the cwd of other threads.
pub(crate) fn edit_in(command: &str, content: &str, cwd: &Path) -> Result<String> {
    let parts = shell_words::split(command).context("invalid editor command")?;
    let (program, arguments) = parts.split_first().context("editor must not be empty")?;

    let directory = tempfile::tempdir().context("failed to create editor temp directory")?;
    let path = directory.path().join("prompt.md");
    fs::write(&path, content).context("failed to write prompt temp file")?;

    println!("Launching external editor: {command}\nqw will resume when the editor exits.\n");
    io::stdout()
        .flush()
        .context("failed to display external editor message")?;
    let status = Command::new(program)
        .current_dir(cwd)
        .args(arguments)
        .arg(&path)
        .status()
        .with_context(|| format!("failed to launch external editor: {command}"))?;
    if !status.success() {
        bail!("external editor exited with {status}; prompt unchanged");
    }

    let edited = fs::read_to_string(&path).context("failed to read edited prompt")?;
    if edited == content {
        return Ok(edited);
    }
    Ok(clean_edited_text(&edited).to_owned())
}

fn clean_edited_text(text: &str) -> &str {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    text.strip_suffix("\r\n")
        .or_else(|| text.strip_suffix('\n'))
        .unwrap_or(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removes_bom_and_one_final_newline() {
        assert_eq!(clean_edited_text("\u{feff}hello\n"), "hello");
        assert_eq!(clean_edited_text("hello\n\n"), "hello\n");
        assert_eq!(clean_edited_text("hello\r\n"), "hello");
    }

    #[cfg(unix)]
    #[test]
    fn editor_uses_the_active_workspace() {
        let workspace = tempfile::tempdir().unwrap();
        fs::write(workspace.path().join("draft"), "from workspace").unwrap();
        let text = edit_in(r#"sh -c 'cat draft > "$1"' _"#, "", workspace.path()).unwrap();
        assert_eq!(text, "from workspace");
    }

    #[cfg(unix)]
    #[test]
    fn successful_editor_replaces_content_and_failure_is_an_error() {
        let edited = edit("sh -c 'printf \"edited\\n\" > \"$1\"' _", "original").unwrap();
        assert_eq!(edited, "edited");
        assert!(edit("sh -c 'exit 1'", "original").is_err());
        assert_eq!(edit("true", "original\n").unwrap(), "original\n");
    }
}
