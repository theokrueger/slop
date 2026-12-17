use std::io::IsTerminal;
use std::path::PathBuf;

use anyhow::Context;
use clap::{Parser, Subcommand};
use tracing_subscriber::EnvFilter;

use mmux::client;
use mmux::config::{Config, DEFAULT_CONFIG_TOML};
use mmux::daemon;

const DEFAULT_LOG_FILTER: &str = "mmux=info";

#[derive(Debug, Parser)]
#[command(
    name = "mmux",
    version,
    about = "A persistent TUI multiplexer for running agents"
)]
struct Cli {
    /// Daemon config file (default: ~/.config/mmux.toml).
    #[arg(long, env = "MMUX_CONFIG", value_name = "PATH", global = true)]
    config: Option<PathBuf>,

    /// Unix socket to use. Defaults to $XDG_RUNTIME_DIR/mmux.sock.
    #[arg(long, env = "MMUX_SOCKET", value_name = "PATH", global = true)]
    socket: Option<PathBuf>,

    /// Daemon state directory (default: $XDG_STATE_HOME/mmux).
    #[arg(long, env = "MMUX_STATE_DIR", value_name = "PATH", global = true)]
    state_dir: Option<PathBuf>,

    /// Print the documented default configuration and exit.
    #[arg(long)]
    print_default_config: bool,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run the multiplexer daemon in the foreground.
    Daemon,
    /// Attach to the running daemon (the default command).
    Attach,
}

fn main() -> anyhow::Result<()> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(run())
}

async fn run() -> anyhow::Result<()> {
    let cli = Cli::parse();
    if cli.print_default_config {
        print!("{DEFAULT_CONFIG_TOML}");
        return Ok(());
    }

    let socket = daemon::resolve_socket(cli.socket);
    match cli.command.unwrap_or(Command::Attach) {
        Command::Daemon => {
            init_tracing();
            let config_path = cli.config.as_deref().map(daemon::expand_path);
            let config = Config::load(config_path.as_deref())?;
            let state_dir = daemon::resolve_state_dir(cli.state_dir);
            daemon::run(config, state_dir, socket, config_path).await
        }
        Command::Attach => client::run(&socket)
            .await
            .context("could not attach to the mmux daemon"),
    }
}

fn init_tracing() {
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(DEFAULT_LOG_FILTER));
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(filter)
        .with_target(false)
        .with_ansi(std::io::stderr().is_terminal())
        .init();
}
