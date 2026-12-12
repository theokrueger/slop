#![forbid(unsafe_code)]

use std::path::Path;

use anyhow::Result;
use clap::Parser;
use qw::app::App;
use qw::config::{Config, InitConfigStatus};
use qw::theme::Theme;

#[derive(Debug, Parser)]
#[command(name = "qw", version, about = "A minimal terminal coding harness")]
struct Cli {
    /// Create or reset ~/.config/qw.toml without starting the TUI
    #[arg(long)]
    init_config: bool,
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
    let theme = Theme::from(&config.theme);
    let mut app = App::new(project_directory());
    qw::runtime::run(&mut app, &theme, &config.general.editor)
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
