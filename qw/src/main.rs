#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::Parser;
use qw::app::{App, project_label};
use qw::config::{Config, InitConfigStatus};
use qw::harness::LiveHarness;
use qw::session::SessionManager;
use qw::theme::Theme;

#[derive(Debug, Parser)]
#[command(name = "qw", version, about = "A minimal terminal coding harness")]
struct Cli {
    /// Create or reset ~/.config/qw/config.toml without starting the TUI
    #[arg(long, conflicts_with_all = ["continue_session", "resume", "session", "session_dir", "no_session"])]
    init_config: bool,

    /// Continue the most recent session for the current directory
    #[arg(short = 'c', long = "continue", conflicts_with_all = ["resume", "session", "no_session"])]
    continue_session: bool,

    /// Pick a saved session to resume
    #[arg(short = 'r', long, conflicts_with_all = ["session", "no_session"])]
    resume: bool,

    /// Open a session by file path or full/partial ID
    #[arg(long, value_name = "PATH|ID", conflicts_with = "no_session")]
    session: Option<String>,

    /// Session storage directory
    #[arg(long, value_name = "DIR", conflicts_with = "no_session")]
    session_dir: Option<PathBuf>,

    /// Do not save this session
    #[arg(long)]
    no_session: bool,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    if cli.init_config {
        let (path, status) = Config::init()?;
        match status {
            InitConfigStatus::Created => {
                println!("Created default configuration at {}", path.display());
            }
            InitConfigStatus::Overwritten => {
                println!("Replaced configuration at {}", path.display());
            }
            InitConfigStatus::AlreadyExists => {
                println!("Configuration already exists at {}", path.display());
            }
        }
        return Ok(());
    }

    let config = Config::load()?;
    let theme = Theme::from(&config);
    let invocation = std::env::current_dir()?;
    let cwd = working_directory(&invocation)?;
    let session_dir = cli.session_dir.as_ref().map(|dir| invocation.join(dir));
    let custom_session_dir = session_dir.as_deref();
    let session = if cli.no_session {
        SessionManager::in_memory(&cwd)
    } else if let Some(target) = cli.session.as_deref() {
        resolve_session(&invocation, &cwd, custom_session_dir, target)?
    } else if cli.continue_session {
        SessionManager::continue_recent(&cwd, custom_session_dir)?
    } else {
        SessionManager::new(&cwd, custom_session_dir, true)
    };
    if cwd != invocation {
        std::env::set_current_dir(&cwd)
            .with_context(|| format!("failed to switch to workspace {}", cwd.display()))?;
    }
    let mut app = App::with_harness(
        project_label(session.cwd()),
        Box::new(LiveHarness::default()),
    );
    app.configure_limits(
        config.general.max_subagents,
        config.general.max_async_processes,
    );
    // Register the default even on resume, so /models can mark it. The
    // session's saved model takes precedence when one is present.
    if let Some(model) = qw::providers::default_model(&qw::providers::default_data_dir()) {
        app.set_configured_model(&model.provider, &model.id);
    }
    app.install_session(session);
    if cli.resume {
        app.open_session_picker(false);
    }
    app.warm_mcp_connections();
    let result = qw::runtime::run(&mut app, &theme, &config.general.editor);
    drop(app); // Cancel workers before tearing down their MCP connections.
    qw::mcp::shutdown();
    result
}

fn resolve_session(
    invocation: &Path,
    cwd: &Path,
    custom_dir: Option<&Path>,
    target: &str,
) -> Result<SessionManager> {
    let path = Path::new(target);
    let absolute = invocation.join(path);
    if absolute.is_file() || path.is_absolute() || path.components().count() > 1 {
        SessionManager::open_with_fallback_cwd(&absolute, custom_dir, cwd)
    } else {
        SessionManager::resolve(cwd, custom_dir, target)
    }
}

fn working_directory(cwd: &Path) -> Result<PathBuf> {
    let home = directories::BaseDirs::new()
        .map(|directories| directories.home_dir().to_owned())
        .or_else(|| std::env::var_os("HOME").map(PathBuf::from));
    if home.as_deref() == Some(cwd) && cwd != Path::new("/") {
        private_workspace(&qw::providers::default_data_dir())
    } else {
        Ok(cwd.to_owned())
    }
}

