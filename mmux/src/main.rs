use std::io::IsTerminal;
use std::path::PathBuf;

use anyhow::Context;
use clap::{Parser, Subcommand};
use tracing_subscriber::EnvFilter;

use mmux::client;
use mmux::config::{Config, DEFAULT_CONFIG_TOML};
use mmux::daemon;
use mmux::memory::cli as memcli;

const DEFAULT_LOG_FILTER: &str = "mmux=info";

#[derive(Debug, Parser)]
#[command(
    name = "mmux",
    version,
    about = "A persistent TUI multiplexer for running agents"
)]
struct Cli {
    /// Path to a TOML config file (default: ~/.config/mmux.toml).
    #[arg(long, env = "MMUX_CONFIG", value_name = "PATH", global = true)]
    config: Option<PathBuf>,

    /// Unix socket to use. Defaults to $XDG_RUNTIME_DIR/mmux.sock.
    #[arg(long, env = "MMUX_SOCKET", value_name = "PATH", global = true)]
    socket: Option<PathBuf>,

    /// State directory. Defaults to $XDG_STATE_HOME/mmux.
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
    /// Connect to a running daemon without starting one.
    Attach,
    /// Run the memory MCP server on stdin/stdout (used by pi).
    Mcp,
    /// Inspect and edit the project memory vault.
    Mem(memcli::MemArgs),
}

fn main() -> anyhow::Result<()> {
    // SSH commonly drops COLORTERM. Force 24-bit color for applications that
    // consult it, independently of the remote terminal's environment.
    //
    // SAFETY: this runs before the async runtime starts worker threads.
    unsafe {
        std::env::set_var("COLORTERM", "truecolor");
    }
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

    let config = Config::load(cli.config.as_deref())?;
    let state_dir = daemon::resolve_state_dir(cli.state_dir.clone());
    let socket = daemon::resolve_socket(cli.socket.clone());

    let is_client = matches!(cli.command, None | Some(Command::Attach));
    if !is_client {
        init_tracing();
    }

    match cli.command {
        Some(Command::Mem(args)) => memcli::run(&config, args, state_dir.as_deref()),
        Some(Command::Mcp) => memcli::run_mcp(&config, state_dir.as_deref()),
        Some(Command::Daemon) => daemon::run(config, state_dir, socket, cli.config.clone()).await,
        Some(Command::Attach) => client::run(&socket)
            .await
            .context("could not attach to the mmux daemon"),
        None => {
            daemon::ensure_server(&socket, state_dir.as_deref(), cli.config.as_deref()).await?;
            client::run(&socket)
                .await
                .context("could not attach to the mmux daemon")
        }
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
