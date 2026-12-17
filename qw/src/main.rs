#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::Parser;
use qw::app::App;
use qw::config::{Config, InitConfigStatus};
use qw::harness::LiveHarness;
use qw::session::SessionManager;
use qw::theme::Theme;

#[derive(Debug, Parser)]
#[command(name = "qw", version, about = "A minimal terminal coding harness")]
struct Cli {
    /// Create or reset ~/.config/qw.toml without starting the TUI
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
    let cwd = working_directory()?;
    let custom_session_dir = cli.session_dir.as_deref();
    let session = if cli.no_session {
        SessionManager::in_memory(&cwd)
    } else if let Some(target) = cli.session.as_deref() {
        SessionManager::resolve(&cwd, custom_session_dir, target)?
    } else if cli.continue_session {
        SessionManager::continue_recent(&cwd, custom_session_dir)?
    } else {
        SessionManager::new(&cwd, custom_session_dir, true)
    };
    let mut app = App::with_harness(project_directory(), Box::new(LiveHarness::default()));
    app.install_session(session);
    if app.current_model().is_none()
        && let Some((provider, id)) = config.model.reference()
    {
        app.set_configured_model(provider, id);
    }
    if app.current_model().is_none() {
        app.status.model = "no model".into();
        app.status.context_used = 0;
        app.status.context_limit = 0;
    }
    if cli.resume {
        app.open_session_picker(false);
    }
    app.warm_mcp_connections();
    let result = qw::runtime::run(&mut app, &theme, &config.general.editor);
    qw::mcp::shutdown();
    result
}

fn working_directory() -> Result<PathBuf> {
    let cwd = std::env::current_dir()?;
    let home = directories::BaseDirs::new()
        .map(|directories| directories.home_dir().to_owned())
        .or_else(|| std::env::var_os("HOME").map(PathBuf::from));
    let target = working_directory_for(&cwd, home.as_deref());
    if target != cwd {
        std::env::set_current_dir(target).with_context(|| {
            format!(
                "failed to switch working directory from {} to {}",
                cwd.display(),
                target.display()
            )
        })?;
    }
    Ok(target.to_owned())
}

fn working_directory_for<'a>(cwd: &'a Path, home: Option<&Path>) -> &'a Path {
    if let Some(home) = home
        && cwd == home
        && home != Path::new("/")
    {
        Path::new("/tmp")
    } else {
        cwd
    }
}

fn project_directory() -> String {
    std::env::current_dir()
        .map(|directory| project_directory_from(&directory))
        .unwrap_or_else(|_| "unknown".into())
}

fn project_directory_from(directory: &Path) -> String {
    if directory == Path::new("/") {
        return "/".into();
    }
    let components = directory.components().collect::<Vec<_>>();
    components[components.len().saturating_sub(2)..]
        .iter()
        .map(|component| component.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_label_uses_the_last_two_directory_components() {
        assert_eq!(
            project_directory_from(Path::new("/home/me/code/slop/qw")),
            "slop/qw"
        );
    }

    #[test]
    fn moves_home_working_directory_to_tmp() {
        let home = Path::new("/home/me");
        assert_eq!(working_directory_for(home, Some(home)), Path::new("/tmp"));
        let project = Path::new("/home/me/code");
        assert_eq!(working_directory_for(project, Some(home)), project);
        let root = Path::new("/");
        assert_eq!(working_directory_for(root, Some(root)), root);
        assert_eq!(working_directory_for(home, None), home);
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