fn private_workspace(data_dir: &Path) -> Result<PathBuf> {
    let path = data_dir.join("workspace");
    std::fs::create_dir_all(data_dir)
        .with_context(|| format!("failed to create data directory {}", data_dir.display()))?;
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    if let Err(error) = builder.create(&path)
        && error.kind() != std::io::ErrorKind::AlreadyExists
    {
        return Err(error)
            .with_context(|| format!("failed to create workspace {}", path.display()));
    }
    let metadata = std::fs::symlink_metadata(&path)
        .with_context(|| format!("failed to inspect workspace {}", path.display()))?;
    anyhow::ensure!(
        metadata.is_dir(),
        "workspace is not a directory: {}",
        path.display()
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        anyhow::ensure!(
            metadata.permissions().mode() & 0o077 == 0,
            "workspace must be private: {}",
            path.display()
        );
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_label_uses_the_last_two_directory_components() {
        assert_eq!(project_label(Path::new("/home/me/code/slop/qw")), "slop/qw");
        assert_eq!(project_label(Path::new("/tmp")), "tmp");
        assert_eq!(project_label(Path::new("/")), "/");
    }

    #[test]
    fn creates_a_reusable_private_workspace() {
        let directory = tempfile::tempdir().unwrap();
        let data = directory.path().join("qw");
        let workspace = private_workspace(&data).unwrap();
        assert_eq!(workspace, data.join("workspace"));
        assert_eq!(private_workspace(&data).unwrap(), workspace);
        #[cfg(unix)]
        {
            use std::os::unix::fs::{PermissionsExt, symlink};
            assert_eq!(
                workspace.metadata().unwrap().permissions().mode() & 0o777,
                0o700
            );
            std::fs::remove_dir(&workspace).unwrap();
            symlink(directory.path(), &workspace).unwrap();
            assert!(private_workspace(&data).is_err());
        }
    }

    #[test]
    fn resolves_explicit_session_paths_relative_to_invocation_directory() {
        let invocation = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let store = invocation.path().join("sessions");
        let mut saved = SessionManager::new(invocation.path(), Some(&store), true);
        saved
            .append_message(qw::chat::ChatItem::User("draft".into()))
            .unwrap();
        let file = saved.file().unwrap();
        let relative = file.strip_prefix(invocation.path()).unwrap();
        let session = resolve_session(
            invocation.path(),
            workspace.path(),
            None,
            relative.to_str().unwrap(),
        )
        .unwrap();
        assert_eq!(session.file(), Some(file));
    }

    #[test]
    fn explicit_session_without_a_stored_cwd_uses_the_workspace() {
        let invocation = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        std::fs::write(
            invocation.path().join("legacy.jsonl"),
            r#"{"type":"session","version":1,"id":"legacy","timestamp":1,"cwd":""}"#,
        )
        .unwrap();
        let session =
            resolve_session(invocation.path(), workspace.path(), None, "legacy.jsonl").unwrap();
        assert_eq!(session.cwd(), workspace.path());
    }

    #[test]
    fn parses_session_flags() {
        let cli =
            Cli::try_parse_from(["qw", "--continue", "--session-dir", "/tmp/sessions"]).unwrap();
        assert!(cli.continue_session);
        assert_eq!(cli.session_dir.as_deref(), Some(Path::new("/tmp/sessions")));

        let cli = Cli::try_parse_from(["qw", "--no-session"]).unwrap();
        assert!(cli.no_session);
        for arguments in [
            &["qw", "--continue", "--resume"][..],
            &["qw", "--no-session", "--session", "abc"][..],
            &["qw", "--resume", "--session", "abc"][..],
            &["qw", "--no-session", "--session-dir", "/tmp/sessions"][..],
        ] {
            assert!(
                Cli::try_parse_from(arguments).is_err(),
                "accepted {arguments:?}"
            );
        }
    }

    #[test]
    fn parses_init_config_flag() {
        assert!(
            Cli::try_parse_from(["qw", "--init-config"])
                .unwrap()
                .init_config
        );
        assert!(!Cli::try_parse_from(["qw"]).unwrap().init_config);
        assert!(Cli::try_parse_from(["qw", "unexpected"]).is_err());
    }
}
